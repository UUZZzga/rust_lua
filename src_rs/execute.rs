//! Lua 虚拟机主解释器循环 (纯 Rust 重写)
//!
//! 对应 C 源码: lvm.cpp 中的 luaV_execute 函数
//!
//! ## 设计原则
//! - 使用 Rust `match` 替代 C 的 `switch` + `goto`
//! - `LuaState` 结构体封装所有解释器状态，替代 C 的局部变量 + 宏
//! - 使用 `Result` 传播错误，替代 C 的 longjmp 错误处理
//! - 操作码处理用独立方法，提高可读性和可测试性
//! - 使用 Rust 的 trait 和方法传递代替 C 宏
//!
//! ## 规约驱动开发 (spec-driven-tdd)
//! 每个公开函数都包含规约注释。

use crate::alloc::MyRc;
use crate::config::{LuaInteger, LuaNumber, LuaUnsigned, MAX_INTEGER, MIN_INTEGER};
#[cfg(lua_use_longjmp)]
use crate::helper::jmp_ptr;
use crate::mem::SlotAlloc;
use crate::objects::{
    CallFrame, Instruction, LClosure, LuaType, NilKind, Proto, TValue, UpVal, UpValVec,
    META_NUM_RESULTS, NO_UPVAL, PF_VAHID, PF_VATAB,
};
use crate::opcodes::{self, OpCode};
use crate::state::{LuaState, LUAI_MAXCCALLS, LUA_MINSTACK, MAX_CALL_CHAIN};
use crate::strings::lua_string_as_str;
use crate::table::Table;
use crate::tm::{
    call_order_tm, call_orderi_tm, equal_obj, obj_len, obj_type_name, try_bin_assoc_tm, try_bin_tm,
    try_bini_tm, try_concat_tm, TagMethod, TmCall,
};
use crate::vm::{
    concat_stack, float_to_integer, idiv, is_false, modulus, modulus_float, raw_equal, shiftl,
    shiftr, to_integer_ns, to_number, to_number_ns, F2IMode,
};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(debug_assertions)]
use std::sync::OnceLock;

// perf: 缓存 LUA_VM_TRACE 环境变量值,避免每次 execute_loop 入口都调用 getenv。
// perf 数据显示 getenv 占 1.28%,主要来自 all.lua 中大量 pcall/dofile 导致
// execute_loop 被频繁调用。OnceLock 保证只读取一次环境变量。
#[cfg(debug_assertions)]
static LUA_VM_TRACE_LEVEL: OnceLock<u8> = OnceLock::new();

/// GETTABUP/GETFIELD 单次探测特化的命中值 — 借用块内提取 owned,
/// 块外写栈 (write_stack 需要 &mut state, 与表借用冲突)。
enum SpecValue<'a> {
    Builtin(crate::objects::BuiltinFn),
    Table(Table<'a>),
    /// trivial 值 (Float/Integer) 直取 — 16B Copy, 免二次哈希与 clone
    Trivial(TValue<'a>),
    /// 目标槽已持同对象 — 跳过 clone+写栈 (Rc 计数无扰动)
    Skip,
}

/// 信号中断标志 — 对应 C 的 globalL + laction + lstop 机制。
/// 信号处理器 (cli.rs::laction) 设置此标志，VM 循环在每条指令前检查，
/// 若设置则抛出 "interrupted!" 错误（可被 pcall 捕获）。
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[cfg(not(feature = "fast_unsafe"))]
thread_local! {
    /// 诊断用 (仅 safe 构建): 最近一次分发前的 (top, base, pc, opcode)。
    pub(crate) static DISPATCH_CTX: std::cell::Cell<(usize, usize, usize, Option<OpCode>, usize)> =
        const { std::cell::Cell::new((0, 0, 0, None, 0)) };
}
use std::ffi::c_void;

enum Next {
    /// 下一条指令（fetch 已经推进到 pc+1）
    Continue,
    /// 跳过下一条（即 OP_MMBIN）
    Skip,
    /// 跳到索引 idx
    Jump(usize),
    /// 元方法帧已压入 call_stack（`call_meta_push`）— state.pc 已指向元方法帧
    /// 的第 0 条指令；交还主循环（`continue 'outer`）整轮重载后执行元方法体。
    /// 被中断指令的完成由帧的 return_pc/return_base 在标准 poscall 中自然完成。
    Reload,
    /// 同 [`Next::Reload`]，但压帧方 (`call_meta_push`) 已完成帧同步：`top` 与
    /// `lua_frame_ceiling` 都已落在新帧上界，且新帧必为**定参**闭包（首指令不可能
    /// 是 VARARGPREP）。循环头据此跳过 `next_is_varargprep_at!` 与
    /// `enter_frame_sync` 的整轮上界推导，只补 `mret_end` 的保守抬升。
    ReloadSynced,
}

/// 表读结果 — [`VmExecutor::table_get_impl`] 的控制流协议。
pub(crate) enum GetOutcome<'a> {
    /// 同步完成: 结果值就绪（原始读命中 / C 函数等元方法已同步调完）
    Value(TValue<'a>),
    /// LClosure `__index` 帧已压入 call_stack — 结果将由帧返回写入 dest 寄存器,
    /// opcode 臂应返回 `Next::Reload` 交还主循环
    Pushed,
}

// ============================================================================
// 算术二元运算宏
// ----------------------------------------------------------------------------
// 用法: arith_bin!(state, a, pc, v1, v2, +, wrapping_add)  →  Integer: i1.wrapping_add(i2)
//                                                Float:    n1 + n2
// 整数运算用方法形式（wrapping_add 等），浮点用运算符（+/ -/ *）。
// ============================================================================
macro_rules! arith_float_bin {
    ($drop_queue:expr, $stack:expr, $a:expr, $v1:expr, $v2:expr, $float_method:expr) => {{
        if let (Some(n1), Some(n2)) = (to_number_ns($v1), to_number_ns($v2)) {
            Self::write_stack(
                $drop_queue,
                $stack,
                $a,
                TValue::Float($float_method(n1, n2)),
            );
            Ok(Next::Skip) // skip MMBIN
        } else {
            core::hint::cold_path();
            Ok(Next::Continue)
        }
    }};
}

macro_rules! arith_bin2 {
    ($drop_queue:expr, $stack:expr, $a:expr, $v1:expr, $v2:expr, $int_method:expr, $float_method:expr) => {{
        match ($v1, $v2) {
            (TValue::Integer(i1), TValue::Integer(i2)) => {
                Self::write_stack(
                    $drop_queue,
                    $stack,
                    $a,
                    TValue::Integer($int_method(*i1, *i2)),
                );
                Ok(Next::Skip) // skip MMBIN
            }
            _ => {
                arith_float_bin!($drop_queue, $stack, $a, $v1, $v2, $float_method)
            }
        }
    }};
}

macro_rules! arith_bin3 {
    ($drop_queue:expr, $stack:expr, $a:expr, $v1:expr, $v2:expr, $int_method:expr, $int_vmerr:expr, $float_method:expr) => {{
        match ($v1, $v2) {
            (TValue::Integer(i1), TValue::Integer(i2)) => {
                if let Ok(i) = $int_method(*i1, *i2) {
                    Self::write_stack($drop_queue, $stack, $a, TValue::Integer(i));
                    Ok(Next::Skip) // skip MMBIN
                } else {
                    core::hint::cold_path();
                    Err($int_vmerr)
                }
            }
            _ => {
                arith_float_bin!($drop_queue, $stack, $a, $v1, $v2, $float_method)
            }
        }
    }};
}

// ============================================================================
// VmResult / VmError
// ============================================================================

#[derive(Debug)]
pub enum VmResult<'a> {
    Return {
        nresults: usize,
        result_base: usize,
    },
    /// 协程 yield — 携带 yield 的值
    Yield {
        values: Vec<TValue<'a>>,
    },
}
/// op_call / op_tailcall 结果 — perf: pure BuiltinFn 成功不切帧, 主循环据此
/// 跳过 code_ptr/constants_ptr/code_len/constants_len 四件套重载 (每快速 CALL
/// 省 8-10 条指令)。对应 C 的 precallC + updatetrap (C 的 pc 是寄存器, C 调用
/// 后无需重载 cl/k/base; Rust 的帧缓存在主循环局部, 帧未切换时重载是纯浪费)。
/// 安全不变量: 仅当 callee 既不切换 state.cur_proto().code 也不改栈容量时返回 Fast。
/// pure BuiltinFn 契约 (#107: 不回调 Lua / 不 yield / 错误只返回 Err) 保证
/// 函数体内无 resize/reserve/truncate — 快速臂成立。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallOutcome {
    /// 帧已切换或栈状态未知 (impure/generic/tailcall/错误): 走 `'outer` 通用重载
    Reload,
    /// pure BuiltinFn 成功: 帧不变, state.pc 已由 call_pure_builtin +1
    Fast,
    /// 新 Lua 帧已建立且**状态完全可知**: (帧上界, 是否变参帧)。
    /// CALL 臂据此就地重载循环局部缓存, 免去 `'outer` 的帧上界重算 /
    /// VARARGPREP 探测 / 回边 (对应 C 的 `luaD_precall` 返回后零额外操作)。
    InPlace(usize, bool),
}
/// 指令错误处理的后续动作 — execute_loop 主循环与冷函数 handle_instruction_error
/// 之间的控制流协议。
enum ErrOutcome<'a> {
    /// 恢复执行 (close continuation / pcall 保护已恢复帧) — caller 重载 pc = state.pc
    Continue,
    /// 直接返回该 VmResult (yield)
    Return(VmResult<'a>),
}

#[derive(Debug)]
pub enum VmError<'a> {
    DivisionByZero,
    ModuloByZero,
    IllegalOpcode(u8),
    RuntimeError(String),
    /// 非字符串错误值 — error() 传入非字符串参数时使用，保留原始 TValue
    /// 对应 C Lua 中 errfunc 为非字符串时的行为
    RuntimeErrorValue(TValue<'a>),
    /// 内存分配失败 — 对应 C 的 `LUA_ERRMEM`（`luaM_error(L)` = `luaD_throw(L, LUA_ERRMEM)`）。
    ///
    /// **无负载**：错误对象用 `GlobalState.memerrmsg`（状态创建时预分配的字符串，
    /// 对应 C 的 `G(L)->memerrmsg`，见 lstring.c `luaS_newliteral(L, MEMERRMSG)`），
    /// 因为构造/传播这条错误时内存已经耗尽可能再次失败（C 的 `luaD_seterrorobj`
    /// 对 LUA_ERRMEM 同样复用预注册的消息，不做任何分配）。
    MemoryError,
    /// 协程 yield 信号 — 携带 yield 的值（非真实错误，由 execute_loop 转换为 VmResult::Yield）
    Yield(Vec<TValue<'a>>),
}

impl<'a> std::fmt::Display for VmError<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::DivisionByZero => write!(f, "attempt to divide by zero"),
            VmError::ModuloByZero => write!(f, "attempt to perform 'n%0'"),
            VmError::IllegalOpcode(op) => write!(f, "illegal opcode: {}", op),
            VmError::RuntimeError(msg) => write!(f, "runtime error: {}", msg),
            VmError::RuntimeErrorValue(_) => write!(f, "runtime error (non-string value)"),
            // 与 C 的 MEMERRMSG（lstring.h）逐字一致 —— Lua 脚本据此匹配
            VmError::MemoryError => write!(f, "{}", crate::strings::MEMERRMSG),
            VmError::Yield(_) => write!(f, "yield"),
        }
    }
}

// 体积优先: 不实现 std::error::Error trait, 避免 Box<dyn Error> 引入 StringError
// (StringError::Debug::fmt 引用 Unicode grapheme_extend/whitespace 表 ~4KB)
// #[cfg(not(size_optimized))]
// impl std::error::Error for VmError {}

// CallFrame 已移至 objects.rs（pub）— 协程上下文需要保存调用栈

// ============================================================================
// 辅助函数 — 用于堆栈回溯
// ============================================================================

/// 对应 C 的 luaO_chunkid：将源名转换为短源名（从字节切片）
/// LUA_IDSIZE = 60, 输出最多 59 字符（留 1 个给 '\0'）
fn short_source_bytes(bytes: &[u8]) -> String {
    const LUA_IDSIZE: usize = 60;
    if bytes.is_empty() {
        return "?".to_string();
    }
    match bytes[0] {
        b'=' => {
            // literal source: 去掉 '=' 前缀，超过 LUA_IDSIZE-1 则截断
            let content = &bytes[1..];
            if content.len() <= LUA_IDSIZE - 1 {
                String::from_utf8_lossy(content).into_owned()
            } else {
                String::from_utf8_lossy(&content[..LUA_IDSIZE - 1]).into_owned()
            }
        }
        b'@' => {
            // file name: 去掉 '@' 前缀
            // C: srclen 是整个 source 长度（含 '@'），bufflen = LUA_IDSIZE = 60
            //    if srclen <= bufflen: 显示 content (srclen-1 字符)
            //    else: "..." + 末尾 (bufflen - LL(RETS) - 1) 字符 = 3 + 56 = 59 字符
            let content = &bytes[1..];
            // content.len() = srclen - 1; 条件 srclen <= 60 即 content.len() <= 59
            if content.len() <= LUA_IDSIZE - 1 {
                String::from_utf8_lossy(content).into_owned()
            } else {
                // "..." + 末尾 56 字符
                let tail_len = LUA_IDSIZE - 3 - 1; // 56
                let start = content.len() - tail_len;
                format!("...{}", String::from_utf8_lossy(&content[start..]))
            }
        }
        _ => {
            // string: [string "..."] 格式
            // C: PRE = "[string \"" (9), POS = "\"]" (2), RETS = "..." (3)
            //    bufflen = LUA_IDSIZE - (9+3+2) - 1 = 45
            const PRE_LEN: usize = 9;
            const POS_LEN: usize = 2;
            const RETS_LEN: usize = 3;
            let bufflen = LUA_IDSIZE - PRE_LEN - POS_LEN - RETS_LEN - 1; // 45

            let nl_pos = bytes.iter().position(|&b| b == b'\n');
            let effective_len = nl_pos.unwrap_or(bytes.len());

            if effective_len < bufflen && nl_pos.is_none() {
                // small one-line source
                format!(
                    "[string \"{}\"]",
                    String::from_utf8_lossy(&bytes[..effective_len])
                )
            } else {
                // truncate: source 前 n 字符 + "..."
                let n = effective_len.min(bufflen);
                format!("[string \"{}...\"]", String::from_utf8_lossy(&bytes[..n]))
            }
        }
    }
}

/// 对应 C 的 luaO_chunkid：将源名转换为短源名
fn short_source<'a>(source: &TValue<'a>) -> String {
    short_source_bytes(lua_string_as_str(source).as_bytes())
}

/// 格式化函数名 — 对应 C 的 pushfuncname
///
/// 逻辑:
/// 1. 若 namewhat 非空: `"{namewhat} '{name}'"` (如 "global 'foo'", "method 'bar'")
/// 2. 若是 main chunk (is_main 或 line_defined == 0): "main chunk"
/// 3. 若有闭包信息 (Lua 函数): "function '<src>:<linedefined>'"
/// 4. 否则: "?"
fn format_func_name(
    namewhat: &str,
    name: &str,
    is_main: bool,
    closure: Option<&LClosure>,
) -> String {
    if !namewhat.is_empty() {
        format!("{} '{}'", namewhat, name)
    } else if is_main {
        "main chunk".to_string()
    } else if let Some(c) = closure {
        if c.proto.line_defined == 0 {
            "main chunk".to_string()
        } else {
            let src = c
                .proto
                .source
                .as_ref()
                .map(|s| short_source(s))
                .unwrap_or_else(|| "?".to_string());
            format!("function <{}:{}>", src, c.proto.line_defined)
        }
    } else {
        "?".to_string()
    }
}

/// 对应 C 的 luaG_getfuncline：从 Proto 的 line_info/abs_line_info 计算 pc 所在行号
pub fn get_proto_line(proto: &Proto, pc: usize) -> i32 {
    if proto.line_info.is_empty() || pc >= proto.line_info.len() {
        return -1;
    }
    let mut base_pc = -1i32;
    let mut base_line = proto.line_defined;
    for abs in &proto.abs_line_info {
        let abs_pc = abs.pc;
        if abs_pc <= pc as i32 && abs_pc > base_pc {
            base_pc = abs_pc;
            base_line = abs.line;
        }
    }
    let mut line = base_line;
    let mut i = base_pc + 1;
    while i <= pc as i32 {
        let delta = proto.line_info[i as usize];
        if delta != i8::MIN {
            line += delta as i32;
        }
        i += 1;
    }
    line
}

/// 从调用指令的上下文获取函数名和 namewhat
/// 对应 C 的 funcnamefromcode
///
/// 逻辑:
/// 1. 获取 OP_CALL 指令的操作数 A（函数寄存器）
/// 2. 调用 get_obj_name 查找寄存器 A 的值是如何被设置的
pub fn get_func_name<'a>(state: &LuaState, call_pc: usize) -> (String, String) {
    if call_pc >= state.cur_proto().code.len() {
        return (String::new(), String::new());
    }
    // 获取调用者的 proto
    if state.base == 0 || state.base > state.top {
        return (String::new(), String::new());
    }
    let proto = match &state.stack[state.cur_func()] {
        TValue::LClosure(c) => &c.proto,
        _ => return (String::new(), String::new()),
    };

    let call_inst = state.cur_proto().code[call_pc];
    let opcode = opcodes::get_opcode(call_inst);

    // 对应 C 的 funcnamefromcode: OP_TFORCALL 返回 "for iterator"
    if opcode == OpCode::TFORCALL {
        return ("for iterator".to_string(), "for iterator".to_string());
    }

    // 获取 OP_CALL 指令的操作数 A（函数寄存器）
    let func_reg = opcodes::getarg_a(call_inst) as usize;

    get_obj_name(proto, call_pc, func_reg)
}

/// 从 CallInfoEntry 的 caller_proto + saved_pc 实时计算 traceback 信息
/// 对应 C 的 funcnamefromcode + getline
///
/// 返回 (source, line, name, namewhat):
/// - source: 调用者源文件名
/// - line: 调用发生处的行号
/// - name: 被调用函数的名字
/// - namewhat: 名字类型 ("local"/"global"/"method"/"field"/"for iterator"/"hook"/"metamethod"/...)
///
/// 对于 C 函数帧 (is_c=true): source="[C]", line=-1, name/namewhat 使用预设置值
/// 对于 hook/metamethod 帧 (namewhat 非空): source/line 从 caller_proto 计算, name/namewhat 使用预设置值
/// 对于普通 Lua 函数帧: 全部从 caller_proto + saved_pc 实时计算
///
/// perf: caller_proto 从 stack[entry.func] 延迟计算, 避免 op_call 中 Rc::clone
/// 参数为 stack 切片而非 &LuaState, 支持 ThreadContext.saved_stack 场景
pub fn compute_caller_info<'a>(
    stack: &[TValue<'a>],
    call_stack: &[CallFrame<'a>],
    entry: &crate::state::CallInfoEntry<'a>,
) -> (String, i32, String, String) {
    if entry.is_c() {
        return (
            "=[C]".to_string(),
            -1,
            entry.name().map(|s| s.to_string()).unwrap_or_default(),
            entry.namewhat().to_string(),
        );
    }

    // Lua 函数帧
    // caller_proto = stack[entry.func].proto (调用者的 proto)
    // 注意: entry.closure 是被调用者的闭包, 不能用作 caller_proto 的回退
    if let Some(caller_proto) = crate::state::get_caller_proto_from_stack(stack, call_stack, entry)
    {
        let source = caller_proto
            .source
            .as_ref()
            .map(|s| lua_string_as_str(s).to_string())
            .unwrap_or_else(|| "=?".to_string());
        // Rust 版 saved_pc 直接指向 CALL 指令（pc 在读取时未递增）
        let line = get_proto_line(caller_proto, entry.saved_pc(call_stack));

        // name/namewhat: 如果已预设置 (hook/metamethod)，直接使用
        if !entry.namewhat().is_empty() {
            return (
                source,
                line,
                entry.name().map(|s| s.to_string()).unwrap_or_default(),
                entry.namewhat().to_string(),
            );
        }

        // 普通 Lua 函数帧: 从 caller_proto.code[saved_pc] 实时计算 name/namewhat
        let (name, namewhat) = compute_name_from_proto(caller_proto, entry.saved_pc(call_stack));
        (source, line, name, namewhat)
    } else {
        // 无 caller_proto (C 调用者或无 base)
        (
            "=?".to_string(),
            -1,
            entry.name().map(|s| s.to_string()).unwrap_or_default(),
            entry.namewhat().to_string(),
        )
    }
}

/// 带 caller_proto 回退的 compute_caller_info — 用于 traceback
///
/// 当 stack[entry.func] 因栈截断失效时, 用 fallback_proto (前一个 call_info 条目的 closure.proto)
/// 这解决了 compute_caller_info 中 entry.closure 是被调用者闭包而非调用者闭包的问题
pub fn compute_caller_info_with_fallback<'a>(
    stack: &[TValue<'a>],
    call_stack: &[CallFrame<'a>],
    entry: &crate::state::CallInfoEntry<'a>,
    fallback_proto: Option<&Rc<Proto<'a>>>,
) -> (String, i32, String, String) {
    if entry.is_c() {
        return (
            "=[C]".to_string(),
            -1,
            entry.name().map(|s| s.to_string()).unwrap_or_default(),
            entry.namewhat().to_string(),
        );
    }

    let caller_proto = crate::state::get_caller_proto_from_stack(stack, call_stack, entry)
        .or_else(|| fallback_proto);
    if let Some(caller_proto) = caller_proto {
        let source = caller_proto
            .source
            .as_ref()
            .map(|s| lua_string_as_str(s).to_string())
            .unwrap_or_else(|| "=?".to_string());
        let line = get_proto_line(caller_proto, entry.saved_pc(call_stack));

        if !entry.namewhat().is_empty() {
            return (
                source,
                line,
                entry.name().map(|s| s.to_string()).unwrap_or_default(),
                entry.namewhat().to_string(),
            );
        }

        let (name, namewhat) = compute_name_from_proto(caller_proto, entry.saved_pc(call_stack));
        (source, line, name, namewhat)
    } else {
        (
            "=?".to_string(),
            -1,
            entry.name().map(|s| s.to_string()).unwrap_or_default(),
            entry.namewhat().to_string(),
        )
    }
}

/// 从 caller_proto 的 CALL 指令计算函数名和 namewhat
/// 对应 C 的 funcnamefromcode
///
/// Rust 版本中 state.pc 在读取指令时未递增（与 C 的 savedpc++ 不同），
/// 所以 saved_pc 直接指向 CALL 指令本身的偏移。
pub fn compute_name_from_proto(caller_proto: &Proto, saved_pc: usize) -> (String, String) {
    if saved_pc >= caller_proto.code.len() {
        return (String::new(), String::new());
    }
    let call_inst = caller_proto.code[saved_pc];
    let opcode = opcodes::get_opcode(call_inst);

    // 对应 C 的 funcnamefromcode: OP_TFORCALL 返回 "for iterator"
    if opcode == OpCode::TFORCALL {
        return ("for iterator".to_string(), "for iterator".to_string());
    }

    // 获取 OP_CALL 指令的操作数 A（函数寄存器）
    let func_reg = opcodes::getarg_a(call_inst) as usize;
    get_obj_name(caller_proto, saved_pc, func_reg)
}

/// 在 loaded 表中递归查找函数的全限定名 (对应 C 的 pushglobalfuncname + findfield)
///
/// 核心逻辑:
/// 1. 获取当前函数 (从 call_info.last().func)
/// 2. 获取 loaded 表 (package.loaded)
/// 3. 在 loaded 表中递归查找函数 (2 层深度)
/// 4. 去掉 "_G." 前缀
pub fn push_global_func_name<'a>(state: &LuaState) -> Option<String> {
    // 获取当前函数
    let func_val = state.call_info.last().and_then(|ci| {
        if ci.base(&state.call_stack) > 0 {
            state.stack.get(ci.func(&state.call_stack)).cloned()
        } else {
            None
        }
    })?;

    // 获取 loaded 表
    let package_key = state.intern_str("package");
    let loaded_key = state.intern_str("loaded");
    let loaded_table = state
        .globals
        .get(&package_key)
        .and_then(|pkg| {
            if let TValue::Table(t) = pkg {
                Some(t)
            } else {
                None
            }
        })
        .and_then(|t| t.get(&loaded_key))
        .and_then(|v| {
            if let TValue::Table(t) = v {
                Some(t)
            } else {
                None
            }
        })?;

    // 在 loaded 表中递归查找 func_val
    let name = find_field(&loaded_table, &func_val, 2)?;

    // 去掉 "_G." 前缀 (对应 C 的 strncmp(name, LUA_GNAME ".", 3))
    if let Some(stripped) = name.strip_prefix("_G.") {
        Some(stripped.to_string())
    } else {
        Some(name)
    }
}

/// 在表中递归查找对象 (对应 C 的 findfield)
/// level = 递归深度 (2 表示查找 2 层)
fn find_field<'a>(table: &Table<'a>, obj: &TValue<'a>, level: usize) -> Option<String> {
    if level == 0 {
        return None;
    }
    let mut prev_key: Option<TValue> = None;
    loop {
        match table.next(prev_key.as_ref()) {
            Some((key, val)) => {
                if let TValue::LongStr(_) | TValue::ShortStr(_) = &key {
                    if val == *obj {
                        return Some(lua_string_as_str(&key).to_string());
                    }
                    if let TValue::Table(t) = &val {
                        if let Some(name) = find_field(t, obj, level - 1) {
                            return Some(format!("{}.{}", &key, name));
                        }
                    }
                }
                prev_key = Some(key);
            }
            None => break,
        }
    }
    None
}

/// 生成参数错误消息 (对应 C 的 luaL_argerror)
///
/// 核心逻辑:
/// 1. 通过 call_info 获取调用者帧,分析调用方式 (name, namewhat)
/// 2. 若调用者是 C 函数 (无法分析代码),调用 push_global_func_name 查找全局函数名
/// 3. 若 namewhat == "method" (SELF 语法):
///    - arg == 1: self 参数错误, 返回 "calling 'X' on bad self (msg)"
///    - arg > 1: 普通参数错误, arg 减去 self, 返回 "bad argument #{arg-1} to 'X' (msg)"
/// 4. 否则返回 "bad argument #{arg} to 'X' (msg)"
pub fn arg_error<'a>(state: &LuaState<'a>, arg: usize, msg: &str) -> VmError<'a> {
    let (name, namewhat) = get_current_func_name(state);
    let func_name = if !name.is_empty() {
        name
    } else {
        push_global_func_name(state).unwrap_or_else(|| "?".to_string())
    };
    if namewhat == "method" {
        if arg == 1 {
            return VmError::RuntimeError(format!("calling '{}' on bad self ({})", func_name, msg));
        }
        let real_arg = arg - 1;
        return VmError::RuntimeError(format!(
            "bad argument #{} to '{}' ({})",
            real_arg, func_name, msg
        ));
    }
    VmError::RuntimeError(format!(
        "bad argument #{} to '{}' ({})",
        arg, func_name, msg
    ))
}

/// 通过 call_info 获取当前函数的调用方式 (对应 C 的 getfuncname -> funcnamefromcall)
///
/// 核心逻辑:
/// 1. 当前帧 = call_info[last] (C 函数帧), 其 saved_pc 是调用者帧中 OP_CALL 指令的 PC
/// 2. 调用者帧 = call_info[last-1]
/// 3. 若调用者是 Lua 函数,用当前帧的 saved_pc 分析调用指令获取 (name, namewhat)
/// 4. 若调用者是 C 函数,返回空 (无法分析代码)
fn get_current_func_name<'a>(state: &LuaState) -> (String, String) {
    let ci_len = state.call_info.len();
    if ci_len < 2 {
        // call_info 不足 2 层,回退到 get_func_name
        return get_func_name(state, state.pc);
    }
    let current_ci = &state.call_info[ci_len - 1];
    let caller_ci = &state.call_info[ci_len - 2];
    if !caller_ci.is_c() {
        let closure_ref = caller_ci
            .closure(&state.stack, &state.call_stack)
            .or_else(|| {
                crate::state::get_closure_from_stack(&state.stack, &state.call_stack, caller_ci)
            });
        if let Some(closure) = closure_ref {
            let proto = &closure.proto;
            // 用当前帧的 saved_pc (调用者帧中调用当前 C 函数的 OP_CALL 指令的 PC)
            let call_pc = current_ci.saved_pc(&state.call_stack);
            if call_pc < proto.code.len() {
                let call_inst = proto.code[call_pc];
                let func_reg = opcodes::getarg_a(call_inst) as usize;
                return get_obj_name(proto, call_pc, func_reg);
            }
        }
    } else {
        // 调用者是 C 函数: 对应 C 的 funcnamefromcall —— `if (!isLua(ci)) return NULL;`
        // 无法从 C 帧推断调用方式, 返回空由 arg_error 回退到 push_global_func_name
        // (在 package.loaded 中按函数值查找全局名)。
        // 注意: 不能用 state.cur_proto().code/state.pc 猜测 —— pcall 等 C 函数会把被调函数
        // 搬运到自己的函数槽, 位置恰好与调用者的 OP_CALL 寄存器重合, 会把
        // 'string.rep' 误报成 'pcall'。
    }
    (String::new(), String::new())
}

/// 生成 "attempt to call a {type} value" 错误消息，附加变量名信息
/// 对应 C 的 luaG_callerror: typeerror(L, o, "call", extra)
/// extra = funcnamefromcall 找到名字时为 " (kind 'name')"，否则为 varinfo 结果
fn call_error_message<'a>(state: &LuaState, type_name: &str) -> String {
    let (name, namewhat) = get_func_name(state, state.pc);
    if !namewhat.is_empty() && !name.is_empty() {
        format!(
            "attempt to call a {} value ({} '{}')",
            type_name, namewhat, name
        )
    } else {
        format!("attempt to call a {} value", type_name)
    }
}

/// 查找设置指定寄存器的指令
/// 对应 C 的 findsetreg
fn find_set_reg(proto: &Proto, lastpc: usize, reg: usize) -> i32 {
    let mut setreg: i32 = -1;
    if lastpc == 0 || lastpc > proto.code.len() {
        return -1;
    }
    // C: if (testMMMode(GET_OPCODE(p->code[lastpc]))) lastpc--;
    // MMBIN/MMBINI/MMBINK 前面的算术指令在 to_integer 失败时未实际执行，
    // 需要跳过它以找到真正设置该寄存器的指令。
    let mut lastpc = lastpc;
    if opcodes::test_mm_mode(opcodes::get_opcode(proto.code[lastpc])) {
        if lastpc == 0 {
            return -1;
        }
        lastpc -= 1;
    }
    let mut jmptarget: i32 = 0; // 0 之前的代码是无条件的
    for pc in 0..lastpc {
        let inst = proto.code[pc];
        let op = opcodes::get_opcode(inst);
        let a = opcodes::getarg_a(inst) as usize;
        let change = match op {
            OpCode::LOADNIL => {
                let b = opcodes::getarg_b(inst) as usize;
                a <= reg && reg <= a + b
            }
            OpCode::TFORCALL => reg >= a + 2,
            OpCode::CALL | OpCode::TAILCALL => reg >= a,
            OpCode::JMP => {
                let b = opcodes::getarg_sj(inst);
                let dest = (pc as i32) + 1 + b;
                if dest <= lastpc as i32 && dest > jmptarget {
                    jmptarget = dest;
                }
                false
            }
            _ => opcodes::test_a_mode(op) && reg == a,
        };
        if change {
            setreg = filter_pc(pc as i32, jmptarget);
        }
    }
    setreg
}

/// 对应 C 的 filterpc：如果 pc 在 jmptarget 之前（条件代码内），返回 -1
fn filter_pc(pc: i32, jmptarget: i32) -> i32 {
    if pc < jmptarget {
        -1
    } else {
        pc
    }
}

/// 查找寄存器对应的局部变量名
/// 对应 C 的 luaF_getlocalname
fn get_local_name_at(proto: &Proto, reg: usize, pc: usize) -> Option<String> {
    // reg 是 0-based 寄存器编号，local_number 是 1-based
    let local_number = reg + 1;
    let mut count = local_number;
    for loc_var in &proto.loc_vars {
        if (loc_var.start_pc as usize) > pc {
            break;
        }
        if (loc_var.start_pc as usize) <= pc && pc < (loc_var.end_pc as usize) {
            count -= 1;
            if count == 0 {
                if let Some(ref name) = loc_var.varname {
                    return Some(lua_string_as_str(name).to_string());
                }
            }
        }
    }
    None
}

/// 获取常量的名字 — 对应 C 的 kname
///
/// C 实现:
/// ```c
/// static const char *kname (const Proto *p, int index, const char **name) {
///   TValue *kvalue = &p->k[index];
///   if (ttisstring(kvalue)) {
///     *name = getstr(tsvalue(kvalue));
///     return "constant";
///   }
///   else {
///     *name = "?";
///     return NULL;
///   }
/// }
/// ```
///
/// 返回 (name, kind):
/// - 字符串常量: (字符串, "constant")
/// - 非字符串常量或越界: ("?", "")
fn kname(proto: &Proto, index: usize) -> (String, String) {
    if index < proto.constants.len() {
        match &proto.constants[index] {
            s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
                (lua_string_as_str(s).to_string(), "constant".to_string())
            }
            _ => ("?".to_string(), String::new()),
        }
    } else {
        ("?".to_string(), String::new())
    }
}

/// 查找寄存器对应的常量名 — 对应 C 的 rname
///
/// C 实现:
/// ```c
/// static void rname (const Proto *p, int pc, int c, const char **name) {
///   const char *what = basicgetobjname(p, &pc, c, name);
///   if (!(what && *what == 'c'))  /* did not find a constant name? */
///     *name = "?";
/// }
/// ```
///
/// 用于 GETTABLE 指令: key 在寄存器 C 中，需查找该寄存器的来源。
/// 如果来源是 LOADK (常量)，返回常量名；否则返回 "?"。
fn rname(proto: &Proto, pc: usize, reg: usize) -> String {
    let (name, kind) = basic_get_obj_name(proto, pc, reg);
    if kind == "constant" {
        name
    } else {
        "?".to_string()
    }
}

/// 基本名称查找 — 对应 C 的 basicgetobjname
///
/// 只处理局部变量、MOVE、GETUPVAL、LOADK、LOADKX。
/// 不处理表访问指令 (GETTABUP/GETTABLE/GETFIELD 等)，那些由 get_obj_name 扩展处理。
fn basic_get_obj_name(proto: &Proto, pc: usize, reg: usize) -> (String, String) {
    // 先查找局部变量
    if let Some(name) = get_local_name_at(proto, reg, pc) {
        return (name, "local".to_string());
    }

    // 查找设置 reg 的指令
    let set_pc = find_set_reg(proto, pc, reg);
    if set_pc < 0 || set_pc as usize >= proto.code.len() {
        return (String::new(), String::new());
    }
    let set_pc = set_pc as usize;
    let set_inst = proto.code[set_pc];
    let set_op = opcodes::get_opcode(set_inst);

    match set_op {
        OpCode::MOVE => {
            // MOVE A B: R[A] := R[B]
            let b = opcodes::getarg_b(set_inst) as usize;
            if b < reg {
                // 递归查找 B 的 name
                return basic_get_obj_name(proto, set_pc, b);
            }
            (String::new(), String::new())
        }
        OpCode::GETUPVAL => {
            // GETUPVAL A B: R[A] := Upval[B]
            let b = opcodes::getarg_b(set_inst) as usize;
            if b < proto.upvalues.len() {
                if let Some(ref name) = proto.upvalues[b].name {
                    return (lua_string_as_str(name).to_string(), "upvalue".to_string());
                }
            }
            (String::new(), String::new())
        }
        OpCode::LOADK => {
            // LOADK A Bx: R[A] := K[Bx]
            let bx = opcodes::getarg_bx(set_inst) as usize;
            kname(proto, bx)
        }
        OpCode::LOADKX => {
            // LOADKX A: R[A] := K[EXTRAARG]
            // 下一条指令是 EXTRAARG，存储 Ax 格式的常量索引
            if set_pc + 1 < proto.code.len() {
                let extra = proto.code[set_pc + 1];
                let ax = opcodes::getarg_ax(extra) as usize;
                kname(proto, ax)
            } else {
                ("?".to_string(), String::new())
            }
        }
        _ => (String::new(), String::new()),
    }
}

/// 获取寄存器值的 name 和 namewhat
/// 对应 C 的 getobjname (扩展 basicgetobjname 处理表访问)
fn get_obj_name(proto: &Proto, pc: usize, reg: usize) -> (String, String) {
    // 先调用 basic_get_obj_name 处理局部变量/MOVE/GETUPVAL/LOADK/LOADKX
    let (name, kind) = basic_get_obj_name(proto, pc, reg);
    if !kind.is_empty() {
        return (name, kind);
    }

    // basic_get_obj_name 未找到，重新查找 set_pc 处理表访问指令
    let set_pc = find_set_reg(proto, pc, reg);
    if set_pc < 0 || set_pc as usize >= proto.code.len() {
        return (String::new(), String::new());
    }
    let set_pc = set_pc as usize;
    let set_inst = proto.code[set_pc];
    let set_op = opcodes::get_opcode(set_inst);

    match set_op {
        OpCode::GETTABUP => {
            // GETTABUP A B C: R[A] := Upval[B][K[C]]
            let c = opcodes::getarg_c(set_inst) as usize;
            let b = opcodes::getarg_b(set_inst) as usize;
            let name = kname(proto, c).0;
            // 检查上值是否是 _ENV
            let is_env = b < proto.upvalues.len()
                && proto.upvalues[b]
                    .name
                    .as_ref()
                    .map(|s| lua_string_as_str(s))
                    == Some("_ENV");
            let namewhat = if is_env { "global" } else { "field" };
            (name, namewhat.to_string())
        }
        OpCode::GETFIELD => {
            // GETFIELD A B C: R[A] := R[B][K[C]]
            let c = opcodes::getarg_c(set_inst) as usize;
            let b = opcodes::getarg_b(set_inst) as usize;
            let name = kname(proto, c).0;
            // 检查表寄存器 B 是否是 _ENV
            let is_env = is_env_register(proto, set_pc, b);
            let namewhat = if is_env { "global" } else { "field" };
            (name, namewhat.to_string())
        }
        OpCode::GETTABLE => {
            // GETTABLE A B C: R[A] := R[B][R[C]]
            let b = opcodes::getarg_b(set_inst) as usize;
            let c = opcodes::getarg_c(set_inst) as usize;
            // 检查表寄存器 B 是否是 _ENV
            let is_env = is_env_register(proto, set_pc, b);
            let namewhat = if is_env { "global" } else { "field" };
            // key 在寄存器 C 中，调用 rname 查找 key 的来源
            let name = rname(proto, set_pc, c);
            (name, namewhat.to_string())
        }
        OpCode::GETI => {
            // GETI A B C: R[A] := R[B][R[C]]
            ("integer index".to_string(), "field".to_string())
        }
        OpCode::SELF => {
            // SELF A B C: A+1 := B; A := B[K[C]]
            let c = opcodes::getarg_c(set_inst) as usize;
            let name = kname(proto, c).0;
            (name, "method".to_string())
        }
        _ => (String::new(), String::new()),
    }
}

/// 检查寄存器 reg 是否是 _ENV（局部变量或上值）
/// 对应 C 的 isEnv (isup == 0 的寄存器情况)
///
/// C 实现:
/// ```c
/// static const char *isEnv (const Proto *p, int pc, Instruction i, int isup) {
///   int t = GETARG_B(i);
///   const char *name;
///   if (isup)
///     name = upvalname(p, t);
///   else {
///     const char *what = basicgetobjname(p, &pc, t, &name);
///     if (what != strlocal && what != strupval)
///       name = NULL;
///   }
///   return (name && strcmp(name, LUA_ENV) == 0) ? "global" : "field";
/// }
/// ```
///
/// 使用 basic_get_obj_name 查找表寄存器的来源，
/// 只有 local 或 upvalue 来源才可能是 _ENV。
fn is_env_register(proto: &Proto, pc: usize, reg: usize) -> bool {
    let (name, kind) = basic_get_obj_name(proto, pc, reg);
    // C: if (what != strlocal && what != strupval) name = NULL;
    if kind == "local" || kind == "upvalue" {
        name == "_ENV"
    } else {
        false
    }
}

/// 构造寄存器值的变量信息字符串 — 对应 C 的 varinfo
///
/// C 实现:
/// ```c
/// static const char *varinfo (lua_State *L, const TValue *o) {
///   CallInfo *ci = L->ci;
///   const char *name = NULL;
///   const char *kind = NULL;
///   if (isLua(ci)) {
///     kind = getupvalname(ci, o, &name);
///     if (!kind) {
///       int reg = instack(ci, o);
///       if (reg >= 0)
///         kind = getobjname(ci_func(ci)->p, currentpc(ci), reg, &name);
///     }
///   }
///   return formatvarinfo(L, kind, name);
/// }
/// ```
///
/// Rust 版本直接接收寄存器编号（调用方已知），通过 get_obj_name 获取
/// kind 和 name，返回 " (kind 'name')" 或空字符串。
fn varinfo_str<'a>(stack: &[TValue<'a>], func: usize, pc: usize, reg: usize) -> String {
    let proto = match stack.get(func) {
        Some(TValue::LClosure(c)) => &c.proto,
        _ => return String::new(),
    };
    let (name, kind) = get_obj_name(proto, pc, reg);
    if kind.is_empty() {
        String::new()
    } else {
        format!(" ({} '{}')", kind, name)
    }
}

pub(crate) fn varinfo_str_state<'a>(state: &LuaState<'a>, reg: usize) -> String {
    // 帧有效性: base 为 0 或越界表示当前无 Lua 帧 (对应 C 的 isLua(L->ci) 检查)
    if state.base == 0 || state.base > state.top {
        return String::new();
    }
    varinfo_str(&state.stack, state.cur_func(), state.pc, reg)
}

/// 变量来源：用于索引错误时附加变量名信息
pub enum VarSource {
    /// 寄存器号（相对于 base，0-based）
    Reg(usize),
    /// 上值索引
    Upval(usize),
    /// 无来源信息
    None,
}

/// 生成索引错误的变量信息字符串
/// 对应 C 的 varinfo(L, o): 通过寄存器号或上值索引获取变量信息
fn index_varinfo<'a>(state: &LuaState, source: VarSource) -> String {
    match source {
        VarSource::Reg(reg) => varinfo_str_state(state, reg),
        VarSource::Upval(idx) => {
            if state.base == 0 || state.base > state.top {
                return String::new();
            }
            let proto = match &state.stack[state.cur_func()] {
                TValue::LClosure(c) => &c.proto,
                _ => return String::new(),
            };
            if idx < proto.upvalues.len() {
                if let Some(ref name) = proto.upvalues[idx].name {
                    return format!(" (upvalue '{}')", lua_string_as_str(name));
                }
            }
            String::new()
        }
        VarSource::None => String::new(),
    }
}

/// 检查错误消息是否已包含 source:line 前缀
/// 用于避免 error()/assert() 等已添加前缀的错误消息被重复添加
/// 匹配模式: "source:line: " 其中 line 是数字
fn has_source_line_prefix(msg: &str) -> bool {
    let bytes = msg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            // 找到 ":数字"，继续查找数字后的 ": "
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' && j + 1 < bytes.len() && bytes[j + 1] == b' ' {
                return true;
            }
        }
        i += 1;
    }
    false
}

// ============================================================================
// VmExecutor
// ============================================================================

// probe_livetop: 边界 live top 不变量诊断计数 (见 VmExecutor::report_livetop)
#[cfg(feature = "probe_livetop")]
static LIVE_TOP_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct VmExecutor;

impl VmExecutor {
    pub fn execute_with_state<'a>(state: &mut LuaState<'a>) -> Result<VmResult<'a>, VmError<'a>> {
        Self::execute_loop(state)
    }

    /// 当前帧的**真实**栈上界 (C 的 `ci->top`), 只读版
    /// [`LuaState::recompute_lua_frame_ceiling`] —— 不写回字段。
    ///
    /// 用于边界不变量诊断与 debug 断言: `state.lua_frame_ceiling` 可能被嵌套 VM
    /// (元方法 / hook / C 函数回调) 遗留的帧上界覆盖, 而**帧内寄存器的真实窗口**
    /// 只由当前帧决定 —— `top` 的不变量要对着它检查。
    /// 非 Lua 帧 (C 帧 / 帧信息缺失) 返回字段现值 (保守)。
    #[cfg(any(debug_assertions, feature = "probe_livetop"))]
    fn true_live_ceiling(state: &LuaState) -> usize {
        let base = state.base;
        if base == 0 {
            return state.lua_frame_ceiling;
        }
        let func = base - 1;
        match state.stack.get(func) {
            Some(TValue::LClosure(c)) => {
                let fsize = func + 1 + c.proto.max_stack_size as usize;
                match state.call_stack.last() {
                    Some(ci) if ci.func as usize == func && ci.top != 0 => ci.top as usize,
                    _ => fsize,
                }
            }
            _ => state.lua_frame_ceiling,
        }
    }

    /// `probe_livetop` 诊断: 报告「指令边界 live top 低于帧上界」的漏点。
    ///
    /// 不变量: 每条指令开始时 `state.top >= ` 当前 Lua 帧的真实上界 —— 帧内寄存器读、
    /// GC 根扫描 `[..top)`、hook 帧起点都依赖它。抬升由「改变了 top / 上界的指令」在
    /// 收尾处完成 (见 [`LuaState::sync_live_top`] 与其调用点); 漏一处就会在这里报出来。
    /// tests_lua 全套应零输出 (`cargo build --release --features probe_livetop`)。
    #[cfg(feature = "probe_livetop")]
    #[cold]
    #[inline(never)]
    fn report_livetop(state: &LuaState, op: OpCode, pc: usize, bound: usize) {
        use std::sync::atomic::Ordering;
        let n = LIVE_TOP_MISSES.fetch_add(1, Ordering::Relaxed) + 1;
        eprintln!(
            "LIVETOP#{} op={:?}({}) pc={} base={} top={} bound={} ceiling={} mret={} stack_len={}",
            n,
            op,
            op as u8,
            pc,
            state.base,
            state.top,
            bound,
            state.lua_frame_ceiling,
            state.mret_end,
            state.stack.len(),
        );
    }

    #[cold]
    #[inline(never)]
    fn run_hooks<'a>(
        state: &mut LuaState<'a>,
        pc: usize,
        trace_level: u8,
    ) -> Result<i32, VmError<'a>> {
        state.pc = pc - 1; // 只有 hook 真的激活时才 sync
        if state.hook_mask & (4 | 8) != 0 {
            Self::traceexec_hooks(state)?;
        }
        #[cfg(debug_assertions)]
        if trace_level >= 1 {
            Self::trace_exec(state, trace_level);
        }
        Ok(state.hook_mask)
    }

    pub fn execute_loop<'a>(state: &mut LuaState<'a>) -> Result<VmResult<'a>, VmError<'a>> {
        // call_stack 已提升为 state.call_stack 字段，以支持协程挂起/恢复
        // 补齐帧寄存器 scratch (write_stack 无分支写的前提)
        state.pad_frame_scratch();

        // 调试跟踪：通过环境变量 LUA_VM_TRACE=1 启用
        // LUA_VM_TRACE=2 时额外打印完整栈内容
        // perf: 用 OnceLock 缓存,避免每次 execute_loop 都调用 getenv (1.28% → ~0%)
        #[cfg(debug_assertions)]
        let trace_level: u8 = *LUA_VM_TRACE_LEVEL.get_or_init(|| {
            std::env::var("LUA_VM_TRACE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        });
        #[cfg(not(debug_assertions))]
        let trace_level = 0;
        // [`Next::ReloadSynced`] 的一次性标志: 元方法压帧方已完成帧同步, 循环头
        // 跳过 varargprep 判定与 enter_frame_sync 的上界推导 (见循环头)。
        let mut meta_synced = false;
        'outer: loop {
            // perf: 中断检查 — 不再按指令摊销。信号中断 (SIGINT → laction 设置
            // INTERRUPTED) 的观测点移至所有向后跳转处 (JMP 回跳 / FORLOOP 继续 /
            // 条件跳回), 无限循环必然每迭代过一次回跳; 直线代码段由 pc 越界
            // 兜底 (同样带检查)。热循环指令前缀省去 tick 自增 + test + je。
            // 计数器在 state.tick (Cell): 回跳 handler 内增量 + 64 边界原子读。
            // (CI #90 实证: &mut tick 引用穿透 handler → FORLOOP 每次回跳内存
            // 往返, 整数 bench +27%; Cell 方案增量编译为 inc [rsi+off] 单指令。)

            // perf: code Vec 缓存 v2 — ptr+len 直接驻留主循环局部, 每指令零内存
            // 解引用。原 code_vec+ptr::eq 方案被 LLVM 识别 ptr::eq 为恒真, 编译回
            // 每指令 Rc→Vec 双 deref (汇编实证: movq 776(%rbp); movq (%rax))。
            // 现改由帧切换点 (CALL/TAILCALL/RETURN*/FORPREP/冷分发/pc 溢出/错误
            // 恢复) 显式 reload; 直线指令段内 state.cur_proto().code 保证不变 — code Rc 全树
            // 写点均为整体替换且伴随帧切换 (#136 审计)。
            // fast_unsafe 关闭时改用 Rc 句柄 + 边界检查索引 (安全等价, 每指令多一次
            // 边界检查与 Rc→Vec deref)。
            #[cfg(feature = "fast_unsafe")]
            let mut code_base: *const Instruction = state.cur_proto().code.as_ptr();
            #[cfg(feature = "fast_unsafe")]
            let mut code_len: usize = state.cur_proto().code.len();
            // perf: fast_unsafe 下 constants 也寄存器化 —— cur_proto() 方法借用
            // 整个 state，与 opcode 臂的 &mut state.drop_queue 字段借用冲突；
            // 裸指针缓存让 constants_slice 独立于 state 借用（帧切换点经 reload_istream 重载）。
            #[cfg(feature = "fast_unsafe")]
            let mut constants_ptr: *const TValue<'a> = state.cur_proto().constants.as_ptr();
            #[cfg(feature = "fast_unsafe")]
            let mut constants_len: usize = state.cur_proto().constants.len();
            #[cfg(not(feature = "fast_unsafe"))]
            let mut code_rc: Rc<Vec<Instruction>> = Rc::clone(&state.cur_proto().code);
            // perf: 安全构建下 constants 也做局部 Rc 缓存 —— cur_proto() 方法借用
            // 整个 state，与 stack_slice! 的 &mut state.stack 字段借用冲突；
            // 局部 Rc 让 constants_slice 独立于 state 借用（帧切换点经 reload_istream 重载）。
            #[cfg(not(feature = "fast_unsafe"))]
            let mut constants_rc: Rc<Vec<TValue<'a>>> = Rc::clone(&state.cur_proto().constants);

            // perf: 当前闭包上值表寄存器化 — 对应 C luaV_execute 的局部 `cl`
            // (src/lvm.c:1199 `LClosure *cl;` / 1210 `cl = ci_func(ci);`)。帧内不变,
            // 帧切换点经 reload_istream! 重载; 上值访问直接解引用本指针, 免去每指令
            // 经 state.closure 分支 + RefCell 指针派生。
            #[cfg(feature = "fast_unsafe")]
            let mut cl_upvals: *const UpValVec<'a> = state.closure_upvals().as_ptr();

            // perf: base 寄存器化 — 与 pc 同帧不变式。帧切换点经 reload_istream!
            // (内部的 sync_base_top!) 从 state.base 重载; CALL 的 Fast 分支
            // (pure builtin, 帧未切) 跳过重载, 与 code/constants 缓存的前提一致。
            let mut base: usize = state.base;
            // perf: 帧内栈切片基址 — op_* 收到以 base 为 0 号槽、长度 = live top
            // 的切片, 直接按 A/B/C 字段索引, 省去 Self::ra/rb/rc 的 base 加法与
            // top 形参 (边界即 stack.len())。帧切换
            // (reload_istream!)、栈扩容点 (VARARG/VARARGPREP) 与 hook 回调后刷新。
            // fast_unsafe 下用裸指针拼接切片 (省去每指令 sub-slice 边界检查);
            // 关闭时退回安全检查的 sub-slice。
            #[cfg(feature = "fast_unsafe")]
            let mut stack_base: *mut TValue<'a> = unsafe { state.stack.as_mut_ptr().add(base) };
            // perf: live top 寄存器化 —— 不再每条指令 load state.top (切片长度
            // = top - base 就地做一次减法)。live top 只会在「产出点 / 帧切换 /
            // 栈扩容 / hook」处变化, 刷新点 = 入口抬升、reload_istream!/
            // sync_base_top! (帧切换/扩容/hook) 以及 CALL 的 pure 快路径与表读
            // 融合调用 (call_pure_builtin 收尾的 sync_live_top 是唯一会让 top
            // **下降**的直线指令路径, 那里走 sync_top!)。
            // 其余点 (元方法 / __index / __newindex 等) 只会把 top 抬高 —— 陈旧值
            // 是低报 (缓存 top < 真实 top), 而寄存器号恒 < 帧上界 ≤ 低报值, 故不
            // 影响任何寄存器访问; 低报不变量由 stack_slice! 的 debug_assert 守卫。
            #[cfg(feature = "fast_unsafe")]
            let mut top: usize;
            #[cfg(feature = "fast_unsafe")]
            macro_rules! stack_slice {
                () => {{
                    debug_assert!(
                        top >= base && top <= state.top,
                        "top 缓存越界: top={} base={} state.top={}",
                        top,
                        base,
                        state.top
                    );
                    unsafe { std::slice::from_raw_parts_mut(stack_base, top - base) }
                }};
            }
            #[cfg(not(feature = "fast_unsafe"))]
            macro_rules! stack_slice {
                () => {
                    &mut state.stack[base..state.top]
                };
            }
            // top 缓存刷新 (只刷 top): 用于不移动栈、不改变 base 的收尾点
            // (pure 内建调用 / 表读融合调用把 top 压低)。安全构建不缓存 top。
            #[cfg(feature = "fast_unsafe")]
            macro_rules! sync_top {
                ($st:expr) => {
                    top = $st.top;
                };
            }
            #[cfg(not(feature = "fast_unsafe"))]
            macro_rules! sync_top {
                ($st:expr) => {};
            }
            // base/top 缓存刷新 (fast_unsafe 下连带栈基址): 帧切换 / 栈扩容 /
            // hook 回调后调用 (栈可能已移动, base 可能已变 —— 如 VARARGPREP 的
            // 变参区下沉)。安全构建下只刷新 base。
            macro_rules! sync_base_top {
                ($st:expr) => {{
                    base = $st.base;
                    #[cfg(feature = "fast_unsafe")]
                    {
                        top = $st.top;
                        stack_base = unsafe { $st.stack.as_mut_ptr().add(base) };
                    }
                }};
            }
            let mut trap: i32 = state.hook_mask;

            // C 形状 pc 寄存器化 — 对应 C luaV_execute 的局部 pc (vmfetch: i = *(pc++))。
            // 主循环仅在帧切换点 (CALL/TAILCALL/RETURN*/cold dispatch/FORPREP 后) 从
            // state.pc 重载; 直线指令零 pc 内存往返 (HEAD: 每指令 1 load + 1 store)。
            // 慢路径 (元方法/错误) 进入前 sync state.pc = cur, 对应 C 的 savepc。
            // handler 三类 (处理臂把 `Next` 交回主循环, 由分发后的单一 `match next` 写 pc):
            //   deleted — 直线指令, 无 pc 改动 (循环头 fetch 已推进);
            //   param   — 算术/跳转/比较: 返回 Next (Continue/Skip/Jump) /
            //             慢路径 sync (cur 参数, 慢路径内 state.pc = cur);
            //   flow    — 帧切换/冷分发: state.pc = cur → handler → pc = state.pc +
            //             code_ptr/code_len 从 state.cur_proto().code 重载。
            #[cfg(feature = "fast_unsafe")]
            let mut pc_ptr: *const Instruction = unsafe { code_base.add(state.pc) };
            #[cfg(not(feature = "fast_unsafe"))]
            let mut pc: usize = state.pc;

            // pc 抽象层 — fast_unsafe 下 pc 是裸指针 (`pc_ptr` 指向**下一条**指令,
            // 与 C 的局部 pc 同形: 循环头 fetch 已自增), 安全版下是索引 (`pc`)。
            //   next_pc!() — 下一条指令索引 (handler 参数 / hook / tick)
            //   cur_pc!()  — 当前指令索引 (C 的 cur / savepc 基准)
            //   set_pc!(v) — 跳到索引 v (跳转 / 帧恢复后的重载)
            // 主分发的每个处理臂只返回 `Next`, pc 推进/跳转由分发之后**唯一的**
            // `match next` 分支落地 (见主分发尾部)。
            macro_rules! next_pc {
                () => {{
                    #[cfg(feature = "fast_unsafe")]
                    let __pc: usize = unsafe { pc_ptr.offset_from(code_base) as usize };
                    #[cfg(not(feature = "fast_unsafe"))]
                    let __pc: usize = pc;
                    __pc
                }};
            }
            macro_rules! cur_pc {
                () => {
                    next_pc!() - 1
                };
            }
            macro_rules! set_pc {
                ($v:expr) => {{
                    let __pc: usize = $v;
                    #[cfg(feature = "fast_unsafe")]
                    {
                        let __v: usize = $v;
                        pc_ptr = unsafe { code_base.add(__v) };
                    }
                    #[cfg(not(feature = "fast_unsafe"))]
                    {
                        pc = __pc;
                    }
                }};
            }

            // 算术臂的错误同步 — 对应 C 的 savepc: 慢路径 (元方法/错误) 进入前
            // state.pc = cur。只作用于错误路径, 不参与 pc 推进。
            macro_rules! sync_err {
                ($r:expr) => {
                    match $r {
                        Ok(v) => Ok(v),
                        Err(err) => {
                            state.pc = cur_pc!();
                            trap = state.hook_mask;
                            Err(err)
                        }
                    }
                };
            }

            // 下一条要执行的指令是否为 `VARARGPREP` —— 从**已缓存**的指令流读 (与循环头
            // fetch 同一来源), 供热臂 (CALL/TAILCALL) 免去 `state.cur_proto().code` 的 Rc→Vec deref。
            // fast_unsafe 直接读 pc_ptr (已同步的「下一条指令」); 安全版按 `$pc` 索引读。
            // 参数 `$pc` 必须是已同步的「下一条指令索引」(CALL 的 Reload 臂 / TAILCALL 臂
            // 都在 reload_istream 之后, 即被调帧的入口 pc)。
            macro_rules! next_is_varargprep_at {
                ($pc:expr) => {{
                    #[cfg(feature = "fast_unsafe")]
                    let __inst: Instruction = unsafe { *pc_ptr };
                    #[cfg(not(feature = "fast_unsafe"))]
                    let __inst: Instruction = code_rc[$pc];
                    opcodes::get_opcode(__inst) == OpCode::VARARGPREP
                }};
            }

            // 进入 VM 时刷新最内层 Lua 帧上界 (覆盖所有进入路径: CLI docall / capi lua_call /
            // 协程 resume / 元方法 pcall; C 帧保持原值), 并（非 VARARGPREP 入口时）把 live top
            // 抬回指令边界上界: 恢复点 (pcall / 协程 resume / 元方法 continuation) 进入时 top
            // 可能停在上次产出末尾, 而进入后的第一条指令要求「边界 top ≥ 帧上界」(寄存器读
            // 上界 / GC 根范围 / hook 帧起点)。例外: 入口指令是 `VARARGPREP` 时保持帧入口压好的
            // 「实参末尾」(见其处理器)。
            // perf: 两个步骤融合为一次帧上界推导 (每次帧切换省一次 call_stack 顶访问)。
            if meta_synced {
                // 元方法压帧路径: call_meta_push 已把 top / lua_frame_ceiling 设为
                // 新帧上界, 且新帧必为定参闭包 (首指令不可能是 VARARGPREP) ——
                // 整轮推导纯属重复。只补 mret_end 的保守抬升 (通常 ≤ 上界, 一次
                // 比较即过; 保留它是为了不丢失「产出末尾高于帧上界」时的 GC 根覆盖)。
                meta_synced = false;
                if state.top < state.mret_end {
                    state.top = state.mret_end;
                }
            } else if next_is_varargprep_at!(pc) {
                state.recompute_lua_frame_ceiling();
            } else {
                state.enter_frame_sync();
            }
            // 入口抬升后刷新 top 缓存 (base/栈基址未变; VARARGPREP 入口例外:
            // top 是实参末尾, 缓存值与之逐位一致, 该指令收尾处再刷新)
            sync_top!(state);

            // 帧切换后刷新指令流缓存 (fast_unsafe: 裸指针四件套, 免每指令 deref;
            // 安全版: Rc 句柄, 索引时边界检查)。调用点: CALL/TAILCALL/RETURN*/
            // FORPREP/冷分发/错误恢复。base 同步刷新 (见上方 base 寄存器化注释)。
            macro_rules! reload_istream {
                ($st:expr) => {
                    // perf: 帧上界由紧随其后的 `continue 'outer` 循环头统一刷新
                    // (reload_istream! 的唯一调用点后必然重入 outer 循环), 此处不再重复计算。
                    #[cfg(feature = "fast_unsafe")]
                    {
                        // perf: 一次解引用 state.closure 派生 code/constants/upvals
                        // 三组指针 —— 原写法 4 次 cur_proto()/closure_upvals() 每次
                        // 都要过一遍 Option 判别与 Rc→Proto 链 (帧切换热路径)。
                        let (proto, upvals) = match $st.closure.as_ref() {
                            Some(cl) => (&cl.proto, &cl.upvals),
                            None => (&$st.fallback_proto, &$st.empty_upvals),
                        };
                        code_base = proto.code.as_ptr();
                        code_len = proto.code.len();
                        constants_ptr = proto.constants.as_ptr();
                        constants_len = proto.constants.len();
                        // 当前闭包已随帧切换 — 重载上值表指针 (对应 C 的 cl = ci_func(ci))
                        cl_upvals = upvals.as_ptr();
                        // pc_ptr 同步到新指令流 (对应 C 的 pc = ci->u.l.savedpc)
                        pc_ptr = unsafe { code_base.add($st.pc) };
                    }
                    #[cfg(not(feature = "fast_unsafe"))]
                    {
                        code_rc = Rc::clone(&$st.cur_proto().code);
                        constants_rc = Rc::clone(&$st.cur_proto().constants);
                        pc = $st.pc;
                    }
                    // 帧切换 / 冷分发后栈可能已扩容移动, base/top/栈基址一并刷新
                    sync_base_top!($st);
                    trap = $st.hook_mask;
                };
            }

            // 帧切换入口不变量: 当前指令流必须以上述返回指令结尾。
            // perf: 原先用 release 断言, 每次 CALL/RETURN 后的 'outer 迭代都要
            // 读 `state.cur_proto().code.last()` + 5 路 match; 该不变量只在调试/测试期需要,
            // 改为 debug_assert 后热路径零成本。
            debug_assert!(match state
                .cur_proto()
                .code
                .last()
                .map(|i: &u32| opcodes::get_opcode(*i))
            {
                Some(OpCode::RETURN) => true,
                Some(OpCode::RETURN0) => true,
                Some(OpCode::RETURN1) => true,
                _ => false,
            });

            loop {
                macro_rules! try_inst {
                    ($expr:expr) => {
                        match $expr {
                            Ok(v) => v,
                            Err(e) => {
                                core::hint::cold_path();
                                match Self::handle_instruction_error(state, e)? {
                                    ErrOutcome::Continue => {
                                        continue 'outer;
                                    }
                                    ErrOutcome::Return(r) => return Ok(r),
                                }
                            }
                        }
                    };
                }

                // 越界防御: 仅 debug 生效。release 下依赖编译器保证字节码末尾必有
                // RETURN/RETURN0/RETURN1 (close_func 必然 return_stat_gen)，与 C 的
                // luaV_execute 一致 — C 无每指令边界检查，pc 越界是损坏字节码的 UB。
                // 顶部 assert!(code.last() 是 RETURN) 提供 release 下的损坏字节码防线。
                debug_assert!(next_pc!() < state.cur_proto().code.len());

                // code 视图宏 — 与 constants_slice! 同理: cur_proto() 的整体借用
                // 与 opcode 臂的字段借用冲突, fast_unsafe 用裸指针, 安全版用 Rc 缓存。
                macro_rules! code_slice {
                    () => {{
                        #[cfg(feature = "fast_unsafe")]
                        unsafe {
                            std::slice::from_raw_parts(code_base, code_len)
                        }
                        #[cfg(not(feature = "fast_unsafe"))]
                        &code_rc[..]
                    }};
                }

                macro_rules! constants_slice {
                    ($st:expr) => {{
                        #[cfg(feature = "fast_unsafe")]
                        unsafe {
                            std::slice::from_raw_parts(constants_ptr, constants_len)
                        }
                        #[cfg(not(feature = "fast_unsafe"))]
                        &constants_rc[..]
                    }};
                }

                // vmfetch: 对应 C 的 `i = *(pc++)` —— fast_unsafe 走裸指针 (免边界检查),
                // 安全版走索引 (Rc→Vec deref + 边界检查)。自增后索引指向**下一条**指令,
                // 当前指令索引 = cur_pc!()。
                #[cfg(feature = "fast_unsafe")]
                let inst = unsafe {
                    let i = *pc_ptr;
                    pc_ptr = pc_ptr.add(1);
                    i
                };
                #[cfg(not(feature = "fast_unsafe"))]
                let inst = {
                    let i = code_rc[pc];
                    pc += 1;
                    i
                };
                let op = opcodes::get_opcode(inst);

                // base 寄存器化调试断言: 任何 handler 修改 state.base 必须经过
                // reload_istream 刷新点, 否则此处立即失败并指出 opcode。
                debug_assert_eq!(
                    base,
                    state.base,
                    "base cache diverged: op={:?} pc={} local={} state={}",
                    op,
                    cur_pc!(),
                    base,
                    state.base
                );
                // ci/base 一致性断言: 当前帧记录 (call_stack 栈顶, C 的 L->ci) 的
                // `func` 必须与 state.base 同步 —— `func + 1 == base`（VARARGPREP 位移
                // 二者一体调整）。入口帧（pcall / 协程体）没有记录 → 以 barrier 触底。
                debug_assert!(
                    state.call_stack.len() <= state.call_stack_barrier()
                        || state
                            .call_stack
                            .last()
                            .map_or(true, |f| f.func as usize + 1 == state.base),
                    "ci/base diverged: op={:?} pc={} base={} ci={:?}",
                    op,
                    cur_pc!(),
                    state.base,
                    state.call_stack.last().map(|f| (f.func, f.base, f.top))
                );

                // live top 恒不低于当前帧的寄存器上界 (在 hook 之前完成!): 帧内寄存器写在 top
                // 之下, 所有寄存器读以 top 为上界; 且 hook 帧/元方法帧都从 top 起压入 —— 若
                // hook 在抬高之前运行, 它的帧会盖住上一条指令的多返回值 (实测 db.lua/events.lua
                // 的 `{f(table.unpack(...))}` 丢元素)。
                //
                // perf: 抬升不再在此处**每条指令**做一次 (`max(产出末尾, 帧上界)` = 2 次字段读
                // + 比较 + 条件写), 改由「改变了 live top / 上界的那条指令」在收尾处调用
                // [`LuaState::sync_live_top`] 精确抬回 (与旧写法逐点等价, 见该函数文档)。
                //
                // 安全构建 (`--no-default-features`) 保留此处抬升: 它的 `read_stack` 以 top
                // 为寄存器读上界 (该函数的不变量说明), 需要「指令边界的 top ≥ 帧上界」。
                #[cfg(not(feature = "fast_unsafe"))]
                if op != OpCode::VARARGPREP {
                    state.sync_live_top();
                }
                // 边界不变量守卫: 抬升由改变了 top / 上界的指令在收尾处完成 (见
                // `LuaState::sync_live_top`), 漏一处即在此暴露 —— debug 构建直接断言
                // (与 base 缓存断言同类), `probe_livetop` 构建在 release 下报告。
                // 检查对象是**当前帧的真实上界**而非 `lua_frame_ceiling` 字段: 后者可能
                // 被嵌套 VM (hook / 元方法 / C 回调) 遗留的帧上界覆盖 (见 true_live_ceiling)。
                // 该守卫在普通 release 构建下**完全编译掉** (零每指令开销): 只在 debug
                // 构建 (cargo test) 或 probe_livetop 构建下存在。
                #[cfg(all(
                    feature = "fast_unsafe",
                    any(debug_assertions, feature = "probe_livetop")
                ))]
                if op != OpCode::VARARGPREP {
                    let boundary_bound = Self::true_live_ceiling(state);
                    debug_assert!(
                        state.top >= boundary_bound,
                        "边界 top 低于帧上界: op={:?} pc={} top={} bound={} ceiling={} mret={}",
                        op,
                        cur_pc!(),
                        state.top,
                        boundary_bound,
                        state.lua_frame_ceiling,
                        state.mret_end
                    );
                    #[cfg(feature = "probe_livetop")]
                    if state.top < boundary_bound {
                        Self::report_livetop(state, op, cur_pc!(), boundary_bound);
                    }
                }

                // perf: hook 检查与调试跟踪合并为单次位测试, 且被测值是 `trap`
                // (state.hook_mask 的**循环局部寄存器缓存**)。`trace_level | trap` 为 0
                // 时 (bench/生产常态) 一条 or+jcc 跳过两个路径, 且循环头不再 load
                // state.hook_mask —— 该 load 变成 SSA phi: 只在「可能改变 hook_mask 的
                // 指令」收尾处重新读 (直线指令上被 GVN 折叠掉)。
                //
                // `trap` 刷新不变量 (取代 #147 的「必须每指令读 state.hook_mask」):
                //   ① 循环入口与 reload_istream!(帧切换点: CALL/TAILCALL/RETURN*/
                //      FORPREP/冷分发/错误恢复);
                //   ② 每条**可能回调 Lua/C 代码或分配**的指令收尾处: GET* 冷路径、
                //      SET* 两个分支 (漏斗分配 → 可能 GC → finalizer 里 sethook)、
                //      算术 MMBIN*、比较/排序的元方法冷路径、TEST/TESTSET、VARARG*、
                //      冷分发 (CONCAT/CLOSE/TFORCALL/NEWTABLE/SETLIST…, 经 reload)。
                //   只有这些点能执行 debug.sethook / lua_sethook, 漏一处 = 新装的
                //   line/count hook 在该指令边界不触发 (db.lua:491 的 VARARGPREP 场景
                //   即由 VARARGPREP 臂的刷新覆盖)。直线指令 (MOVE/LOAD*/GETUPVAL/NOT/
                //   FORLOOP/SETUPVAL…) 无从改变 hook_mask, 故不刷新。
                //
                // 测试整个低字节 (而非先 `& (4|8)`): 省一条 and; 代价是只装了
                // call/return hook 时也会进冷块 —— 块内 `trap & (4|8) == 0` 立即落出,
                // 与 C 的 luaG_traceexec 早退同义 (指令边界只可能触发 line/count hook)。
                // 不能 #[cfg(debug_assertions)] 裁掉本检查: release 构建也必须支持
                // line/count hook (db.lua 在 all.lua 正确性门禁内), 否则 release 下
                // debug.sethook("l"/"c") 静默失效。C 的 luaG_traceexec 同样每指令判读。
                if trace_level | trap as u8 != 0 && op != OpCode::VARARGPREP {
                    core::hint::cold_path();
                    trap = Self::run_hooks(state, next_pc!(), trace_level)?;
                    // hook 可能嵌套执行 Lua 导致栈扩容/移动 (base 不变, 但一并重取)
                    sync_base_top!(state);
                }

                #[cfg(not(feature = "fast_unsafe"))]
                let _fs = match state.stack.get(state.base.saturating_sub(1)) {
                    Some(TValue::LClosure(c2)) => c2.proto.max_stack_size as usize,
                    _ => usize::MAX,
                };
                #[cfg(not(feature = "fast_unsafe"))]
                DISPATCH_CTX.with(|c| c.set((state.top, state.base, next_pc!(), Some(op), _fs)));

                // live top 恒不低于当前帧的寄存器上界: 帧内寄存器写在 top 之下, 且所有寄存器
                // 读以 top 为上界 (safe 构建 read_stack 的断言). 个别指令会把 top 临时收到
                // 「本次调用的结果末尾」(对齐 C 的 `L->top = res + nres`), 在指令边界统一复原
                // —— 语义仍是 C 的 `ci->top`, 不是逐写维护 (写路径完全不碰 top).
                // 读边界 = max(帧寄存器上界, 最近一次多返回值产出的末尾) —— 正是 C 里
                // `L->top` 的含义: `ci->top` 覆盖帧内寄存器, 而多返回值 (OP_CALL/OP_VARARG
                // 的结果) 可能落在 `ci->top` 之上 (C 用 `L->top` 携带该位置, 其寄存器读
                // 不做边界检查; 本实现把它显式化)。

                // 主分发: 热门 opcode 内联处理, 冷门 opcode 路由到 #[cold] 函数
                // 提取冷门 opcode 改善 icache 密度 — 主循环代码体积减少约 40%
                // (perf 显示 execute_loop 占 10.65%, 主循环本身是 icache 敏感的热点)
                // 每个处理臂只返回 `Next`; pc 推进/跳转统一由分发之后的 `match next` 落地。
                // Continue = 循环头 fetch 已推进到下一条 (个别臂自行 set_pc! 后也返回
                // Continue, 表示 pc 已就位)。
                let next: Next = match op {
                    // === deleted 类: 直线指令 — 零 pc 内存操作 (循环头 pc+=1 覆盖推进) ===
                    // 数据移动/加载
                    OpCode::MOVE => {
                        Self::op_move(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    OpCode::LOADI => {
                        Self::op_loadi(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    OpCode::LOADF => {
                        Self::op_loadf(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    OpCode::LOADK => {
                        Self::op_loadk(
                            &mut state.drop_queue,
                            stack_slice!(),
                            constants_slice!(state),
                            inst,
                        );
                        Next::Continue
                    }
                    OpCode::LOADFALSE => {
                        Self::op_loadfalse(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    OpCode::LFALSESKIP => {
                        Self::op_lfalseskip(&mut state.drop_queue, stack_slice!(), inst);
                        // 跳过紧随其后的一条指令 (C: state.pc += 2, cur 基准)
                        Next::Skip
                    }
                    OpCode::LOADTRUE => {
                        Self::op_loadtrue(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    OpCode::LOADNIL => {
                        Self::op_loadnil(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    // === 热门 opcode: 表读 (GETTABUP/GETTABLE/GETI/GETFIELD 为 param-cur:
                    //     慢路径 sync state.pc = cur, 对应 C 的 savepc) ===
                    OpCode::GETUPVAL => try_inst!({
                        // safe 构建的 RefGuard 必须在 try_inst! (冷错误路径借用 &mut state)
                        // 之前释放, 故把整个取值过程收进块内。直接匹配字段取得 RefCell ——
                        // 借用仅覆盖 closure/empty_upvals 字段, 与后续 &mut
                        // state.stack/drop_queue 不冲突 (走 closure_upvals() 访问器会借用整个 state)。
                        #[cfg(not(feature = "fast_unsafe"))]
                        let upvals_guard = match &state.closure {
                            Some(cl) => cl.upvals.borrow(),
                            None => state.empty_upvals.borrow(),
                        };
                        #[cfg(feature = "fast_unsafe")]
                        let upvals: &UpValVec<'a> = unsafe { &*cl_upvals };
                        #[cfg(not(feature = "fast_unsafe"))]
                        let upvals: &UpValVec<'a> = &upvals_guard;
                        // open upvalue 使用绝对槽位 (非帧内相对下标), 故不能用 stack_slice!:
                        // 取 [0, live top) —— 指令边界处 live top 覆盖当前帧全部寄存器,
                        // 而被捕获的外层局部必在更低的槽位 (闭包创建时已存在)。
                        #[cfg(feature = "fast_unsafe")]
                        let upval_stack: &mut [TValue<'a>] = unsafe {
                            std::slice::from_raw_parts_mut(state.stack.as_mut_ptr(), state.top)
                        };
                        #[cfg(not(feature = "fast_unsafe"))]
                        let upval_stack: &mut [TValue<'a>] = &mut state.stack[..state.top];
                        Self::op_getupval(&mut state.drop_queue, upval_stack, base, inst, upvals)
                    }),
                    // 表读族一律热/冷分离: 快路径 (原始读命中, 有元表也可) 在 handler 内写完返回
                    // Ok(true) —— 它不回调 Lua、不分配, 故**不刷新** `trap` (hook_mask
                    // 缓存, 见循环头注释); 未命中交 `#[cold]` 版本, 那里可能跑 __index /
                    // 报错, 返回后刷新。
                    OpCode::GETTABUP => {
                        // fast_unsafe: 传入主循环缓存的闭包上值表指针 (对应 C 的 cl->upvals)
                        #[cfg(feature = "fast_unsafe")]
                        let r = Self::op_gettabup(base, state, inst, next_pc!(), cl_upvals);
                        #[cfg(not(feature = "fast_unsafe"))]
                        let r = Self::op_gettabup(base, state, inst, next_pc!());
                        try_inst!(match r {
                            Ok((true, new_pc)) => {
                                // 快路径可能已融合 pure 调用 (fuse_pure_call →
                                // call_pure_builtin 收尾的 sync_live_top 会压低 top)
                                sync_top!(state);
                                set_pc!(new_pc);
                                Ok(Next::Continue)
                            }
                            Ok((false, new_pc)) => {
                                // savepc: 慢路径入口前同步当前指令 (复用 new_pc,
                                // 省一次 next_pc!(); fast_unsafe 下是 offset_from)
                                state.pc = new_pc - 1;
                                let r = Self::op_gettabup_cold(base, state, inst);
                                trap = state.hook_mask;
                                r
                            }
                            Err(err) => Err(err),
                        })
                    }
                    OpCode::GETTABLE => try_inst!(match Self::op_gettable(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst
                    ) {
                        Ok(true) => Ok(Next::Continue),
                        Ok(false) => {
                            // savepc: 慢路径入口前同步当前指令
                            state.pc = cur_pc!();
                            let r = Self::op_gettable_cold(base, state, inst);
                            trap = state.hook_mask;
                            r
                        }
                        Err(err) => Err(err),
                    }),
                    OpCode::GETI => {
                        try_inst!(
                            match Self::op_geti(&mut state.drop_queue, stack_slice!(), inst) {
                                Ok(true) => Ok(Next::Continue),
                                Ok(false) => {
                                    // savepc: 慢路径入口前同步当前指令
                                    state.pc = cur_pc!();
                                    let r = Self::op_geti_cold(base, state, inst);
                                    trap = state.hook_mask;
                                    r
                                }
                                Err(err) => Err(err),
                            }
                        )
                    }
                    OpCode::GETFIELD => {
                        try_inst!(match Self::op_getfield(base, state, inst, next_pc!()) {
                            Ok((true, new_pc)) => {
                                // 快路径可能已融合 pure 调用 (fuse_pure_call →
                                // call_pure_builtin 收尾的 sync_live_top 会压低 top)
                                sync_top!(state);
                                set_pc!(new_pc);
                                Ok(Next::Continue)
                            }
                            Ok((false, new_pc)) => {
                                // savepc: 慢路径入口前同步当前指令 (复用 new_pc)
                                state.pc = new_pc - 1;
                                let r = Self::op_getfield_cold(base, state, inst);
                                trap = state.hook_mask;
                                r
                            }
                            Err(err) => Err(err),
                        })
                    }
                    // === 热门 opcode: 表写 (param-cur) ===
                    // 表写族同样热/冷分离, 但刷新 `trap` 必须**无条件**做: 快路径也会
                    // 经 table_set 漏斗分配 (可能触发 GC → finalizer 里 sethook),
                    // 慢路径还要跑 __newindex。
                    OpCode::SETTABUP => try_inst!({
                        let r = Self::op_settabup(base, state, inst);
                        trap = state.hook_mask;
                        match r {
                            Ok(true) => Ok(Next::Continue),
                            Ok(false) => {
                                // savepc: 慢路径入口前同步当前指令
                                state.pc = cur_pc!();
                                Self::op_settabup_cold(base, state, inst)
                            }
                            Err(err) => Err(err),
                        }
                    }),
                    OpCode::SETTABLE => try_inst!({
                        let r = Self::op_settable(base, state, inst);
                        trap = state.hook_mask;
                        match r {
                            Ok(true) => Ok(Next::Continue),
                            Ok(false) => {
                                // savepc: 慢路径入口前同步当前指令
                                state.pc = cur_pc!();
                                Self::op_settable_cold(base, state, inst)
                            }
                            Err(err) => Err(err),
                        }
                    }),
                    OpCode::SETI => try_inst!({
                        let r = Self::op_seti(base, state, inst);
                        trap = state.hook_mask;
                        match r {
                            Ok(true) => Ok(Next::Continue),
                            Ok(false) => {
                                // savepc: 慢路径入口前同步当前指令
                                state.pc = cur_pc!();
                                Self::op_seti_cold(base, state, inst)
                            }
                            Err(err) => Err(err),
                        }
                    }),
                    OpCode::SETFIELD => try_inst!({
                        let r = Self::op_setfield(base, state, inst);
                        trap = state.hook_mask;
                        match r {
                            Ok(true) => Ok(Next::Continue),
                            Ok(false) => {
                                // savepc: 慢路径入口前同步当前指令
                                state.pc = cur_pc!();
                                Self::op_setfield_cold(base, state, inst)
                            }
                            Err(err) => Err(err),
                        }
                    }),
                    // === 热门 opcode: 算术运算 (param-pc: 成功 *pc += 1 跳过 MMBIN) ===
                    OpCode::ADDI => try_inst!(sync_err!(Self::op_addi(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::ADDK => try_inst!(sync_err!(Self::op_addk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::SUBK => try_inst!(sync_err!(Self::op_subk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::MULK => try_inst!(sync_err!(Self::op_mulk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::MODK => try_inst!(sync_err!(Self::op_modk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::POWK => try_inst!(sync_err!(Self::op_powk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::DIVK => try_inst!(sync_err!(Self::op_divk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::IDIVK => try_inst!(sync_err!(Self::op_idivk(
                        &mut state.drop_queue,
                        stack_slice!(),
                        constants_slice!(state),
                        inst,
                    ))),
                    OpCode::ADD => try_inst!(sync_err!(Self::op_add(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::SUB => try_inst!(sync_err!(Self::op_sub(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::MUL => try_inst!(sync_err!(Self::op_mul(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::MOD => try_inst!(sync_err!(Self::op_mod(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::POW => try_inst!(sync_err!(Self::op_pow(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::DIV => try_inst!(sync_err!(Self::op_div(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    OpCode::IDIV => try_inst!(sync_err!(Self::op_idiv(
                        &mut state.drop_queue,
                        stack_slice!(),
                        inst,
                    ))),
                    // === 热门 opcode: 逻辑非 (deleted) ===
                    OpCode::NOT => {
                        Self::op_not(&mut state.drop_queue, stack_slice!(), inst);
                        Next::Continue
                    }
                    // === 热门 opcode: 跳转/比较 (param-pc; 比较冷路径带 cur sync) ===
                    OpCode::JMP => Self::op_jmp(inst, next_pc!()),
                    OpCode::EQ => try_inst!(match Self::op_eq(base, state, inst, next_pc!()) {
                        // 快路径未决出 → 慢路径 (元方法/错误); 结果统一由分发后的 pc 分支落地
                        // (冷路径内已 sync state.pc = cur)
                        Ok(Next::Continue) => Self::equal_jump_cold(state, base, inst, next_pc!()),
                        r => r,
                    }),
                    OpCode::LT => try_inst!(match Self::op_lt(base, state, inst, next_pc!()) {
                        Next::Continue =>
                            Self::order_jump_cold(state, base, inst, next_pc!(), TagMethod::Lt),
                        r => Ok(r),
                    }),
                    OpCode::LE => try_inst!(match Self::op_le(base, state, inst, next_pc!()) {
                        Next::Continue =>
                            Self::order_jump_cold(state, base, inst, next_pc!(), TagMethod::Le),
                        r => Ok(r),
                    }),
                    OpCode::EQK => Self::op_eqk(base, state, inst, next_pc!()),
                    OpCode::EQI => Self::op_eqi(base, state, inst, next_pc!()),
                    OpCode::LTI => try_inst!(match Self::op_lti(base, state, inst, next_pc!()) {
                        Next::Continue => Self::order_int_jump_cold(
                            state,
                            base,
                            inst,
                            next_pc!(),
                            false,
                            TagMethod::Lt,
                        ),
                        r => Ok(r),
                    }),
                    OpCode::LEI => try_inst!(match Self::op_lei(base, state, inst, next_pc!()) {
                        Next::Continue => Self::order_int_jump_cold(
                            state,
                            base,
                            inst,
                            next_pc!(),
                            false,
                            TagMethod::Le,
                        ),
                        r => Ok(r),
                    }),
                    OpCode::GTI => {
                        try_inst!(match Self::op_gti(base, state, inst, next_pc!()) {
                            Next::Continue => Self::order_int_jump_cold(
                                state,
                                base,
                                inst,
                                next_pc!(),
                                true,
                                TagMethod::Lt,
                            ),
                            r => Ok(r),
                        })
                    }
                    OpCode::GEI => {
                        try_inst!(match Self::op_gei(base, state, inst, next_pc!()) {
                            Next::Continue => Self::order_int_jump_cold(
                                state,
                                base,
                                inst,
                                next_pc!(),
                                true,
                                TagMethod::Le,
                            ),
                            r => Ok(r),
                        })
                    }
                    OpCode::TEST => Self::op_test(stack_slice!(), code_slice!(), inst, next_pc!()),
                    OpCode::TESTSET => Self::op_testset(
                        &mut state.drop_queue,
                        stack_slice!(),
                        code_slice!(),
                        inst,
                        next_pc!(),
                    ),
                    // === 热门 opcode: 调用/返回 (flow 类: sync → handler → 重载) ===
                    OpCode::CALL => try_inst!({
                        let r = Self::op_call(base, state, inst, next_pc!());
                        // 帧边界排空（判定与 match 结果无关 → 提到 match 之前，分支漏不掉）
                        state.drain_drop_queue_if_full();
                        trap = state.hook_mask;
                        match r {
                            // pure builtin: 帧未切, 缓存与 pc 均有效 (state.pc 已 +1 = 局部 pc),
                            // 跳过重载 (显式抬升在 call_pure_builtin 收尾处, 那里帧上界未变)。
                            Ok(CallOutcome::Fast) => {
                                // call_pure_builtin 收尾的 sync_live_top 可能把 top 压低
                                // (结果末尾 + 帧上界 < 调用前的多返回值末尾) —— 刷新 top 缓存
                                sync_top!(state);
                                Ok(Next::Continue)
                            }
                            Ok(CallOutcome::InPlace(ceiling, vararg)) => {
                                // 新 Lua 帧状态完全已知 (op_call_lclosure 已建立帧):
                                // 上界 = caller 给出的 ci.top; 变参帧的 live top 停在
                                // 实参末尾等 OP_VARARGPREP 消费 (对应 `'outer` 的
                                // VARARGPREP 判定), 非变参帧抬到帧上界。
                                state.lua_frame_ceiling = ceiling;
                                if !vararg {
                                    state.sync_live_top();
                                }
                                reload_istream!(state);
                                Ok(Next::Continue)
                            }
                            Ok(CallOutcome::Reload) => {
                                // 调用收尾的 live-top 抬升统一交给 `'outer` 循环入口:
                                // 那里先 `recompute_lua_frame_ceiling()`（换回**当前**帧的
                                // 上界），再在「下一条指令不是 VARARGPREP」时 sync_live_top。
                                // 不能在这里用调用前的 `lua_frame_ceiling` 抬升 —— 帧已切换
                                // （被调 Lua 帧）或嵌套 VM（pcall / coroutine.resume）遗留旧
                                // 上界，都会把 top 抬过头。
                                continue 'outer;
                            }
                            Err(e) => Err(e),
                        }
                    }),
                    OpCode::TAILCALL => try_inst!({
                        let r = Self::op_tailcall(base, state, inst, next_pc!());
                        if r.is_ok() {
                            state.drain_drop_queue_if_full();
                            continue 'outer;
                        }
                        r
                    }),
                    OpCode::RETURN => try_inst!({
                        let r = Self::op_return(base, state, inst, next_pc!());
                        set_pc!(state.pc);
                        Self::tick_check_interrupted(state, next_pc!())?;
                        state.drain_drop_queue_if_full();
                        match r {
                            Ok(Some(vr)) => return Ok(vr),
                            Ok(None) => {
                                // perf: 帧上界重算 + live top 抬升统一由循环头完成
                                // (recompute → sync_live_top → sync_top), 此处直接重入
                                continue 'outer;
                            }
                            Err(VmError::Yield(values)) => return Ok(VmResult::Yield { values }),
                            Err(e) => Err(e),
                        }
                    }),
                    OpCode::RETURN0 => try_inst!({
                        let r = Self::op_return0(state, inst, next_pc!());
                        set_pc!(state.pc);
                        Self::tick_check_interrupted(state, next_pc!())?;
                        state.drain_drop_queue_if_full();
                        match r {
                            Ok(Some(vr)) => return Ok(vr),
                            Ok(None) => {
                                // perf: 帧上界重算 + live top 抬升统一由循环头完成
                                // (recompute → sync_live_top → sync_top), 此处直接重入
                                continue 'outer;
                            }
                            Err(VmError::Yield(values)) => return Ok(VmResult::Yield { values }),
                            Err(e) => Err(e),
                        }
                    }),
                    OpCode::RETURN1 => try_inst!({
                        let r = Self::op_return1(base, state, inst, next_pc!());
                        Self::tick_check_interrupted(state, next_pc!())?;
                        state.drain_drop_queue_if_full();
                        match r {
                            Ok(Some(vr)) => return Ok(vr),
                            Ok(None) => {
                                // perf: 帧上界重算 + live top 抬升统一由循环头完成
                                // (recompute → sync_live_top → sync_top), 此处直接重入
                                continue 'outer;
                            }
                            Err(VmError::Yield(values)) => return Ok(VmResult::Yield { values }),
                            Err(e) => Err(e),
                        }
                    }),
                    // === 热门 opcode: numeric for 循环 ===
                    // FORLOOP 每迭代执行 (param-pc, 不产生错误); FORPREP 每循环一次
                    // (flow-lite: 成功直接写 state.pc = new_pc 后 continue 'outer,
                    //  失败经 sync_err! 回写 state.pc = cur 供报错行号使用)
                    OpCode::FORLOOP => {
                        Self::op_forloop(&mut state.drop_queue, stack_slice!(), inst, next_pc!())
                    }
                    OpCode::FORPREP => try_inst!({
                        let r = Self::op_forprep(state, base, inst, next_pc!());
                        if r.is_ok() {
                            continue 'outer;
                        }
                        r.map(|_| Next::Continue)
                    }),
                    // === MMBIN/MMBINI/MMBINK: 元方法占位 (param-cur: pi = code[cur-1],
                    //     try_*_tm 前 sync state.pc = cur) ===
                    OpCode::MMBIN => try_inst!({
                        let r = Self::op_mmbin(state, base, inst, next_pc!());
                        trap = state.hook_mask;
                        r
                    }),
                    OpCode::MMBINI => try_inst!({
                        let r = Self::op_mmbini(state, base, inst, next_pc!());
                        trap = state.hook_mask;
                        r
                    }),
                    OpCode::MMBINK => try_inst!({
                        let r = Self::op_mmbink(state, base, inst, next_pc!());
                        trap = state.hook_mask;
                        r
                    }),
                    // === VARARG/VARARGPREP: vararg 调用热路径 (pass(...) 每次调用都
                    //     执行 VARARGPREP + VARARG), 从 cold dispatch 移入 (param-cur) ===
                    OpCode::VARARG => try_inst!({
                        let r = Self::op_vararg(state, base, inst, next_pc!());
                        if r.is_ok() {
                            // OP_VARARG 只写 mret_end (MULTRET 展开末尾), 可能高于 live top —
                            // 收尾处抬回边界 (见 LuaState::sync_live_top); 紧跟的
                            // OP_CALL/OP_RETURN b==0 与 OP_SETLIST c==0 按 mret_end 取个数。
                            state.sync_live_top();
                            sync_base_top!(state);
                        }
                        trap = state.hook_mask;
                        r
                    }),
                    OpCode::VARARGPREP => try_inst!({
                        let r = Self::op_varargprep(state, inst, next_pc!());
                        if r.is_ok() {
                            // perf: VARARGPREP 调整 state.base/ci.func/ci.top (变参区下沉,
                            // func 上移 `totalargs + 1`) — 唯一不经帧切换的 base 写点,
                            // 返回后同步缓存 (单次 load; code/constants 不变, 免整 reload)。
                            // 帧入口把 live top 压成「实参末尾」供本指令消费; 之后恢复边界
                            // 上界 (抬升不能放在本指令之前 —— 见 VARARGPREP 例外的说明)。
                            // 顺序: 先抬 top 再 sync_base_top (后者按新 base/top 刷新缓存)。
                            state.sync_live_top();
                            sync_base_top!(state);
                        }
                        trap = state.hook_mask;
                        r
                    }),
                    // === 闭包创建/关闭: 常态不切帧, 留在热循环 ===
                    // perf: 原先走冷分发 + 整轮 'outer 重入 (重算帧上界/top 抬升/
                    // 指令流缓存)。这里只做必要刷新: 分配/关闭可能触发 GC finalizer,
                    // 嵌套 VM 可能扩容并移动栈 Vec —— 仅重取栈基址与 top 缓存;
                    // code/base/closure 均不变 (嵌套 VM 正常返回时会恢复)。
                    OpCode::CLOSURE => try_inst!({
                        state.pc = cur_pc!();
                        let r = Self::op_closure(base, state, inst);
                        #[cfg(feature = "fast_unsafe")]
                        {
                            stack_base = unsafe { state.stack.as_mut_ptr().add(base) };
                        }
                        // GC finalizer (__gc 元方法) 可经嵌套 VM 在收尾处把 live top
                        // 压到结果末尾 —— 抬回指令边界上界 (与旧冷分发臂语义一致)。
                        state.sync_live_top();
                        sync_top!(state);
                        trap = state.hook_mask;
                        r.map(|_| Next::Continue)
                    }),
                    // OP_CLOSE 仅当存在 to-be-closed 变量时才可能执行 __close 元方法
                    // (会切帧/迁移 pc) —— 该情形回退冷分发 + 循环头重载。
                    OpCode::CLOSE => try_inst!({
                        if state.tbc_list.is_none() {
                            state.pc = cur_pc!();
                            let r = Self::op_close(base, state, inst);
                            #[cfg(feature = "fast_unsafe")]
                            {
                                stack_base = unsafe { state.stack.as_mut_ptr().add(base) };
                            }
                            // 同 CLOSURE: 无 TBC 时可能触发 GC finalizer, 抬回边界
                            state.sync_live_top();
                            sync_top!(state);
                            trap = state.hook_mask;
                            r.map(|_| Next::Continue)
                        } else {
                            state.pc = cur_pc!();
                            let r = Self::dispatch_cold_opcodes(base, state, op, inst);
                            if r.is_ok() {
                                // TBC 慢路径: __close 可能切帧, 交给循环头完整重载
                                continue 'outer;
                            }
                            r.map(|_| Next::Continue)
                        }
                    }),
                    OpCode::LOADKX
                    | OpCode::SETUPVAL
                    | OpCode::NEWTABLE
                    | OpCode::SELF
                    | OpCode::BANDK
                    | OpCode::BORK
                    | OpCode::BXORK
                    | OpCode::SHLI
                    | OpCode::SHRI
                    | OpCode::BAND
                    | OpCode::BOR
                    | OpCode::BXOR
                    | OpCode::SHL
                    | OpCode::SHR
                    | OpCode::UNM
                    | OpCode::BNOT
                    | OpCode::LEN
                    | OpCode::CONCAT
                    | OpCode::TBC
                    | OpCode::TFORPREP
                    | OpCode::TFORCALL
                    | OpCode::TFORLOOP
                    | OpCode::SETLIST
                    | OpCode::GETVARG
                    | OpCode::ERRNNIL
                    | OpCode::EXTRAARG => try_inst!({
                        state.pc = cur_pc!();
                        let r = Self::dispatch_cold_opcodes(base, state, op, inst);
                        // 帧切换/冷分发后统一重载指令流 (pc/pc_ptr 与 code 同步)
                        reload_istream!(state);
                        if r.is_ok() && !next_is_varargprep_at!(pc) {
                            // 冷门 opcode 收尾: OP_CONCAT / OP_TFORCALL / OP_SETLIST /
                            // OP_CLOSE 等都可能把 live top 压到结果末尾或只写 mret_end;
                            // 抬回边界 (见 LuaState::sync_live_top)。例外: 帧入口 (TFORCALL
                            // 的 Lua 迭代器) 把 top 压成实参末尾等 OP_VARARGPREP 消费时不抬。
                            // 注意: 成功路径经 `Next::Continue` 留在内层循环, 不会经过
                            // 'outer 循环头的统一抬升 —— 此处必须自己完成。
                            state.sync_live_top();
                            // 抬升发生在 reload_istream! 之后 —— top 缓存按抬升后的
                            // 值重取 (否则 frame 入口的实参末尾会低报)
                            sync_top!(state);
                        }
                        r.map(|_| Next::Continue)
                    }),
                };

                // pc 落地: 全主循环唯一的推进/跳转写点 (处理臂只返回 `Next`)。
                //   Continue — 循环头 fetch 已推进到下一条, 或臂内已自行 set_pc!;
                //   Skip     — param-pc 语义: 跳过紧随其后的 MMBIN;
                //   Jump(i)  — 绝对跳到索引 i。
                // Skip/Jump 刷新 `trap` (state.hook_mask 缓存, 见循环头注释)。
                match next {
                    Next::Continue => {}
                    Next::Reload => continue 'outer,
                    // 元方法压帧: 帧同步已由 call_meta_push 完成, 循环头跳过重复推导
                    Next::ReloadSynced => {
                        meta_synced = true;
                        continue 'outer;
                    }
                    Next::Skip => {
                        set_pc!(next_pc!() + 1);
                        trap = state.hook_mask;
                    }
                    Next::Jump(new_pc) => {
                        if new_pc <= cur_pc!() {
                            try_inst!(Self::backedge_tick(state, new_pc));
                        }
                        set_pc!(new_pc);
                    }
                }
            }
        }
    }

    /// 指令错误处理 — 从 execute_loop 主循环提取的冷路径 (原内联 ~270 行
    /// Err 巨块, 抽出后主循环寄存器压力显著下降, pc 可望驻留寄存器)。
    ///
    /// 语义与原内联块完全一致:
    /// - Yield → Ok(ErrOutcome::Return(Yield)) (caller 直接返回)
    /// - close continuation / pcall 保护恢复后继续执行 →
    ///     Ok(ErrOutcome::Continue) (caller 重载 pc = state.pc 后 continue)
    /// - 错误未被任何保护捕获 → Err(current_error) (caller 经 ? 传播)
    #[cold]
    #[inline(never)]
    fn handle_instruction_error<'a>(
        state: &mut LuaState<'a>,
        e: VmError<'a>,
    ) -> Result<ErrOutcome<'a>, VmError<'a>> {
        if let VmError::Yield(values) = e {
            return Ok(ErrOutcome::Return(VmResult::Yield { values }));
        }
        let mut current_error = e;
        loop {
            // close continuation error 处理 — 对应 C Lua 的 precover + finishpcallk +
            // luaF_close 机制（CIST_RECST 保存错误状态后继续关闭剩余 TBC 变量）
            //
            // 当 __close 元方法 error 时，error 传播到 execute_loop。
            // 若栈顶 PP 是 is_close_continuation + saved_filled（即 __close 是被
            // yield 穿过的 close continuation），则：
            //   1. pop PP，恢复 close 调用者（如 foo）的执行上下文
            //   2. 保存 error 值到 close_error_status（模拟 CIST_RECST）
            //   3. 调用 func::close 继续关闭剩余 TBC 变量
            //      - 成功：检查 close_error_status，若有 pending error 则 fall through
            //        到 pcall 处理；否则继续 execute_loop
            //      - yield：返回 Yield
            //      - 出错：更新 current_error，fall through 到 pcall 处理
            if state
                .pcall_protection_stack
                .last()
                .map_or(false, |t| t.saved_filled && t.is_close_continuation)
            {
                let pp = state.pcall_protection_stack.pop().unwrap();
                // 恢复 close 调用者的执行上下文 (对应 C 的 L->ci = ci->previous)
                // cur_proto 派生自 closure，无需单独恢复 code/constants/protos
                state.base = pp.saved_base;
                state.pc = pp.saved_pc;
                state.num_params = pp.saved_num_params;
                state.is_vararg = pp.saved_is_vararg;
                state.proto_flag = pp.saved_proto_flag;
                state.nextraargs = pp.saved_nextraargs;
                state.closure = pp.saved_closure;
                state.tbc_list = pp.saved_tbc_list;
                // 截断栈，移除 __close 函数的帧
                state.truncate_live(pp.func_idx);
                // 保存 error 值到 close_error_status（供 func::close 和后续传播使用）
                // 保留 last_error_value，让 func::close 读取它作为 current_err
                // （对应 C Lua 的 CIST_RECST 保存错误状态，luaF_close 用 status 读取）
                if state.last_error_value.is_none() {
                    state.last_error_value = Some(match &current_error {
                        VmError::RuntimeErrorValue(val) => val.clone(),
                        VmError::RuntimeError(s) => state.intern_str(s),
                        _ => state.intern_str(&format!("{}", current_error)),
                    });
                }
                let error_val = state.last_error_value.clone().unwrap();
                state.last_error_msg.clear();
                state.close_error_status = Some(error_val);
                // 调用 func::close 继续关闭剩余 TBC 变量
                // level = state.base（close 调用者的 base），status = 1（error），ynresults = 1
                match crate::func::close(state, state.base, 1, 1) {
                    Ok(()) => {
                        if let Some(err) = state.close_error_status.take() {
                            // 有 pending error，转换回 current_error，fall through 到 pcall 处理
                            state.last_error_value = Some(err.clone());
                            current_error = match err {
                                s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
                                    VmError::RuntimeError(s.to_string())
                                }
                                v => VmError::RuntimeErrorValue(v),
                            };
                            continue; // 下一轮迭代处理 pcall
                        }
                        // 无 pending error，继续 execute_loop
                        break;
                    }
                    Err(VmError::Yield(values)) => {
                        return Ok(ErrOutcome::Return(VmResult::Yield { values }));
                    }
                    Err(e2) => {
                        // close 出错（非 yield），更新 current_error，fall through 到 pcall
                        state.close_error_status = None;
                        current_error = e2;
                        continue;
                    }
                }
            }
            // 检查 pcall_protection_stack — 对应 C Lua 的 precover + finishpcallk
            // yield 穿过 pcall/xpcall 后，C 函数栈帧被销毁，但保护状态保留。
            // 当 inner_func 后续执行 error 时，由 execute_loop 处理 pcall/xpcall 的返回。
            // 只处理 saved_filled=true 的 PcallProtection（即被 yield 穿过的），
            // 避免误处理 state.pcall 的 LClosure 分支调用的 execute_loop 中的 error。
            // 跳过 is_close_continuation 的 PcallProtection：close continuation 的 error
            // 已在上面的 close continuation 分支处理。
            if state
                .pcall_protection_stack
                .last()
                .map_or(false, |t| t.saved_filled && !t.is_close_continuation)
            {
                // 获取 error 值（保留原始 TValue 类型，如 error({s}) 的表）
                let mut error_val =
                    state
                        .last_error_value
                        .clone()
                        .unwrap_or_else(|| match &current_error {
                            VmError::RuntimeErrorValue(val) => val.clone(),
                            VmError::RuntimeError(s) => state.intern_str(s),
                            _ => state.intern_str(&format!("{}", current_error)),
                        });
                state.last_error_value = None;
                state.last_error_msg.clear();

                // 关闭 TBC 变量 — 对应 C Lua 的 finishpcallk:
                // luaF_close(L, func, status, 1)
                // 当 error 穿过被 yield 的 pcall 时，需要关闭 pcall 保护范围内的
                // TBC 变量。使用 pcall 调用者（如 foo）的 closure_upvals/tbc_list/open_upval
                // (从 call_stack 栈顶 CallFrame 获取，保存的是 pcall 调用者的值)。
                // 若 barrier 触底（无内层帧，inner_func 直接 error），使用当前 state 的上下文。
                let pp_func_idx = state.pcall_protection_stack.last().unwrap().func_idx;
                let saved_ctx = if state.call_stack.len() > state.call_stack_barrier() {
                    if let Some(frame) = state.call_stack.last().cloned() {
                        let saved_cu =
                            std::mem::replace(&mut state.closure, frame.caller_closure.clone());
                        let saved_tl = std::mem::replace(
                            &mut state.tbc_list,
                            crate::objects::tbc_from_u32(frame.tbc_list),
                        );
                        Some((saved_cu, saved_tl))
                    } else {
                        None
                    }
                } else {
                    None
                };
                state.last_error_value = Some(error_val.clone());
                match crate::func::close(state, pp_func_idx, 1, 1) {
                    Ok(()) => {}
                    Err(VmError::Yield(values)) => {
                        if let Some((cu, tl)) = saved_ctx {
                            state.closure = cu;
                            state.tbc_list = tl;
                        }
                        return Ok(ErrOutcome::Return(VmResult::Yield { values }));
                    }
                    Err(_) => {}
                }
                // 获取最终 error 值（可能被 __close 更新）
                if let Some(final_err) = state.last_error_value.take() {
                    error_val = final_err;
                }
                state.last_error_msg.clear();

                // current_results 是当前要传递给 pcall/xpcall 的返回值
                // 初始为 [error_val]，因为 inner_func 执行了 error
                let mut current_results: Vec<TValue> = vec![error_val];
                // is_error 表示当前是否在处理 error（而非成功返回值）
                let mut is_error = true;

                // 循环处理所有 PcallProtection（从内到外）
                // 只处理 saved_filled=true 的 PcallProtection，
                // 遇到 shield（saved_filled=false，由 state.pcall push）时 break，
                // 使 error 传播到 state.pcall，而非被外层 PcallProtection 捕获。
                // 遇到 is_close_continuation 时也 break：close continuation 的 error
                // 已在上面的分支处理。
                // floor 化: 记录最外层被弹出的 filled 保护的地板 —— 它就是恢复
                // 执行点（该 pcall 的调用者）的 call_stack 地板, 内层残留帧全部截掉。
                let mut last_popped_cs_floor: Option<usize> = None;
                while let Some(protection) = state.pcall_protection_stack.last() {
                    if !protection.saved_filled {
                        break;
                    }
                    if protection.is_close_continuation {
                        break;
                    }
                    let protection = state.pcall_protection_stack.pop().unwrap();
                    last_popped_cs_floor = Some(protection.cs_floor);
                    // 恢复 pcall 调用者的执行上下文
                    state.base = protection.saved_base;
                    state.recompute_lua_frame_ceiling();
                    state.pc = protection.saved_pc;
                    state.num_params = protection.saved_num_params;
                    state.is_vararg = protection.saved_is_vararg;
                    state.proto_flag = protection.saved_proto_flag;
                    state.nextraargs = protection.saved_nextraargs;
                    state.closure = protection.saved_closure;
                    state.tbc_list = protection.saved_tbc_list;
                    // open_upval is now global, not saved/restored per-function

                    if is_error {
                        // 处理 error：pcall/xpcall 捕获 error
                        match protection.pcall_kind {
                            crate::state::PcallKind::Pcall => {
                                // pcall: 返回 (false, error_val)
                                state.truncate_live(protection.func_idx);
                                state.push_value(TValue::Boolean(false));
                                state.push_value(current_results[0].clone());
                                state.top = protection.func_idx + 2;
                                state.set_mret_end(state.top);
                                current_results =
                                    vec![TValue::Boolean(false), current_results[0].clone()];
                                // pcall 已捕获 error，后续 PcallProtection 处理成功返回值
                                is_error = false;
                            }
                            crate::state::PcallKind::Xpcall { handler } => {
                                // xpcall: 调用 handler(error_val)，返回 (false, handler_result)
                                state.truncate_live(protection.func_idx);
                                state.push_value(handler);
                                state.push_value(current_results[0].clone());
                                state.top = protection.func_idx + 2;
                                state.set_mret_end(state.top);
                                let handler_status = state.pcall(1, -1, 0);
                                let handler_nret = state.top.saturating_sub(protection.func_idx);
                                let handler_result: Vec<TValue> = if handler_status == 0 {
                                    // handler 成功: 返回 handler 的结果
                                    (0..handler_nret)
                                        .map(|i| state.stack[protection.func_idx + i].clone())
                                        .collect()
                                } else {
                                    // handler 失败: 返回 "error in error handling"
                                    vec![(state.intern_str("error in error handling"))]
                                };
                                // xpcall 返回 (false, handler_result...)
                                state.truncate_live(protection.func_idx);
                                state.push_value(TValue::Boolean(false));
                                for r in &handler_result {
                                    state.push_value(r.clone());
                                }
                                state.top = protection.func_idx + 1 + handler_result.len();
                                state.set_mret_end(state.top);
                                current_results = {
                                    let mut v = vec![TValue::Boolean(false)];
                                    v.extend(handler_result);
                                    v
                                };
                                is_error = false;
                            }
                        }
                    } else {
                        // 处理成功返回值：pcall/xpcall 返回 (true, results...)
                        // 先获取当前栈上的 current_results（在恢复 saved_* 状态后，
                        // current_results 可能已在栈上，但这里用 Vec 传递）
                        state.truncate_live(protection.func_idx);
                        state.push_value(TValue::Boolean(true));
                        for r in &current_results {
                            state.push_value(r.clone());
                        }
                        state.top = protection.func_idx + 1 + current_results.len();
                        state.set_mret_end(state.top);
                        // current_results 更新为 (true, results...)
                        current_results = {
                            let mut v = vec![TValue::Boolean(true)];
                            v.extend(current_results.iter().cloned());
                            v
                        };
                    }
                }
                // 所有 PcallProtection 处理完毕，按最外层 filled 保护的地板截断
                // call_stack（对应 C Lua 的 longjmp 跳过所有 CallInfo，回到 pcall
                // 调用前的状态）。pcall 处理路径只在协程场景下被触发
                // （PP1.saved_filled=true，即 yield 穿过 pcall），地板之上的帧是
                // 被中断的内层调用帧，pcall 捕获 error 后不再需要；地板之下的帧
                // （pcall 调用者的链）必须保留 —— 后续 op_return 还要正常弹出。
                //
                // 截断前物化错误快照：此刻 call_stack 仍完整，Lua 薄条目的 frame_idx
                // 尚可解析（截断之后物化会得到全空壳条目，stack overflow 的
                // traceback 因此全部退化为 "?: in function <?:0>"）。
                // pcall 错误路径（state.rs）优先复用该快照。
                let snap = state.materialize_call_info();
                state.last_error_call_info = Some(snap);
                if let Some(floor) = last_popped_cs_floor {
                    state.call_stack.truncate(floor);
                }
                break;
            }
            Self::build_traceback(state, &current_error);
            return Err(current_error);
        }
        // close continuation 已恢复上下文: 错误处理可能切换帧/改写
        // state.pc, caller 从 state.pc 重载寄存器 pc 后继续循环
        Ok(ErrOutcome::Continue)
    }

    /// 冷门 opcode 分发 — 从 execute_loop 主循环提取的 cold 路径。
    ///
    /// 包含所有低频 opcode (位运算/元方法/generic for/变参/错误处理/表构造等)。
    /// 标注 #[cold] + #[inline(never)] 让编译器将这些 opcode 的代码放到
    /// 代码段的冷区域, 避免污染主循环的 icache。
    ///
    /// perf 显示 execute_loop 主循环占 10.65%, 是 icache 敏感的热点。
    /// 提取冷门 opcode 后, 主循环代码体积减少约 40%, 改善分支预测器和
    /// icache 利用率。冷门 opcode 调用频率低, 额外的一次间接跳转开销可忽略。
    #[cold]
    #[inline(never)]
    fn dispatch_cold_opcodes<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        op: OpCode,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        match op {
            // === 冷门: 扩展常量加载 / 写 upvalue / 建表 / method 调用 ===
            OpCode::LOADKX => Self::op_loadkx(base, state, inst),
            // === SETUPVAL: 写 upvalue (deleted) ===
            OpCode::SETUPVAL => {
                Self::op_setupval(base, state, inst);
                state.pc += 1;
                Ok(())
            }
            // SETUPVAL 已移至主分发循环
            OpCode::NEWTABLE => Self::op_newtable(base, state, inst),
            OpCode::SELF => Self::op_self(base, state, inst),
            // === 冷门: 位运算 (常量版本) ===
            OpCode::BANDK => Self::op_bandk(base, state, inst),
            OpCode::BORK => Self::op_bork(base, state, inst),
            OpCode::BXORK => Self::op_bxork(base, state, inst),
            OpCode::SHLI => Self::op_shli(base, state, inst),
            OpCode::SHRI => Self::op_shri(base, state, inst),
            // === 冷门: 位运算 ===
            OpCode::BAND => Self::op_band(base, state, inst),
            OpCode::BOR => Self::op_bor(base, state, inst),
            OpCode::BXOR => Self::op_bxor(base, state, inst),
            OpCode::SHL => Self::op_shl(base, state, inst),
            OpCode::SHR => Self::op_shr(base, state, inst),
            // === 冷门: 元方法占位符 — MMBIN/MMBINI/MMBINK 已移入主分发 (浮点 bench
            // 中 MMBIN* 占 20 条指令中的 5 条, 冷 dispatch 二次 switch 开销可见) ===
            // === 冷门: 一元运算 ===
            OpCode::UNM => Self::op_unm(base, state, inst),
            OpCode::BNOT => Self::op_bnot(base, state, inst),
            // === 冷门: 长度 / 字符串拼接 ===
            OpCode::LEN => Self::op_len(base, state, inst),
            OpCode::CONCAT => Self::op_concat(base, state, inst),
            // === 冷门: 关闭 upvalue / 标记 to-be-closed ===
            OpCode::CLOSE => Self::op_close(base, state, inst),
            OpCode::TBC => Self::op_tbc(base, state, inst),
            // === 冷门: generic for 循环 ===
            OpCode::TFORPREP => Self::op_tforprep(base, state, inst),
            OpCode::TFORCALL => Self::op_tforcall(base, state, inst),
            OpCode::TFORLOOP => Self::op_tforloop(base, state, inst),
            // === 冷门: 批量设表 / 创建闭包 / 变参 ===
            OpCode::SETLIST => Self::op_setlist(base, state, inst),
            OpCode::CLOSURE => Self::op_closure(base, state, inst),
            // VARARG/VARARGPREP 已移入主分发热路径 (vararg 调用每次都执行)
            OpCode::GETVARG => Self::op_getvarg(base, state, inst),
            // === 冷门: 错误处理 / 函数入口初始化 / 扩展参数 ===
            OpCode::ERRNNIL => Self::op_errnnil(base, state, inst),
            OpCode::EXTRAARG => Err(VmError::IllegalOpcode(OpCode::EXTRAARG as u8)),
            // Unused* 填充变体 (85..=127) 与任何未来 opcode — 损坏字节码防御:
            // 对应 C get_opcode 无校验但 switch 编译为跳转表全值域, 非法 opcode
            // 落 default 臂。这里返回 IllegalOpcode 错误而非 panic。
            _ => {
                core::hint::cold_path();
                Err(VmError::IllegalOpcode(op as u8))
            }
        }
    }

    /// 构建堆栈回溯并存储到 state.last_traceback — 对应 C 的 luaL_traceback
    ///
    /// 在错误发生时调用，从当前状态和调用栈构建回溯信息。
    /// 遍历 call_info 中的所有调用帧，构建完整的堆栈回溯。
    /// 同时格式化错误消息（添加 source:line 前缀）并存储到 state.last_error_msg。
    fn build_traceback<'a>(state: &mut LuaState<'a>, error: &VmError<'a>) {
        // LEVELS1/LEVELS2: 对应 C 的 traceback 层数限制
        // 超过 LEVELS1+LEVELS2 帧时，只显示前 LEVELS1 帧和后 LEVELS2 帧，中间用 "..." 跳过
        const LEVELS1: usize = 10;
        const LEVELS2: usize = 11;

        // 内存错误：消息是预注册的固定文本（C 的 luaD_seterrorobj 对 LUA_ERRMEM
        // 直接复用 G(L)->memerrmsg，不加 source:line 前缀），且此处**不做任何分配** ——
        // 报内存错误时再分配就可能再次失败（traceback 也一并不构建）。
        if matches!(error, VmError::MemoryError) {
            state.last_error_is_memerr.set(true);
            state.set_memerrmsg_text();
            state.last_traceback.clear();
            return;
        }
        state.last_error_is_memerr.set(false);

        let mut trace = String::from("stack traceback:");

        // 获取当前帧的源、行号和闭包
        // has_no_debug_info: 对应 C 的 luaG_addinfo 中 src == NULL 的情况
        //   (string.dump(f, true) 去除调试信息后 source 为 None)
        let (cur_source, cur_line, cur_closure, has_no_debug_info) =
            if state.base > 0 && state.base <= state.top {
                if let TValue::LClosure(closure) = &state.stack[state.cur_func()].clone() {
                    let no_debug = closure.proto.source.is_none();
                    let src = closure
                        .proto
                        .source
                        .as_ref()
                        .map(|s| short_source(s))
                        .unwrap_or_else(|| "?".to_string());
                    let ln = get_proto_line(&closure.proto, state.pc);
                    (src, ln, Some(closure.clone()), no_debug)
                } else {
                    ("?".to_string(), -1, None, false)
                }
            } else {
                ("?".to_string(), -1, None, false)
            };

        let ci = &state.call_info;
        let ci_len = ci.len();
        // 跳过 call_info 末尾的 C 函数帧 — 它们由 last_c_function 或 CallInfoEntry.name 处理
        // （error 时 C 函数帧保留在 call_info 中，供 build_traceback_from_thread 使用）
        let c_chain_len = ci.iter().rev().take_while(|e| e.is_c()).count();
        let effective_ci_len = ci_len - c_chain_len;
        let has_lua_frame = cur_closure.is_some();

        // 如果错误由 C 函数引发，先添加 C 函数帧 — 对应 C 的 [C]: in global 'name'
        // base 库已迁移到 BuiltinFn：last_c_function 不再设置，
        // 改从 call_info 末尾的 C 帧读取 name（BuiltinFn 分支已设置）。
        if let Some(c_func_name) = &state.last_c_function {
            trace.push_str(&format!("\n\t[C]: in global '{}'", c_func_name));
        } else if c_chain_len > 0 {
            // BuiltinFn/LCFn/CClosure 分支：C 帧的 name 在 CallInfoEntry 中
            // 取最内层的 C 帧（call_info 末尾最后一个 C 帧）
            let c_frame = &ci[ci_len - 1];
            if let Some(c_name) = c_frame.name() {
                trace.push_str(&format!("\n\t[C]: in global '{}'", c_name));
            }
        }

        // 收集所有 Lua 帧信息 (source, line, name_str) — 从内到外
        // 帧 0: 当前函数; 帧 1..=effective_ci_len: 调用者
        // call_info[i] 存储: caller_proto/saved_pc = 调用者(外层)的信息, name/closure = 被调用者(内层)的信息
        // source/line/name/namewhat 延迟计算: 通过 compute_caller_info 从 caller_proto + saved_pc 实时获取
        let mut frames: Vec<(String, i32, String)> = Vec::new();

        // 帧 0: 当前函数
        if has_lua_frame {
            let name_str = if effective_ci_len > 0 {
                let last_idx = effective_ci_len - 1;
                let last = &ci[last_idx];
                let (_, _, name, namewhat) =
                    compute_caller_info(&state.stack, &state.call_stack, last);
                let closure_ref =
                    crate::state::get_closure_for_ci(state, last_idx).map(|rc| rc.as_ref());
                format_func_name(&namewhat, &name, false, closure_ref)
            } else {
                "main chunk".to_string()
            };
            frames.push((cur_source.clone(), cur_line, name_str));
        }

        // 帧 1..=effective_ci_len: 调用者帧
        for level in 1..=effective_ci_len {
            let entry = &ci[effective_ci_len - level];
            let (src_full, line, _, _) =
                compute_caller_info(&state.stack, &state.call_stack, entry);
            let src = short_source_bytes(src_full.as_bytes());
            let name_str = if level < effective_ci_len {
                // name/namewhat/closure 来自更外层的 call_info 条目
                let outer_idx = effective_ci_len - 1 - level;
                let outer = &ci[outer_idx];
                let (_, _, name, namewhat) =
                    compute_caller_info(&state.stack, &state.call_stack, outer);
                let closure_ref =
                    crate::state::get_closure_for_ci(state, outer_idx).map(|rc| rc.as_ref());
                format_func_name(&namewhat, &name, false, closure_ref)
            } else {
                // 最外层是 main chunk
                "main chunk".to_string()
            };
            frames.push((src, line, name_str));
        }

        // 应用 LEVELS1/LEVELS2 限制 — 对应 C 的 limit2show 逻辑
        let total = frames.len();
        let limit2show = if total > LEVELS1 + LEVELS2 {
            Some(LEVELS1)
        } else {
            None
        };

        let mut idx = 0;
        while idx < total {
            if let Some(limit) = limit2show {
                if idx == limit {
                    // 跳过中间层
                    let n = total - idx - LEVELS2;
                    trace.push_str(&format!("\n\t...\t(skipping {} levels)", n));
                    idx = total - LEVELS2;
                    continue;
                }
            }
            let (src, line, name) = &frames[idx];
            if *line > 0 {
                trace.push_str(&format!("\n\t{}:{}: in {}", src, line, name));
            } else {
                trace.push_str(&format!("\n\t{}: in {}", src, name));
            }
            idx += 1;
        }

        // 格式化错误消息（添加 source:line 前缀）— 对应 C 的 luaG_addinfo
        let error_msg = match error {
            VmError::RuntimeError(msg) => msg.clone(),
            VmError::RuntimeErrorValue(val) => format!("{}", val),
            other => format!("{}", other),
        };
        // 只在错误消息尚未包含 source:line 前缀时添加
        // (error()/assert() 等 C 函数已经通过 luaL_where 添加了前缀)
        // error_no_prefix: error() level=0 或非字符串错误值时，显式不加前缀
        // 对应 C 的 luaG_addinfo:
        //   - src == NULL (无调试信息): 添加 "?:?: " 前缀
        //   - src != NULL: 添加 "source:line: " 前缀 (line > 0 时)
        let prefix = if !state.error_no_prefix
            && !has_source_line_prefix(&error_msg)
            && (has_no_debug_info || cur_line > 0)
        {
            if has_no_debug_info {
                "?:?: ".to_string()
            } else {
                format!("{}:{}: ", cur_source, cur_line)
            }
        } else {
            String::new()
        };
        state.last_error_msg = format!("{}{}", prefix, error_msg);
        // 重置标志，避免影响后续错误
        state.error_no_prefix = false;
        // 末尾追加 C 层调用者帧 — 对应 C Lua 中调用主块的 C 函数
        // (如 pcall/docall)，该帧无名称，显示为 [C]: in ?
        trace.push_str("\n\t[C]: in ?");
        state.last_traceback = trace;
    }

    /// 执行 count hook 和 line hook — 从 execute_loop 主循环提取的 cold 路径。
    ///
    /// 调用前提: `state.hook_mask & (4 | 8) != 0` 且当前 op != VARARGPREP。
    /// 提取为独立 #[cold] 函数, 减少 execute_loop 主循环代码体积 (约 45 行 → 3 行),
    /// 改善 icache 密度。hook 未启用时此函数从不被调用。
    #[cold]
    #[inline(never)]
    fn traceexec_hooks<'a>(state: &mut LuaState<'a>) -> Result<(), VmError<'a>> {
        if state.hook_func.is_some() {
            // count hook — 对应 C: counthook = (mask & LUA_MASKCOUNT) && (--L->hookcount == 0)
            let mut counthook = false;
            if state.hook_mask & 8 != 0 {
                // LUA_MASKCOUNT
                state.current_hook_count -= 1;
                if state.current_hook_count == 0 {
                    counthook = true;
                    state.current_hook_count = state.hook_count; // resethookcount
                }
            }
            // count hook 先触发 — 对应 C: if (counthook) luaD_hook(L, LUA_HOOKCOUNT, -1, 0, 0)
            if counthook {
                Self::call_hook(state, "count", -1, None, 0, 0)?;
            }
            // line hook — 对应 C: if (mask & LUA_MASKLINE)
            if state.hook_mask & 4 != 0 {
                // LUA_MASKLINE = 4
                let new_pc = state.pc as i32;
                // 对应 C: int oldpc = (L->oldpc < p->sizecode) ? L->oldpc : 0;
                let code_len = state.cur_proto().code.len() as i32;
                let old_pc = if state.hook_old_pc < code_len {
                    state.hook_old_pc
                } else {
                    0
                };
                // 对应 C: if (npci <= oldpc || changedline(p, oldpc, npci))
                // 注意: 即使 current_line < 0 (stripped 代码), 也要调用 hook
                // C 实现中 luaG_getfuncline 返回 -1, luaD_hook 会被调用
                if new_pc <= old_pc || Self::changed_line(state, old_pc, new_pc) {
                    let current_line = Self::get_current_line(state);
                    // 注意: 不更新 call_info.last().saved_pc。
                    // Rust 版 call_info[i].saved_pc 存储的是调用者的 CALL 偏移（不是
                    // 当前函数的 pc），与 C 的 ci->u.l.savedpc 语义不同。
                    // call_hook 中已正确设置 hook entry 的 saved_pc = state.pc，
                    // debug.getinfo(2) 的行号从 hook entry 获取，无需额外更新。
                    Self::call_hook(state, "line", current_line, None, 0, 0)?;
                }
                // 对应 C: L->oldpc = npci;
                state.hook_old_pc = new_pc;
            }
        }
        Ok(())
    }

    /// 调试跟踪输出 — 标记为 cold 避免污染主循环的指令缓存 (icache)
    /// 对应原 execute_loop 中 trace_level >= 1 的内联逻辑
    #[cold]
    #[inline(never)]
    #[cfg(debug_assertions)]
    fn trace_exec<'a>(state: &LuaState, trace_level: u8) {
        let use_color = std::env::var("TERM")
            .ok()
            .map(|t| t != "dumb")
            .unwrap_or(false);
        eprint!("{}", Self::dump_code_with_pc(state, state.pc, use_color));
        if trace_level >= 2 {
            eprint!("{}", Self::dump_stack(state));
        }
    }

    /// 打印完整代码列表，标记当前执行的 PC
    /// 支持 ANSI 颜色高亮（终端）和 <- 标记
    pub fn dump_code_with_pc<'a>(state: &LuaState, current_pc: usize, use_color: bool) -> String {
        // 体积优先: 返回空字符串, 避免 format! 引入 fmt 代码
        #[cfg(size_optimized)]
        {
            let _ = (state, current_pc, use_color);
            return String::new();
        }
        #[cfg(not(size_optimized))]
        {
            let mut output = String::new();
            output.push_str(&format!(
                "\n=== code ({} instructions, pc={}) ===\n",
                state.cur_proto().code.len(),
                current_pc
            ));

            for (i, &inst) in state.cur_proto().code.iter().enumerate() {
                let inst_str = crate::compiler::bytecode_dump::format_instruction(inst);
                let is_current = i == current_pc;

                if is_current {
                    if use_color {
                        // ANSI 黄色高亮 + <- 标记
                        output.push_str(&format!(
                            "\x1b[33m{}\t[-]\t{}\t<-\x1b[0m\n",
                            i + 1,
                            inst_str
                        ));
                    } else {
                        // 纯文本 <- 标记
                        output.push_str(&format!("{}\t[-]\t{}\t<-\n", i + 1, inst_str));
                    }
                } else {
                    output.push_str(&format!("{}\t[-]\t{}\n", i + 1, inst_str));
                }
            }
            output.push_str("=== end code ===\n");
            output
        }
    }

    /// 打印完整栈内容（调试用）
    pub fn dump_stack<'a>(state: &LuaState) -> String {
        // 体积优先: 返回空字符串, 避免 format! 引入 fmt 代码
        #[cfg(size_optimized)]
        {
            let _ = state;
            return String::new();
        }
        #[cfg(not(size_optimized))]
        {
            let mut output = String::new();
            output.push_str(&format!(
                "\n=== stack (len={}, base={}, pc={}) ===\n",
                state.top, state.base, state.pc
            ));
            for (i, val) in state.stack[..state.top].iter().enumerate() {
                let mut markers = String::new();
                if i == state.base {
                    markers.push_str(" <-- base");
                }
                if i == state.base + state.num_params as usize {
                    markers.push_str(" <-- after params");
                }
                output.push_str(&format!(
                    "  [{:03}] {:<30}{}\n",
                    i,
                    format!("{}", val),
                    markers
                ));
            }
            output.push_str("=== end stack ===\n");
            output
        }
    }

    // ========================================================================
    // 辅助方法
    // ========================================================================

    // perf: base 寄存器化 — 与 code_ptr/constants_ptr 同一不变式: 帧内不变,
    // 帧切换点 (reload_istream) 刷新。handler 收到主循环栈局部 base, 替代
    // 原 ra/rb/rc 每次调用经 state 指针重载 state.base (中间隔着 write_stack
    // 等不透明调用时 LLVM 无法缓存)。
    // 安全性: 审计确认所有帧切换 handler (op_call_lclosure/op_call_generic/
    // op_return*_finish/op_tforcall) 在写 state.base 之后不再调用 ra/rb/rc
    // (后续索引均用换帧前已计算的局部 a/ra), 故全部调用点的语义 = 进入
    // handler 时的帧 base, 与主循环局部值一致。
    #[inline(always)]
    fn ra(base: usize, inst: Instruction) -> usize {
        base + opcodes::getarg_a(inst) as usize
    }
    #[inline(always)]
    fn rb(base: usize, inst: Instruction) -> usize {
        base + opcodes::getarg_b(inst) as usize
    }
    #[inline(always)]
    fn rc(base: usize, inst: Instruction) -> usize {
        base + opcodes::getarg_c(inst) as usize
    }

    /// 旧槽值是否持有引用计数 (持有则必须先释放再覆盖写)。
    ///
    /// 依赖 `objects::TValue` 的**变体顺序不变式**: 8 个持有引用的变体连续位于 tag
    /// 尾部 (ShortStr..=Thread)。落在连续 tag 区间上的 `matches!` 只发一条比较
    /// (`cmpb $7, (slot); jae`) —— 重排该 enum 的变体顺序会让 LLVM 退化为
    /// 「范围保护 `ja` + 位掩码 `bt`/`jae`」的两分支形式 (每个寄存器写多 ~4 uops)。
    /// 实测汇编见 execute.rs 的 write_stack 文档与 CLAUDE.md「TValue 变体顺序」。
    #[inline(always)]
    fn old_slot_holds_ref(old: &TValue<'_>) -> bool {
        matches!(
            old,
            TValue::ShortStr(_)
                | TValue::LongStr(_)
                | TValue::Table(_)
                | TValue::LClosure(_)
                | TValue::CClosure(_)
                | TValue::RustClosure(_)
                | TValue::UserData(_)
                | TValue::Thread(_)
        )
    }

    /// `probe_wstack` 探针: 写目标必须落在「已初始化」范围内
    /// (上界 = `max(len, top)`, 见 [`Self::write_stack`] 的不变量说明)。
    /// 越界写意味着某个补齐点漏了 —— release 下会静默踩未初始化内存, 故诊断构建必须拦下。
    #[cfg(feature = "probe_wstack")]
    fn probe_write_slot(limit: usize, idx: usize, len: usize, base: usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static OOB: AtomicUsize = AtomicUsize::new(0);
        if idx >= len {
            static OV: AtomicUsize = AtomicUsize::new(0);
            let n = OV.fetch_add(1, Ordering::Relaxed);
            if n < 10 {
                eprintln!("[WSCAP #{n}] idx={idx} 超出已初始化长度 len={len} base={base}");
            }
        }
        if idx >= limit {
            let n = OOB.fetch_add(1, Ordering::Relaxed);
            if n < 10 {
                eprintln!("[WSOOB #{n}] idx={idx} limit={limit} len={len} base={base}");
            }
        }
    }

    /// 写入栈槽 — VM 字节码路径专用
    ///
    /// **无边界判定、无按需增长**: 对应 C 的 `setobj2s(L, ra, v)` —— 直接写 `ci->top`
    /// 以内的槽位, 从不检查、从不扩容。不变量「当前帧寄存器区恒已初始化」由
    /// `LuaState::pad_frame_scratch` (帧入口) / `ensure_scratch_to` / `truncate_live`
    /// 共同维护 (见 state.rs「帧寄存器 scratch」小节), 因此这里既没有上界比较,
    /// 也不调用 `write_stack_grow`。
    ///
    /// 不变量校验 (零 release 成本): `probe_wstack` 构建统计越界写 (WSOOB/WSCAP);
    /// `debug_assert` 在 debug 构建下直接暴露破例点。
    ///
    /// perf (旧值释放): `*ptr = val` 会为旧值生成 drop_glue (match 判别式 → 对 Rc 变体
    /// decq 引用计数); 即使旧值是 number 也要白跑一遍 match。这里改成「单条比较判定 +
    /// 冷路径出线」(实测汇编):
    /// ```text
    /// cmpb  $0x7, (%rax,%rcx)   ; 变体顺序不变式 → 持有引用的 8 个变体 tag 连续 (7..=14)
    /// jae   release_old_slot    ; 算术循环里旧值恒为 number (tag 3/4) → 恒不跳
    /// movups (%r8), %xmm0       ; 16B 覆盖写
    /// movups %xmm0, (%r14)
    /// cmpq/cmovaq/cmovbeq       ; len 与 top 用 max 更新 (无分支)
    /// ```
    /// 对比 C: `setobj2s` 连这一次比较都没有 (C 的 TValue 不持有所有权, 覆盖写无需释放);
    /// Rust 侧引用计数必须释放, 跳过即泄漏 (回归: tests_lua/rc_release_test.lua)。
    /// 因此本函数的分支预算已经到底: 一次恒不命中的条件跳转。
    #[inline(always)]
    pub(crate) fn write_stack<'a>(
        #[cfg_attr(not(feature = "fast_unsafe"), allow(unused_variables))] drop_queue: &mut Vec<
            TValue<'a>,
        >,
        stack: &mut [TValue<'a>],
        idx: usize,
        val: TValue<'a>,
    ) {
        // 无分支写: 不变量保证 idx < max(len, scratch_end), 槽位已初始化。
        // len 与 top 一律用 max 更新 (编译为 cmov, 无分支); 唯一分支是「旧值是否
        // 持有引用计数」(跳过着会泄漏, 必须释放) —— 见 `old_slot_holds_ref`:
        // 单条 `cmpb $7, (slot); jae`, 算术循环里旧值恒为 number, 命中率 100%。
        #[cfg(feature = "fast_unsafe")]
        unsafe {
            #[cfg(feature = "probe_wstack")]
            Self::probe_write_slot(stack.len(), idx, stack.len(), 0);
            let slot: *mut TValue<'a> = stack.as_mut_ptr().add(idx);
            debug_assert!(
                idx < stack.len(),
                "write_stack 越界: idx={} len={}",
                idx,
                stack.len()
            );
            if Self::old_slot_holds_ref(&*slot) {
                let old = std::ptr::read(slot);
                std::ptr::write(slot, val);
                Self::push_drop(drop_queue, old);
            } else {
                std::ptr::write(slot, val);
            }
        }
        #[cfg(not(feature = "fast_unsafe"))]
        {
            // 安全等价实现: 不变量破例时按需补齐后写 (无性能要求)。
            stack[idx] = val;
        }
    }

    /// 寄存器写 —— **不维护 live top** (对齐 C: `s2v(ra) = ...` 只管写槽位)。
    ///
    /// 寄存器写在 `[base, ci->top)` 之内, 而所有会压 scratch / 可能回收 / 可能重入的
    /// 入口都先经 [`LuaState::savestate`] 把 live top 抬到 `ci->top` (对应 C 的
    /// `Protect`) —— 故写路径不需要任何 top 修正。
    #[inline(always)]
    pub(crate) fn write_stack_state<'a>(state: &mut LuaState<'a>, idx: usize, val: TValue<'a>) {
        debug_assert!(state.stack.len() <= state.stack.capacity());
        debug_assert!(idx < state.stack.len());
        // 写边界 = live top: 寄存器写必须落在 live top 之内 (与字节码侧
        // stack_slice! 的长度语义一致)。想在 live top 之上写帧内寄存器
        // (如 CALL 补缺失定参、VARARGPREP 写变参表槽) 的调用点, 必须先抬
        // live top —— 而不是让本函数把边界放宽到整个栈。
        debug_assert!(
            idx < state.top,
            "write_stack_state 越过 live top: idx={} top={}",
            idx,
            state.top
        );
        Self::write_stack(
            &mut state.drop_queue,
            &mut state.stack[..state.top],
            idx,
            val,
        );
        debug_assert!(state.top <= state.stack.capacity());
    }

    /// 延迟释放: 把旧槽值挂到 `drop_queue`, 真正的 `Rc::drop` 推迟到队列排空时。
    ///
    /// 为什么延迟: `write_stack` 是每指令路径, `TValue::drop` 的 drop glue (判别式分支 +
    /// 可能的 `Rc` 释放/析构) 内联进去会把热循环撑大; 出线成冷调用后热路径只剩
    /// `cmpb`+前向跳转+16B 覆盖写。批量释放还有局部性收益 (连续 dealloc 同一批小对象)。
    ///
    /// 本函数是 **push-only** —— 写路径不带任何长度判定, 这正是性能形状的来源。队列的
    /// 上界因此由调用点守: 帧边界 (`CALL` / `TAILCALL` / `RETURN` / `RETURN0` / `RETURN1`)
    /// 各调一次 `LuaState::drain_drop_queue_if_full`, `backedge_tick` 的 64 次回边分支再兜
    /// 一次峰值 (无调用循环里帧边界排空不生效, 见该处注释)。`Vec` 容量一次性预留且
    /// `drain(..)` 保留容量, 故正常路径入队永不触发 `Vec` 增长 —— 保持 `write_stack` 原有的
    /// 「分配失败漏斗之外」属性 (真 OOM 下这里不会 abort)。
    ///
    /// 语义: 队列持有的是已被覆盖的**死值**, 仅是引用计数延迟递减 —— 对象的可达性
    /// 判定不受影响。`collect_gc` 入口会无条件排空, 保证 GC 标记阶段之前死对象已
    /// 归还 (`lua_gc` 后外部字符串缓冲区的 `falloc` 必须已恰好调用一次)。
    ///
    /// 仅 `fast_unsafe` 构建调用 (安全构建走 `state.stack[idx] = val`, 就地释放)。
    #[cfg(feature = "fast_unsafe")]
    #[cold]
    #[inline(never)]
    fn push_drop<'a>(drop_queue: &mut Vec<TValue<'a>>, old: TValue<'a>) {
        drop_queue.push(old);
    }

    /// 槽间拷贝 (MOVE) — 对应 C 的 `setobjs2s(L, ra, RB(i))`, 热路径无分支。
    ///
    /// C 的 `TValue` 不持有所有权, 覆盖写天然没有引用计数操作, 故 `OP_MOVE` 在 C 侧就是
    /// 一次 16B 结构体赋值、零分支。Rust 侧必须补两件事 —— 新值 inc、旧槽 release ——
    /// 这里把两个判定都化为**单条 tag 比较**并整段出线到冷路径, 使热路径与 C 同形
    /// (零 call、零 taken branch)。`cargo rustc --profile perf` 实测 `execute_loop` 内联处:
    /// ```text
    /// movzbl (src),%eax; cmpl $6,%eax; ja cold   ; 源持有引用? (tag > 6)
    /// cmpb  $6,(dst);    ja cold                 ; 旧槽持有引用?
    /// movupd (src),%xmm0; movupd %xmm0,(dst)     ; 16B 覆盖写 = C 的 setobjs2s
    /// cmpq/cmovaq ...                            ; len/top = max(len, idx+1) (无分支)
    /// ```
    /// 判定依据 = `objects::TValue` 的变体顺序不变式: 「持有引用」恰是 tag >= 7 的连续尾段,
    /// 于是单个 `tag <= 6` 比较就覆盖**全部 7 个不持引用的变体** (Nil/Boolean/LightUserData/
    /// Integer/Float/LCFn/BuiltinFn), 见 [`Self::old_slot_holds_ref`] 的反面。旧实现逐值
    /// `match src` 只列了 Nil|Boolean|Integer|Float —— 「不持引用」集合在该处非连续, 实测编译成
    /// `cmpl $4; ja cold` + `cmpl $2; je cold` 两条比较, 且 LightUserData/LCFn/BuiltinFn 会落到
    /// `else` 走 `TValue::clone` 调用; 再加上 `write_stack` 里的旧值判定, 热路径共 3 条比较,
    /// 16B 值还经一次栈临时 (movaps 溢出 + 重载)。现在两次比较都是「不命中即落空」的
    /// 前向跳转, 直接 movupd 存取。
    ///
    /// 合并两个槽的判定是安全的: 快路径要求**源与旧槽都不持引用** (任一持引用 → 冷路径),
    /// 因此既不需要 inc 新值, 也没有旧值可 release。
    ///
    /// 冷路径 (源或旧槽持有引用): `clone` (正确的 inc) + `write_stack` (旧值释放的单次比较
    /// 在彼处完成)。安全构建 (`--no-default-features`) 直接走该路径, 语义逐位一致。
    #[inline(always)]
    pub(crate) fn copy_stack_slot<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        dst_idx: usize,
        src_idx: usize,
    ) {
        #[cfg(feature = "fast_unsafe")]
        unsafe {
            // 只从一次 `as_mut_ptr` 派生两个指针: 分别用 as_ptr + as_mut_ptr 时, 后创建的
            // `&mut` 会让先创建的只读裸指针失效 (Stacked/Tree Borrows)。写入在 set_len 之前,
            // 之后两指针均不再使用。
            let stack_ptr: *mut TValue<'a> = stack.as_mut_ptr();
            let src: *const TValue<'a> = stack_ptr.add(src_idx);
            let dst: *mut TValue<'a> = stack_ptr.add(dst_idx);
            if !(Self::old_slot_holds_ref(&*src) | Self::old_slot_holds_ref(&*dst)) {
                #[cfg(feature = "probe_wstack")]
                Self::probe_write_slot(stack.len(), dst_idx, stack.len(), 0);
                debug_assert!(
                    dst_idx < stack.len(),
                    "copy_stack_slot 越界: dst={} len={}",
                    dst_idx,
                    stack.len(),
                );
                std::ptr::write(dst, std::ptr::read(src));
                return;
            }
        }
        // 冷路径 / 安全等价实现: 源持有引用 (或旧槽持有引用) → 常规 clone + write_stack。
        let val = Self::read_stack(stack, src_idx).clone();
        Self::write_stack(drop_queue, stack, dst_idx, val);
    }

    /// 读取栈槽 — VM 字节码路径专用 (idx 保证在范围内)
    /// perf: unsafe get_unchecked 跳过边界检查
    #[inline(always)]
    fn read_stack<'a, 'b>(stack: &'b [TValue<'a>], idx: usize) -> &'b TValue<'a> {
        #[cfg(feature = "fast_unsafe")]
        {
            unsafe { stack.get_unchecked(idx) }
        }
        #[cfg(not(feature = "fast_unsafe"))]
        {
            // 不变量: 任何被读取的寄存器都小于 live top —— 帧入口把 top 置为 `ci->top`,
            // 之后只有「调用完成」把 top 收到返回值末尾 (此时后面的寄存器尚未被定义),
            // 而定义新寄存器的指令又都在自己的 handler 里把 top 推到该寄存器之后。
            // 破坏这条不变量就是模型错误, 所以这里用切片长度 (帧切片 = live top) 做边界。
            if idx < stack.len() {
                &stack[idx]
            } else {
                let ctx = DISPATCH_CTX.with(|c| c.get());
                unreachable!(
                    "read_stack 越界: idx={} len={} ctx=(top,base,pc,op,fsize)=({},{},{},{:?},{})",
                    idx,
                    stack.len(),
                    ctx.0,
                    ctx.1,
                    ctx.2,
                    ctx.3,
                    ctx.4
                )
            }
        }
    }

    #[inline(always)]
    fn read_stack_state<'a, 'b>(state: &'b LuaState<'a>, idx: usize) -> &'b TValue<'a> {
        // 与 write_stack 共用同一不变量: 当前帧寄存器区恒已初始化 —— [0, len) 由 Vec 管理,
        // [len, scratch_end) 由 pad_frame_scratch 填 Nil。因此读也无边界判定, 对应 C 的
        // `s2v(ra)` 直接取 ci->top 以内的槽位 (帧内未赋值的寄存器本就读作 nil)。
        // 不变量校验: probe_wstack 构建下越界读立即带现场暴露; debug_assert 见 write_stack。
        #[cfg(feature = "probe_wstack")]
        {
            let limit = if state.stack.len() > state.top {
                state.stack.len()
            } else {
                state.top
            };
            if idx >= limit {
                Self::read_stack_panic(state, idx);
            }
        }
        #[cfg(not(feature = "fast_unsafe"))]
        {
            if idx >= state.top {
                let ftsize = match state.stack.get(state.base.saturating_sub(1)) {
                    Some(TValue::LClosure(c)) => c.proto.max_stack_size as usize,
                    _ => usize::MAX,
                };
                eprintln!(
                    "OOBREAD idx={} top={} base={} frame_top={} ceiling={} mret={} fsize={} cistack={:?} ci_info={:?} pc={}",
                    idx,
                    state.top,
                    state.base,
                    state.frame_top(),
                    state.lua_frame_ceiling,
                    state.mret_end,
                    ftsize,
                    state.call_stack.last().map(|c| (c.func, c.top)),
                    state.call_info.last().map(|c| {
                        (c.base(&state.call_stack), c.is_c(), c.saved_pc(&state.call_stack))
                    }),
                    state.pc
                );
            }
        }
        // 与 write_stack_state 同一模型: 指令边界处 live top 恒 >= 帧上界,
        // 帧内寄存器读都在 live top 之内。
        Self::read_stack(&state.stack[..state.top], idx)
    }

    /// 智能栈清除 — 不截断 Vec, 仅设置 state.top, 避免 write_stack_grow 开销。
    ///
    /// perf: op_return 截断 Vec 后, 调用者执行时 write_stack
    /// 需要重新扩展 Vec (write_stack_grow 占函数调用基准 4.67%)。此函数在值全为
    /// trivially-droppable 时不截断 Vec, 仅设置 state.top:
    /// - GC 不扫描 beyond state.top, 不会发现 stale 值
    /// - stale 值是 trivially-droppable, 不持有 Rc 引用, 无泄漏风险
    /// - 调用者 write_stack 直接写入已有槽位 (idx < stack.len()), 跳过 write_stack_grow
    /// 若有非 trivial 值 (Rc/Table 等), 仍需截断以 drop 它们 (避免 Rc 泄漏)。
    #[cfg_attr(not(size_optimized), inline(always))]
    fn smart_clear_stack<'a>(state: &mut LuaState, keep_len: usize) {
        let stack_len = state.top;
        if keep_len >= stack_len {
            state.top = keep_len;
            return;
        }
        // 不收缩 len: 保留帧寄存器 scratch 供 write_stack 无分支写复用 (见
        // state.rs「帧寄存器 scratch」小节)。被移出者中的非 trivial 值就地释放,
        // scratch 区按不变量恒为 trivial, 无需处理。
        // fast_unsafe 关闭: 一律 truncate 到 keep_len (语义等价, 少一项性能收益)。
        #[cfg(not(feature = "fast_unsafe"))]
        {
            state.truncate_live(keep_len);
        }
        #[cfg(feature = "fast_unsafe")]
        if !state.range_all_trivial(keep_len, stack_len) {
            // 有非 trivial 值: 就地释放 (避免 Rc 泄漏)
            state.clear_nontrivial_range(keep_len, stack_len);
        }
        // keep_len = 结果末尾 (C 的 `L->top = res + nres`): 记入多返回值交接字段,
        // 随后把 live top 复位到当前 (返回后即调用者) 帧的寄存器上界。
        state.set_mret_end(keep_len);
        state.top = state.frame_top();
    }

    /// 元方法直调帧返回时的栈清算 —— 语义等价 `smart_clear_stack(state, func)`,
    /// 但 slot `func` 恒为本帧被调闭包 (LClosure, 非 trivial), 故省掉
    /// `range_all_trivial` 预扫描 (元方法热路径每次返回都要跑一次)。
    ///
    /// 清算上界必须覆盖 `call_meta_push` 压入的三个槽 `[func, func+3)` (f/p1/p2),
    /// 而不是只到被调帧的 `state.top`: 元方法闭包的 `max_stack_size` 可能小于 3
    /// (如 `__add = function() return 1 end` 只有 0 参 + 常量返回), 此时 `p2` 槽
    /// 位于被调帧顶之上, 只按 top 清算会残留其 Rc 引用 (下一帧的 scratch 裸写
    /// 依赖这里把它清成 trivially-droppable)。
    #[inline]
    fn clear_meta_frame<'a>(state: &mut LuaState<'a>, func: usize, return_base: usize) {
        let hi = if state.top > func + 3 {
            state.top
        } else {
            func + 3
        };
        #[cfg(feature = "fast_unsafe")]
        state.clear_meta_slots(func, hi);
        #[cfg(not(feature = "fast_unsafe"))]
        {
            let _ = hi;
            state.truncate_live(func);
        }
        // 结果末尾 = return_base + 1 (元方法恒 1 个结果, 对应 C 的 L->top)
        state.set_mret_end(return_base + 1);
        state.top = state.frame_top();
    }

    /// 快速栈扩展 — 用 Nil 填充新槽位, 替代 Vec::resize。
    ///
    /// perf: Vec::resize 在函数调用路径中占 10.52%, 主要开销来自:
    /// 1. 创建 Repeat<TValue> 迭代器 (含 TValue clone)
    /// 2. SpecExtend 的 capacity 检查 + ptr::write 循环
    /// 3. 非内联的泛型代码 (LTO 未能完全内联 Vec::resize)
    /// 此函数用 ptr::write 直接写入 Nil(Strict), 不调用旧值的 drop (旧值可能已被
    /// fast_truncate_stack 的 set_len 跳过 drop, 或被 Vec::truncate 已 drop).
    #[cfg_attr(not(size_optimized), inline(always))]
    pub(crate) fn fast_resize_stack_nil<'a>(state: &mut LuaState, new_len: usize) {
        debug_assert!(state.stack.len() <= state.stack.capacity());
        // fast_unsafe 关闭: 直接 Vec::resize (语义等价, 慢在泛型 iter + clone)
        #[cfg(not(feature = "fast_unsafe"))]
        {
            if new_len > state.stack.len() {
                state.stack.resize(new_len, TValue::Nil(NilKind::Strict));
            }
        }
        #[cfg(feature = "fast_unsafe")]
        {
            let old_len = state.stack.len();
            if new_len <= old_len {
                return;
            }
            // 栈扩容经漏斗: 失败 → 紧急全量 GC → 重试 → 内存错误 (对应 C 的
            // luaD_growstack → luaM_reallocvector → luaM_error)。本函数无错误通道,
            // 故用 raise_memory_error (panic / longjmp) 把错误交给最近保护点。
            if state.stack.capacity() < new_len {
                state.grow_stack_or_throw(new_len - old_len);
            }
            let stack = &mut state.stack;
            // SAFETY: capacity >= new_len, old_len..new_len 范围内的内存已分配。
            // 用 ptr::write 而非 slice::fill: slice::fill 的 clone_from 会 drop 旧值,
            // 但此处的旧值可能已被 fast_truncate_stack 跳过 drop (set_len),
            // 或被 Vec::truncate 已 drop (double-drop = UB).
            // ptr::write 不读旧值, 直接覆盖, 安全用于未初始化或已 drop 的内存。
            unsafe {
                let ptr = stack.as_mut_ptr().add(old_len);
                let nil_val = TValue::Nil(NilKind::Strict);
                // 只填到 new_len —— 顶到 capacity 会让下一次 reserve 必翻倍 (见
                // MemState::prepare_slots)。
                let count = new_len - old_len;
                for i in 0..count {
                    std::ptr::write(ptr.add(i), nil_val.clone());
                }
                stack.set_len(new_len);
            }
        }
    }

    /// scratch 槽覆盖写 —— 旧内容为 trivially-droppable (Nil/Boolean/Integer/Float)
    /// 时直接 `ptr::write` 跳过 drop_glue 分派; 否则按赋值语义先 drop 旧引用再写入。
    /// 语义与 `*slot = val` 完全一致, 只去掉常见情形的一次 drop 分派。
    #[inline(always)]
    unsafe fn write_scratch_slot<'a>(slot: *mut TValue<'a>, val: TValue<'a>) {
        if matches!(
            &*slot,
            TValue::Nil(_) | TValue::Boolean(_) | TValue::Integer(_) | TValue::Float(_)
        ) {
            slot.write(val);
        } else {
            std::ptr::drop_in_place(slot);
            slot.write(val);
        }
    }

    /// 仅诊断构建（`probe_wstack`）与安全构建（`not(fast_unsafe)`）可达 —— 默认构建下
    /// `read_stack` 直接 `get_unchecked`，此处用 cfg 收口避免 dead_code 警告。
    #[cfg(feature = "probe_wstack")]
    #[cold]
    #[inline(never)]
    fn read_stack_panic<'a>(state: &LuaState, idx: usize) -> ! {
        // 体积优先: 直接 abort, 避免 eprintln!/format! 引入 fmt 代码 (~3KB)
        #[cfg(not(size_optimized))]
        {
            eprintln!("\n=== STACK UNDERFLOW PANIC ===");
            eprintln!("尝试访问栈索引: {}, 栈大小: {}", idx, state.top);
            eprintln!("当前 PC: {}, Base: {}", state.pc, state.base);

            let use_color = std::env::var("TERM")
                .ok()
                .map(|t| t != "dumb")
                .unwrap_or(false);
            eprint!("{}", Self::dump_code_with_pc(state, state.pc, use_color));
            eprint!("{}", Self::dump_stack(state));

            eprintln!("\n--- 栈帧信息 ---");
            eprintln!("  Base 寄存器起始: {}", state.base);
            eprintln!("  参数数量: {}", state.num_params);
            eprintln!("  是否可变参数: {}", state.is_vararg);
            eprintln!("  代码长度: {} 条指令", state.cur_proto().code.len());

            if !state.closure_upvals().borrow().is_empty() {
                eprintln!(
                    "\n--- Upval 信息 (共 {} 个) ---",
                    state.closure_upvals().borrow().len()
                );
                for (i, upval) in state.closure_upvals().borrow().iter().enumerate() {
                    let uv_ref = upval.borrow();
                    match &*uv_ref {
                        UpVal::Closed { value } => {
                            eprintln!("  upval[{}] = Closed({})", i, value);
                        }
                        UpVal::Open { stack_index, .. } => {
                            let val = if (*stack_index as usize) < state.top {
                                format!("{}", state.stack[*stack_index as usize])
                            } else {
                                "<invalid>".to_string()
                            };
                            eprintln!(
                                "  upval[{}] = Open(stack_index={}, value={})",
                                i, stack_index, val
                            );
                        }
                    }
                }
            }

            panic!(
                "stack underflow: idx={}, stack.len={}, pc={}, base={}",
                idx,
                state.stack.len(),
                state.pc,
                state.base
            );
        }
        #[cfg(size_optimized)]
        {
            let _ = (state, idx);
            std::process::abort()
        }
    }

    #[allow(dead_code)]
    fn push_stack<'a>(state: &mut LuaState<'a>, val: TValue<'a>) -> usize {
        let idx = state.top;
        state.push_value(val);
        idx
    }

    #[inline(always)]
    fn do_conditional_jump<'a>(
        code: &[Instruction],
        inst: Instruction,
        cond: bool,
        cur: usize,
    ) -> usize {
        // 对应 C 的 docondjump: 纯计算下一 pc, 不写 state.pc。
        // 热路径调用方把结果写入寄存器 pc; finishOp (yield 恢复) 写回 state.pc。
        let expected = opcodes::testarg_k(inst);
        if cond == expected {
            // Take the jump (对应 C 的 donextjump: ni = *pc; pc += GETARG_sJ(ni) + 1)
            // cur 是当前比较指令位置，JMP 在 cur + 1
            let jmp_pc = cur + 1;
            if jmp_pc >= code.len() {
                return jmp_pc; // 越界: 调用方写入后由循环头 handle_pc_overflow 弹帧
            }
            let jmp_inst = code[jmp_pc];
            let sj = opcodes::getarg_sj(jmp_inst);
            let target = ((jmp_pc as i32) + sj + 1) as usize;
            target
        } else {
            cur + 2 // Skip the jump (对应 C 的 pc++): 跳过 TEST 和 JMP
        }
    }

    #[inline(always)]
    fn do_conditional_jump_state<'a>(
        state: &mut LuaState<'a>,
        inst: Instruction,
        cond: bool,
        cur: usize,
    ) -> usize {
        // 对应 C 的 docondjump: 纯计算下一 pc, 不写 state.pc。
        // 热路径调用方把结果写入寄存器 pc; finishOp (yield 恢复) 写回 state.pc。
        let expected = opcodes::testarg_k(inst);
        if cond == expected {
            // Take the jump (对应 C 的 donextjump: ni = *pc; pc += GETARG_sJ(ni) + 1)
            // cur 是当前比较指令位置，JMP 在 cur + 1
            let jmp_pc = cur + 1;
            if jmp_pc >= state.cur_proto().code.len() {
                return jmp_pc; // 越界: 调用方写入后由循环头 handle_pc_overflow 弹帧
            }
            let jmp_inst = state.cur_proto().code[jmp_pc];
            let sj = opcodes::getarg_sj(jmp_inst);
            let target = ((jmp_pc as i32) + sj + 1) as usize;
            target
        } else {
            cur + 2 // Skip the jump (对应 C 的 pc++): 跳过 TEST 和 JMP
        }
    }

    /// 回边中断观测 — 跳转目标向后 (回跳) 时调用。tick 是 state 上的 Cell,
    /// 增量在调用点内联 (inc [rsi+off] 单指令), 64 边界才原子读 INTERRUPTED。
    /// 中断错误行号 = cur (回跳指令自身, 对应循环头旧方案的 state.pc = pc)。
    ///
    /// 同一个 64 边界也用来兜住延迟释放队列的**峰值** (见 `push_drop`): 队列只在帧边界
    /// (CALL/TAILCALL/RETURN/RETURN0/RETURN1) 与 GC 入口排空, 所以一段不调用任何东西的循环
    /// 会让死值随迭代线性累积 (`for i = 1, 100000 do x = a end` 实测队列容量从预留的 256
    /// 涨到 131072, 每项 16 B + 一个未减的 `Rc`)。在这里判一次把峰值压到「上界 + 单次迭代
    /// 写入数」, 代价落在**已经存在**的 64 边界分支内 (热路径每 64 次回边多一条 ld+cmp,
    /// `write_stack` 完全无感知 —— 性能形状不被破坏)。回边之外没有别的无界累积途径:
    /// 调用/递归走帧边界排空, 单次直线段受函数代码长度限制。
    #[inline]
    fn backedge_tick<'a>(state: &mut LuaState<'a>, cur: usize) -> Result<(), VmError<'a>> {
        let t = state.tick.get().wrapping_add(1);
        state.tick.set(t);
        if t & 63 == 0 {
            state.drain_drop_queue_if_full_cold();
            if INTERRUPTED.load(Ordering::Relaxed) {
                INTERRUPTED.store(false, Ordering::Release);
                state.pc = cur; // savepc: 中断错误行号
                return Err(VmError::RuntimeError("interrupted!".to_string()));
            }
        }
        Ok(())
    }

    /// 直线段兜底中断检查 (pc 越界路径) — 与 backedge_tick 同摊销计数器。
    #[inline]
    fn tick_check_interrupted<'a>(state: &mut LuaState<'a>, pc: usize) -> Result<(), VmError<'a>> {
        let t = state.tick.get().wrapping_add(1);
        state.tick.set(t);
        if t & 63 == 0 && INTERRUPTED.load(Ordering::Relaxed) {
            INTERRUPTED.store(false, Ordering::Release);
            state.pc = pc;
            return Err(VmError::RuntimeError("interrupted!".to_string()));
        }
        Ok(())
    }
    /// 元方法 continuation — 对应 C Lua 的 luaV_finishOp
    ///
    /// yield 穿过元方法后，resume 时元方法返回，由此函数完成被中断的指令
    /// （如 OP_LE 的 do_conditional_jump，OP_MMBIN 的结果放置）。
    ///
    /// 返回:
    /// - Ok(true): 已处理元方法 continuation，调用者应返回 Ok(None) 继续循环
    /// - Ok(false): 非元方法返回，调用者应按正常协程底部返回处理
    /// - Err(e): close 失败等错误
    /// 检查当前返回是否为 yield 穿过的元方法 continuation。
    /// 返回 true 时调用者应调用 `finish_metamethod` 完成 continuation。
    /// 拆分两步避免借用冲突: 检查只读 state, 处理需要 &mut state + result 引用。
    /// (perf: 主路径 is_mm=false, 完全避免 clone TValue)
    /// perf: 保护栈顶是否**可能**对本帧返回生效 —— 三种 continuation
    /// (metamethod / close / pcall) 都要求被保护函数的帧正是当前返回帧
    /// (`t.func_idx + 1 == state.base`); C 函数 `__close` 的 resume 形态要求
    /// `t.saved_base == state.base`。二者都不满足时可安全走返回快路径
    /// (对应 C 只在被保护 ci 上置 `CIST_YPCALL` 的判定)。
    ///
    /// 典型收益: 整段 bench 被外层 `pcall` 包住时, 栈非空但被保护帧在更外层,
    /// 每次返回都能省掉 3 次 continuation 检查 (~55 条指令)。
    #[inline(always)]
    fn protection_adjacent(state: &LuaState) -> bool {
        match state.pcall_protection_stack.last() {
            Some(t) => {
                t.func_idx + 1 == state.base
                    || (t.is_close_continuation && t.saved_base == state.base)
            }
            None => false,
        }
    }

    fn is_metamethod_return<'a>(state: &LuaState) -> bool {
        state.pcall_protection_stack.last().map_or(false, |t| {
            t.is_metamethod && t.saved_filled && t.func_idx + 1 == state.base
        })
    }

    fn try_finish_metamethod<'a>(
        state: &mut LuaState<'a>,
        result: Option<TValue<'a>>,
    ) -> Result<bool, VmError<'a>> {
        if !Self::is_metamethod_return(state) {
            return Ok(false);
        }

        let protection = state.pcall_protection_stack.pop().unwrap();

        // 关闭元方法栈帧的 TBC 变量和开 upvalue
        // (必须在恢复调用者状态之前，因为 close 使用 state.base)
        crate::func::close(state, state.base, 0, 1)?;

        // 提取返回值 — 仅在确认为元方法 continuation 时才 clone
        // (perf: op_return 主路径不再无条件 clone TValue, 节省 ~15% 热点)
        let result_val = result.unwrap_or(TValue::Nil(NilKind::Strict));

        // 恢复调用者的执行上下文 (对应 C 的 L->ci = ci->previous)
        state.base = protection.saved_base;
        state.recompute_lua_frame_ceiling();
        state.pc = protection.saved_pc; // 指向被中断的指令
        state.num_params = protection.saved_num_params;
        state.is_vararg = protection.saved_is_vararg;
        state.proto_flag = protection.saved_proto_flag;
        state.nextraargs = protection.saved_nextraargs;
        state.closure = protection.saved_closure;
        state.tbc_list = protection.saved_tbc_list;
        // open_upval is now global, not saved/restored per-function

        // 截断栈，移除元方法的帧
        state.truncate_live(protection.func_idx);

        // 读取被中断的指令 (对应 C 的 luaV_finishOp)
        let inst_opt = if state.pc < state.cur_proto().code.len() {
            Some(state.cur_proto().code[state.pc])
        } else {
            None
        };
        let op_opt = inst_opt.map(|i| opcodes::get_opcode(i));

        // 对于 __newindex (SETTABLE/SETI/SETFIELD/SETTABUP)，没有返回值，
        // 不需要写入结果到 metamethod_res 位置
        let skip_write_res = matches!(
            op_opt,
            Some(OpCode::SETTABLE)
                | Some(OpCode::SETI)
                | Some(OpCode::SETFIELD)
                | Some(OpCode::SETTABUP)
        );

        if !skip_write_res {
            // 将结果放入 res 槽位 (对应 C 的 setobjs2s(L, res, --L->top))
            let res = protection.metamethod_res;
            while state.top <= res {
                state.push_nil();
            }
            state.stack[res] = result_val.clone();
        }

        // 完成 continuation
        if let Some(inst) = inst_opt {
            let op = op_opt.unwrap();
            match op {
                OpCode::LE | OpCode::LT | OpCode::LEI | OpCode::LTI | OpCode::GTI | OpCode::GEI => {
                    let cond = !result_val.is_false();
                    state.pc = Self::do_conditional_jump_state(state, inst, cond, state.pc);
                }
                OpCode::MMBIN | OpCode::MMBINI | OpCode::MMBINK => {
                    // 结果已在目标寄存器 (metamethod_res = RA(pi))
                    // 跳过 MMBIN 指令 (对应 C 的 ci->u.l.savedpc++)
                    state.pc += 1;
                }
                OpCode::GETTABLE
                | OpCode::GETI
                | OpCode::GETFIELD
                | OpCode::SELF
                | OpCode::GETTABUP => {
                    // __index 元方法 continuation (对应 C 的 luaV_finishOp):
                    //   setobjs2s(L, base + GETARG_A(inst), --L->top.p);
                    // 即将栈顶结果 (临时位置) 移到 RA 位置
                    let ra = state.base + opcodes::getarg_a(inst) as usize;
                    // 结果在栈顶 (metamethod_res 位置)
                    let result = state.pop_slot().unwrap_or(TValue::Nil(NilKind::Strict));
                    while state.top <= ra {
                        state.push_nil();
                    }
                    state.stack[ra] = result;
                    state.pc += 1;
                }
                OpCode::SETTABLE | OpCode::SETI | OpCode::SETFIELD | OpCode::SETTABUP => {
                    // __newindex 元方法 continuation (对应 C 的 luaV_finishOp default 分支):
                    // 0 个返回值，只需前进 PC
                    state.pc += 1;
                }
                OpCode::CONCAT => {
                    // 对应 C 的 luaV_finishOp 对 OP_CONCAT 的处理:
                    //   StkId top = L->top.p - 1;  // top when 'luaT_tryconcatTM' was called
                    //   int a = GETARG_A(inst);
                    //   int total = cast_int(top - 1 - (base + a));
                    //   setobjs2s(L, top - 2, top);  // put TM result in proper position
                    //   L->top.p = top - 1;
                    //   luaV_concat(L, total);  // concat them (may yield again)
                    // try_finish_metamethod 已将结果放到 res = func_idx - 2 位置
                    // (对应 setobjs2s(L, top - 2, top))
                    // 现在需要: 移除 p2 (L->top.p = top - 1)，然后拼接剩余元素
                    // 注意: a 必须加上 state.base 得到绝对栈位置 (对应 C 的 base + GETARG_A)
                    let a = state.base + opcodes::getarg_a(inst) as usize;
                    // 锚点用**逻辑**栈顶 (C 的 `L->top`, = OP_CONCAT 的 ra+n), 不是压帧位置:
                    // C: top = L->top - 1; total = top - 1 - (base+a); setobjs2s(top-2, top);
                    //    L->top = top - 1; luaV_concat(total)
                    // 锚点 = C 的 `L->top`(被中断指令的栈顶)。C 的 `luaT_callTMres` 用
                    // `res = L->top - 2`, 故 `top = metamethod_res + 2` —— 这对**每一轮**都成立,
                    // 含元方法内部再触发 concat 的嵌套轮(那里外层指令的 ra+n 不是内层调用的
                    // `L->top`, 所以不能用 logical_top)。
                    let top = protection.metamethod_res + 2;
                    // 结果已由 try_finish_metamethod 写到 metamethod_res (= C 的 top-2, 对应
                    // `setobjs2s(L, top-2, top)`), 此处不重复写。
                    state.truncate_live(top - 1);
                    let total = (top - 1).saturating_sub(a);
                    if total > 1 {
                        // 尝试直接拼接 (对应 luaV_concat 的第一步)
                        let mut vals: Vec<TValue> = state.stack[a..a + total].to_vec();
                        let top = vals.len();
                        match concat_stack(
                            state.alloc_slot(),
                            &state.string_table,
                            &mut vals,
                            top,
                            total,
                        ) {
                            Ok(()) => {
                                for (i, v) in vals.into_iter().enumerate() {
                                    state.stack[a + i] = v;
                                }
                                state.truncate_live(a + 1);
                            }
                            Err(crate::tm::TagMethodError::ConcatError { .. }) => {
                                // 直接拼接失败,调用 __concat 元方法 (可能 yield)
                                // concat_stack 可能已拼接栈顶的 string 序列(在 vals 中),
                                // 必须写回 state.stack 以反映已拼接的结果
                                state.truncate_live(a);
                                for val in vals.drain(..) {
                                    state.push_value(val);
                                }
                                Self::finish_concat_loop(state, a)?;
                            }
                        }
                    }
                    // 清除剩余槽位
                    while state.top > a + 1 {
                        state.pop_slot();
                    }
                    state.pc += 1;
                }
                _ => {
                    // 未知指令: 前进 PC
                    state.pc += 1;
                }
            }
        }

        Ok(true)
    }

    /// 完成 __close continuation — 对应 C Lua 的 luaV_finishOp 对 OP_RETURN/OP_CLOSE 的处理
    ///
    /// 快速检查是否有需要关闭的 upvalue — 避免 func::close 函数调用开销
    ///
    /// open_upval 链表按 stack_index 降序排列。若第一个 (最高 stack_index) < level,
    /// 则所有 upvalue 都不需要关闭, 可跳过 func::close 调用。
    /// perf: closure_upvalue 基准中 f 的 upvalue 在外部栈帧, 每次 return 都触发
    /// func::close 但实际无需关闭任何 upvalue。此检查避免 200M 次空函数调用。
    #[cfg_attr(not(size_optimized), inline(always))]
    fn need_close_upvals<'a>(state: &LuaState, level: usize) -> bool {
        let uv_idx = if state.open_upval != NO_UPVAL {
            state.open_upval as usize
        } else {
            return false;
        };
        let uv_ref = match crate::func::upval_slot(state, uv_idx) {
            Some(slot) => slot.borrow(),
            None => return false,
        };
        match &*uv_ref {
            UpVal::Open { stack_index, .. } => (*stack_index as usize) >= level,
            UpVal::Closed { .. } => false,
        }
    }

    /// 关闭 upvalue 或跳过 — 封装 op_return/op_return0/op_return1 的公共逻辑
    #[cfg_attr(not(size_optimized), inline(always))]
    fn close_or_skip<'a>(state: &mut LuaState<'a>) -> Result<(), VmError<'a>> {
        if Self::need_close_upvals(state, state.base) {
            // 对应 C 的 OP_RETURN: `if (L->top.p < ci->top.p) L->top.p = ci->top.p;`
            // 再 luaF_close。返回结果数可能很小（如 `return obj`），若直接用当前 top
            // 建 __close 调用帧，会覆盖仍被开 upvalue 引用的寄存器（如参数 n），
            // 使 __close 里读到的上值变成栈上残留值。
            let saved_top = state.top;
            let floor = state.frame_floor();
            if saved_top < floor {
                state.top = floor;
            }
            match crate::func::close(state, state.base, 0, 1) {
                Ok(()) => {
                    // 关闭完成（未 yield）: 恢复调用方设定的 live top（poscall 用）
                    state.top = saved_top;
                    state.close_saved_top = None;
                    Ok(())
                }
                Err(e) => {
                    // __close yield: 保留 __close 帧的 top，供 resume 继续执行；
                    // 同时记下原始 live top 供重新执行 OP_RETURN 时还原结果区上界
                    if matches!(e, VmError::Yield(_)) {
                        state.close_saved_top = Some(saved_top);
                    }
                    Err(e)
                }
            }
        } else {
            state.g_mut().twups_linked = false;
            Ok(())
        }
    }

    /// 当 __close 元方法 yield 后，resume 时 __close 函数返回，op_return 检测到
    /// is_close_continuation=true 的 PcallProtection，恢复 close 调用者状态，
    /// 重新执行 OP_RETURN/OP_CLOSE（对应 C 的 savedpc--）。
    ///
    /// 返回 true 表示已处理 continuation，op_return 应返回 Ok(None) 让 execute_loop
    /// 重新执行 OP_RETURN/OP_CLOSE。返回 false 表示不是 close continuation。
    fn finish_close_continuation<'a>(state: &mut LuaState<'a>) -> Result<bool, VmError<'a>> {
        // 两种 continuation 形态：
        // - Lua 函数 __close：resume 后继续执行该函数，其 OP_RETURN 时 base == func_idx+1；
        // - C 函数 __close（如 coroutine.yield）：resume 直接重新执行被中断的
        //   OP_RETURN，此时 base 仍是 close 调用者的 base（即 protection.saved_base），
        //   对应 C 的 finishCcall(poscall) + luaV_finishOp(savedpc--)。
        let is_close_cont = match state.pcall_protection_stack.last() {
            Some(t) if t.is_close_continuation && t.saved_filled => {
                if t.func_idx + 1 == state.base {
                    Some(true) // Lua __close 帧返回
                } else if t.saved_base == state.base {
                    Some(false) // C __close 帧 yield 后 resume
                } else {
                    None
                }
            }
            _ => None,
        };
        let is_lua_frame = match is_close_cont {
            Some(v) => v,
            None => return Ok(false),
        };

        if is_lua_frame {
            // 关闭 __close 函数栈帧的 TBC 变量和开 upvalue
            // 此时 state.base 是 __close 函数的 base
            // 如果 close 再次 yield，PcallProtection 保留供下次 resume 使用
            // 对应 C Lua 的 luaV_finishOp: savedpc-- 重新执行 OP_RETURN/OP_CLOSE
            match crate::func::close(state, state.base, 0, 1) {
                Ok(()) => {}
                Err(e) => {
                    // close yield 或出错: 不 pop PcallProtection, 不恢复状态
                    return Err(e);
                }
            }
        } else {
            // C 函数 __close 帧：弹出 pcall_c_function 保留的 C call_info 条目
            // （对应 C 的 luaD_poscall: L->ci = ci->previous）
            let func_idx = state
                .pcall_protection_stack
                .last()
                .map_or(0, |t| t.func_idx);
            if state.call_info.last().map_or(false, |e| {
                e.is_c() && e.base(&state.call_stack) == func_idx + 1
            }) {
                state.call_info.pop();
            }
        }

        // close 成功: pop PcallProtection
        let protection = state.pcall_protection_stack.pop().unwrap();

        // 恢复 close 调用者的执行上下文 (对应 C 的 L->ci = ci->previous)
        state.base = protection.saved_base;
        state.recompute_lua_frame_ceiling();
        state.pc = protection.saved_pc; // 指向 OP_RETURN/OP_CLOSE (不 +1, 重新执行)
                                        // 多返回值产出末尾也要恢复 (C 的 `ci->u2.nres`): 重新执行的 OP_RETURN 若是 MULTRET
                                        // (`table.pack(co())` 场景), 计数只能来自被中断帧当时的 L->top。
        state.mret_end = protection.saved_mret_end;
        state.num_params = protection.saved_num_params;
        state.is_vararg = protection.saved_is_vararg;
        state.proto_flag = protection.saved_proto_flag;
        state.nextraargs = protection.saved_nextraargs;
        state.closure = protection.saved_closure;
        state.tbc_list = protection.saved_tbc_list;
        // open_upval is now global, not saved/restored per-function

        // 截断栈，移除 __close 函数的帧
        state.truncate_live(protection.func_idx);
        // 还原 OP_RETURN 之前的 live top（对应 C 的 ci->u2.nres: 结果区上界）
        // 重新执行 OP_RETURN 时用它计算 MULTRET 结果数，而不是 __close 帧的 top
        if let Some(t) = state.close_saved_top.take() {
            state.top = t.min(state.top);
        }

        // 检查 close_error_status — 对应 C Lua 的 CIST_RECST 保存的错误状态
        // 当 __close continuation 是被 execute_loop 的 close continuation error 分支
        // 触发的（前一个 __close 出错后 func::close 继续关闭剩余 TBC），close_error_status
        // 保存了 pending error。此时已恢复 close 调用者的状态（state.base = 调用者 base），
        // 需继续 close 调用者的剩余 TBC 变量（对应 C Lua 的 luaF_close 循环）。
        // 如果剩余 __close 再次 yield，重新设置 close_error_status 并返回 Err(Yield)。
        if let Some(err) = state.close_error_status.take() {
            state.last_error_value = Some(err.clone());
            // 继续 close 调用者的剩余 TBC 变量（status=1, yy=1 可 yield）
            // 对应 C Lua 的 finishpcallk: luaF_close(L, func, status, 1)
            match crate::func::close(state, state.base, 1, 1) {
                Ok(()) => {
                    // close 完成: 返回 pending error 给上层 pcall
                    return match err {
                        s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
                            Err(VmError::RuntimeError(s.to_string()))
                        }
                        v => Err(VmError::RuntimeErrorValue(v)),
                    };
                }
                Err(VmError::Yield(values)) => {
                    // __close 再次 yield: 重新设置 close_error_status，返回 Yield
                    // 对应 C Lua 的 luaF_close 被 yield interrupt，finishpcallk 再次被调用
                    state.close_error_status = Some(err);
                    return Err(VmError::Yield(values));
                }
                Err(e2) => {
                    // __close 出错: 用新 error 替代 pending error
                    state.close_error_status = None;
                    return Err(e2);
                }
            }
        }

        Ok(true)
    }

    /// pcall/xpcall 正常返回 continuation — 对应 C Lua 的 finishpcallk (成功路径)
    ///
    /// yield 穿过 pcall/xpcall 后，C 函数栈帧被销毁，但保护状态保留在
    /// pcall_protection_stack 中 (saved_filled=true)。当被保护的 Lua 函数
    /// 执行 OP_RETURN 返回时，execute_loop 收到 Ok(Some(VmResult::Return { ... }))，
    /// 由此函数检查并处理 pcall/xpcall 的正常返回:
    ///   1. pop PcallProtection
    ///   2. 从 VmResult 取返回值，截断栈到 func_idx
    ///   3. 恢复 pcall 调用者的执行上下文
    ///   4. push true + 返回值，按 nresults 调整栈 (模拟 call_pcall/call_xpcall 成功返回)
    ///   5. 返回 true，execute_loop 继续循环 (pcall 调用者从 CALL 指令之后继续执行)
    ///
    /// 检查当前函数是否是 pcall 保护的函数（yield 穿过 pcall 后 resume 继续执行），
    /// 如果是则调用 finish_pcall_return 恢复 pcall 调用者状态。
    ///
    /// 背景: state.pcall 不为被保护函数 push CallFrame（不像 op_call），
    /// 所以被保护函数返回时 call_stack 可能有外层帧（pcall 调用者的帧）。
    /// 如果直接 pop 会弹出错误的外层帧，导致 base/pc 恢复到错误位置。
    ///
    /// 判定条件: 顶部 PcallProtection saved_filled=true（yield 穿过 pcall）
    /// 且 func_idx+1 == state.base（当前函数就是被 pcall 保护的函数）。
    fn try_finish_pcall_return<'a>(
        state: &mut LuaState<'a>,
        nret: usize,
        result_base: usize,
    ) -> Result<bool, VmError<'a>> {
        let is_protected = state.pcall_protection_stack.last().map_or(false, |t| {
            t.saved_filled
                && !t.is_close_continuation
                && !t.is_metamethod
                && t.func_idx + 1 == state.base
        });
        if !is_protected {
            return Ok(false);
        }
        Self::finish_pcall_return(state, nret, result_base)
    }

    /// 注意: 只处理非 close continuation、非 metamethod 的 PcallProtection。
    /// close continuation 由 finish_close_continuation 处理，
    /// metamethod 由 try_finish_metamethod 处理。
    fn finish_pcall_return<'a>(
        state: &mut LuaState<'a>,
        nret: usize,
        result_base: usize,
    ) -> Result<bool, VmError<'a>> {
        let need_finish = state.pcall_protection_stack.last().map_or(false, |t| {
            t.saved_filled && !t.is_close_continuation && !t.is_metamethod
        });
        if !need_finish {
            return Ok(false);
        }

        let protection = state.pcall_protection_stack.pop().unwrap();

        // 从 result_base 取 nret 个返回值
        let mut tmp_results: Vec<TValue> = Vec::with_capacity(nret);
        for i in 0..nret {
            if result_base + i < state.top {
                tmp_results.push(std::mem::take(&mut state.stack[result_base + i]));
            } else {
                tmp_results.push(TValue::Nil(NilKind::Strict));
            }
        }

        // 截断栈到 func_idx (移除被保护函数的栈帧)
        state.truncate_live(protection.func_idx);

        // 恢复 pcall 调用者的执行上下文
        state.base = protection.saved_base;
        state.recompute_lua_frame_ceiling();
        state.pc = protection.saved_pc; // 指向 CALL pcall 指令之后
        state.num_params = protection.saved_num_params;
        state.is_vararg = protection.saved_is_vararg;
        state.proto_flag = protection.saved_proto_flag;
        state.nextraargs = protection.saved_nextraargs;
        state.closure = protection.saved_closure;
        state.tbc_list = protection.saved_tbc_list;
        // floor 化: 外层帧从未离开 call_stack（索引 < cs_floor），按地板截掉
        // 被保护执行期间压入的内层帧即可 —— 零搬运。内层帧持有 Rc 引用随
        // CallFrame 丢弃正常减计数。
        state.call_stack.truncate(protection.cs_floor);
        // open_upval is now global, not saved/restored per-function

        // push true + 返回值，按 nresults 调整栈
        // (模拟 call_pcall/call_xpcall 的成功返回: results = [true] + tmp_results)
        // 直接调整栈 (不使用 push_results/adjust_results，避免 pending_return_adjust 问题)
        // pairs continuation: 不 push true 前缀，直接返回 __pairs 的结果
        let mut results: Vec<TValue> = if protection.is_pairs_continuation {
            tmp_results
        } else {
            let mut v = vec![TValue::Boolean(true)];
            v.extend(tmp_results);
            v
        };
        let n = if protection.nresults < 0 {
            results.len()
        } else {
            protection.nresults as usize
        };
        for i in 0..n {
            if i < results.len() {
                state.push_value(std::mem::take(&mut results[i]));
            } else {
                state.push_nil();
            }
        }

        Ok(true)
    }

    /// 完成 CONCAT 的 __concat 元方法调用后的拼接循环
    /// 对应 op_concat 的 Err 分支循环逻辑 (从 try_concat_tm 之后)
    /// 栈状态: [a, a+1, ..., result] (result 在 top-1 位置)
    /// 尝试直接拼接,如果失败继续调用 try_concat_tm (可能 yield)
    fn finish_concat_loop<'a>(state: &mut LuaState<'a>, a: usize) -> Result<(), VmError<'a>> {
        loop {
            let remaining = state.top - a;
            if remaining <= 1 {
                break;
            }
            let mut vals: Vec<TValue> = state.stack[a..a + remaining].to_vec();
            let top = vals.len();
            match concat_stack(
                state.alloc_slot(),
                &state.string_table,
                &mut vals,
                top,
                remaining,
            ) {
                Ok(()) => {
                    for (i, v) in vals.into_iter().enumerate() {
                        state.stack[a + i] = v;
                    }
                    state.truncate_live(a + 1);
                    break;
                }
                Err(crate::tm::TagMethodError::ConcatError { .. }) => {
                    // 直接拼接失败,调用 __concat 元方法
                    // concat_stack 可能已拼接栈顶的 string 序列(在 vals 中),
                    // 必须写回 state.stack 以反映已拼接的结果,
                    // 否则会错误地对两个 string 调用 __concat 元方法
                    state.truncate_live(a);
                    for val in vals.drain(..) {
                        state.push_value(val);
                    }
                    let top = state.top;
                    if top < a + 2 {
                        break;
                    }
                    let p1 = state.stack[top - 2].clone();
                    let p2 = state.stack[top - 1].clone(); // try_concat_tm 将结果写入 res (top-2),可能 yield
                    try_concat_tm(state, &p1, &p2, top - 2)?;
                    // 移除 top-1 (p2)
                    state.truncate_live(top - 1);
                    // 继续循环尝试直接拼接
                    continue;
                }
            }
        }
        Ok(())
    }

    // ========================================================================
    // Line hook 支持 — 对应 C 的 luaG_traceexec
    // ========================================================================

    /// 获取当前指令所在行号 — 对应 C 的 luaG_getfuncline
    fn get_current_line<'a>(state: &LuaState) -> i32 {
        if state.base == 0 || state.base > state.top {
            return -1;
        }
        if let TValue::LClosure(closure) = &state.stack[state.cur_func()] {
            let proto = &closure.proto;
            if proto.line_info.is_empty() || state.pc >= proto.line_info.len() {
                return -1;
            }
            // 计算行号: 基础行号 + delta 累加
            let mut base_pc = -1i32;
            let mut base_line = proto.line_defined;
            for abs in &proto.abs_line_info {
                let abs_pc = abs.pc;
                if abs_pc <= state.pc as i32 && abs_pc > base_pc {
                    base_pc = abs_pc;
                    base_line = abs.line;
                }
            }
            let mut line = base_line;
            let mut i = base_pc + 1;
            while i <= state.pc as i32 {
                let delta = proto.line_info[i as usize];
                if delta != i8::MIN {
                    line += delta as i32;
                }
                i += 1;
            }
            line
        } else {
            -1
        }
    }

    /// 检查从 old_pc 到 new_pc 是否发生了行号变化 — 对应 C 的 changedline
    fn changed_line<'a>(state: &LuaState, old_pc: i32, new_pc: i32) -> bool {
        if state.base == 0 || state.base > state.top {
            return false;
        }
        if let TValue::LClosure(closure) = &state.stack[state.cur_func()] {
            let proto = &closure.proto;
            if proto.line_info.is_empty() {
                return false;
            }
            // 简化实现: 直接比较两个 pc 对应的行号
            let old_line = Self::get_proto_line_at(proto, old_pc as usize);
            let new_line = Self::get_proto_line_at(proto, new_pc as usize);
            old_line != new_line
        } else {
            false
        }
    }

    /// 获取 proto 在指定 pc 处的行号
    fn get_proto_line_at(proto: &Proto, pc: usize) -> i32 {
        if proto.line_info.is_empty() || pc >= proto.line_info.len() {
            return -1;
        }
        let mut base_pc = -1i32;
        let mut base_line = proto.line_defined;
        for abs in &proto.abs_line_info {
            let abs_pc = abs.pc;
            if abs_pc <= pc as i32 && abs_pc > base_pc {
                base_pc = abs_pc;
                base_line = abs.line;
            }
        }
        let mut line = base_line;
        let mut i = base_pc + 1;
        while i <= pc as i32 {
            let delta = proto.line_info[i as usize];
            if delta != i8::MIN {
                line += delta as i32;
            }
            i += 1;
        }
        line
    }

    /// 调用 hook 函数 — 对应 C 的 luaD_hook(L, event, line)
    ///
    /// 在栈上压入 hook 函数和参数 (event, line)，通过 pcall 调用，
    /// 然后恢复栈。hook 调用期间临时禁用 hook 避免递归。
    /// event 可以是 "line", "call", "return" 等
    ///
    /// `frame_base`: 指定 hook_entry 的 base（触发 hook 的帧的 base）。
    ///   - None: 使用 state.base（适用于 line hook、Lua 函数 call hook、return hook）
    ///   - Some(base): 使用指定 base（适用于 C 函数 call hook，此时 state.base 尚未更新）
    pub fn call_hook<'a>(
        state: &mut LuaState<'a>,
        event: &str,
        line: i32,
        frame_base: Option<usize>,
        ftransfer: i32,
        ntransfer: i32,
    ) -> Result<(), VmError<'a>> {
        let hook_fn = match &state.hook_func {
            Some(f) => f.clone(),
            None => return Ok(()),
        };

        // 对应 C 的 luaD_hook: if (hook && L->allowhook)
        if !state.allowhook {
            return Ok(());
        }

        // 设置 transferinfo — 对应 C 的 L->transferinfo
        state.transferinfo_ftransfer = ftransfer;
        state.transferinfo_ntransfer = ntransfer;

        // 保存当前栈顶 — 对应 C 的 savestack(L, L->top.p)
        // 必须同时保存 stack.len() 和 state.top:
        // - stack.len() 用于 truncate 恢复栈
        // - state.top 用于恢复 MULTRET 结果的栈顶指针
        //   (如 table.unpack 返回多值后, state.top 指向结果末尾;
        //    hook 函数执行期间 state.top 被 pcall/op_call 修改,
        //    若不恢复, state.top > stack.len() 导致后续 SETLIST 越界)
        let saved_stack_len = state.stack.len();
        let saved_state_top = state.top;
        // 多返回值交接字段同样要保存: hook 里执行的 Lua 代码会更新它, 而 hook 结束后
        // 调用点可能仍处于「上一条指令产出多返回值」的位置 (如 SETLIST 的 c==0)。
        let saved_mret_end = state.mret_end;
        // scratch (hook 帧) 压在帧上界之上 (对应 C 的 luaD_hook 前 `savestate`)
        state.savestate();

        // 对应 C 的 L->allowhook = 0 (防止递归)
        state.allowhook = false;

        // 压入 hook 函数和参数: f(event, line)
        // 对应 C 的 hookf: currentline >= 0 时推入 integer, 否则推入 nil
        state.push_value(hook_fn.clone());
        let event_str = state.intern_str(event);
        state.push_value(event_str);
        if line >= 0 {
            state.push_value(TValue::Integer(line as LuaInteger));
        } else {
            state.push_nil();
        }

        // 推入 CallInfoEntry，标记为 hook 调用（对应 C 的 CIST_HOOKED）
        // debug.getinfo(1) 会从 call_info.last() 获取 namewhat
        let hook_closure = match &hook_fn {
            TValue::LClosure(c) => Some(c.clone()),
            _ => None,
        };

        // hook_entry 的 base 指向触发 hook 的帧的 base
        // 这样 debug.getinfo(2) 能通过 state.stack[entry.func] 获取触发帧的闭包
        // perf: caller_proto 延迟计算 (同 op_call), 避免 hook 路径中 Rc::clone
        let hook_base = frame_base.unwrap_or(state.base);

        state.call_info.push(crate::state::CallInfoEntry::full(
            false,
            hook_closure,
            hook_base,
            hook_base.saturating_sub(1),
            state.pc,
            Some("?"),
            "hook",
            state.proto_flag,
            state.nextraargs,
        ));

        // 调用 hook 函数 (2 个参数, 0 个返回值)
        // 临时保存并清空 call_stack，防止 hook 函数 RETURN0 时 op_return0
        // 弹出错误的 CallFrame（pcall 不推入 call_stack，否则会 pop 掉
        // 触发 hook 的函数调用者帧）。清空后 op_return0 走 else 分支
        // 返回 VmResult::Return，execute_loop 正常返回到 pcall。
        //
        // call_stack 被换出的窗口内，call_info 中引用外层帧的 Lua 薄条目
        // 无法经 frame_idx 解析（hook 的 pcall 期间可能压入引用内层帧的条目）。
        // 先物化外层薄条目；若 hook 内 yield（极端场景），内层帧将被
        // saved_call_stack 覆盖丢失，内层薄条目也一并物化以保安全。
        for e in state.call_info.iter_mut() {
            if matches!(e, crate::state::CallInfoEntry::Lua { .. }) {
                *e = crate::state::CallInfoEntry::Full(Box::new(
                    crate::state::materialize_entry_slices(&state.stack, &state.call_stack, e),
                ));
            }
        }
        let saved_call_stack = std::mem::take(&mut state.call_stack);
        let status = state.pcall(2, 0, 0);
        if status == crate::state::LUA_YIELD {
            // hook 内 yield: 内层帧即将被 saved_call_stack 覆盖丢弃，
            // 引用它们的薄条目先物化
            for e in state.call_info.iter_mut() {
                if matches!(e, crate::state::CallInfoEntry::Lua { .. }) {
                    *e = crate::state::CallInfoEntry::Full(Box::new(
                        crate::state::materialize_entry_slices(&state.stack, &state.call_stack, e),
                    ));
                }
            }
        }
        state.call_stack = saved_call_stack;

        // 弹出 CallInfoEntry
        state.call_info.pop();

        // 如果出错，从栈上获取错误消息（pcall 把错误消息推入 func_idx 位置）
        let err_msg = if status != 0 {
            // pcall 出错时，错误消息在 saved_stack_len 位置（func_idx）
            let msg = if saved_stack_len < state.top {
                match &state.stack[saved_stack_len] {
                    s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
                        lua_string_as_str(s).to_string()
                    }
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            Some(msg)
        } else {
            None
        };

        // 恢复栈顶 — 对应 C 的 L->top.p = restorestack(L, top)
        // 必须同时恢复 stack 和 state.top:
        // - stack.truncate 恢复栈内容
        // - state.top 恢复 MULTRET 结果的栈顶指针
        //   (hook 函数执行期间 state.top 被 pcall/op_call 修改为 hook 帧大小,
        //    若不恢复, 后续 SETLIST 用 state.top 计算 n_actual 时越界)
        state.truncate_live(saved_stack_len);
        state.top = saved_state_top;
        state.mret_end = saved_mret_end;
        state.reset_mret();
        state.mret_end = saved_mret_end;

        // 对应 C 的 L->allowhook = 1 (恢复 hook)
        state.allowhook = true;

        if let Some(msg) = err_msg {
            let msg = if msg.is_empty() {
                "error in hook function".to_string()
            } else {
                msg
            };
            return Err(VmError::RuntimeError(msg));
        }

        Ok(())
    }

    // ========================================================================
    // 操作码实现
    // ========================================================================

    #[inline]
    fn op_move<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        // 对应 C 的 `setobjs2s(L, ra, RB(i))`: 无条件 16B 覆盖写, 引用计数修正
        // (新值 inc / 旧值 release) 合并为单次判定并出线到冷路径 —— 见 copy_stack_slot。
        Self::copy_stack_slot(drop_queue, stack, a, b);
    }

    #[inline]
    fn op_loadi<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let val = opcodes::getarg_sbx(inst) as LuaInteger;
        Self::write_stack(drop_queue, stack, a, TValue::Integer(val));
    }

    #[inline]
    fn op_loadf<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let val = opcodes::getarg_sbx(inst) as LuaNumber;
        Self::write_stack(drop_queue, stack, a, TValue::Float(val));
    }

    #[inline]
    fn op_loadk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let idx = opcodes::getarg_bx(inst) as usize;
        let val = unsafe { constants.get_unchecked(idx) }.clone();
        Self::write_stack(drop_queue, stack, a, val);
    }

    #[inline]
    fn op_loadkx<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        state.pc += 1;
        let extra = state.cur_proto().code[state.pc];
        let extra_idx = opcodes::getarg_ax(extra) as usize;
        let val = state.cur_proto().constants[extra_idx].clone();
        Self::write_stack_state(state, a, val);
        state.pc += 1;
        Ok(())
    }

    #[inline]
    fn op_loadfalse<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        Self::write_stack(drop_queue, stack, a, TValue::Boolean(false));
    }

    #[inline]
    fn op_lfalseskip<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        Self::write_stack(drop_queue, stack, a, TValue::Boolean(false));
    }

    #[inline]
    fn op_loadtrue<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        Self::write_stack(drop_queue, stack, a, TValue::Boolean(true));
    }

    #[inline]
    fn op_loadnil<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst);
        for i in 0..=b {
            Self::write_stack(
                drop_queue,
                stack,
                a + i as usize,
                TValue::Nil(NilKind::Strict),
            );
        }
    }

    #[inline]
    fn op_getupval<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        base: usize,
        inst: Instruction,
        upvals: &UpValVec<'a>,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let val = {
            #[cfg(feature = "fast_unsafe")]
            debug_assert!(b < upvals.len());
            #[cfg(feature = "fast_unsafe")]
            let uv: &UpVal<'a> = unsafe { &*upvals[b].as_ref().as_ptr() };
            #[cfg(not(feature = "fast_unsafe"))]
            let uv_guard = upvals[b].borrow();
            #[cfg(not(feature = "fast_unsafe"))]
            let uv: &UpVal<'a> = &uv_guard;
            match uv {
                UpVal::Closed { value } => value,
                UpVal::Open { stack_index, .. } => Self::read_stack(stack, *stack_index as usize),
            }
            .clone()
        };
        Self::write_stack(drop_queue, stack, a, val);
        Ok(Next::Continue)
    }

    #[inline]
    fn op_setupval<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction) -> () {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let val = Self::read_stack_state(state, a).clone();
        // fast_unsafe: 用 as_ptr() 跳过 RefCell borrow_mut/unborrow 开销
        // 安全性: VM 单线程, &mut state 保证无并发借用
        #[cfg(feature = "fast_unsafe")]
        {
            let upvals = unsafe { &*state.closure_upvals().as_ptr() };
            if b < upvals.len() {
                let uv = unsafe { &mut *upvals[b].as_ref().as_ptr() };
                match uv {
                    UpVal::Closed { value } => {
                        unsafe {
                            state.gc_mut().cond_gc();
                        }
                        // perf: 跳过 trivially-droppable 旧值的 drop_glue
                        // (与 write_stack 同理, upvalue 常持有 number 值; 判定见
                        //  `old_slot_holds_ref` —— 单次比较)
                        if Self::old_slot_holds_ref(value) {
                            *value = val;
                        } else {
                            unsafe {
                                std::ptr::write(value, val);
                            }
                        }
                    }
                    UpVal::Open { stack_index, .. } => {
                        if (*stack_index as usize) < state.top {
                            // perf: 同上, 跳过 trivially-droppable 旧值的 drop_glue
                            let slot = &mut state.stack[*stack_index as usize];
                            if Self::old_slot_holds_ref(slot) {
                                *slot = val;
                            } else {
                                unsafe {
                                    std::ptr::write(slot, val);
                                }
                            }
                        }
                    }
                }
            }
        }
        // 安全版: borrow 守卫 (语义等价)。cond_gc 必须先于 borrow_mut 执行 —
        // GC 标记路径会对同一 RefCell 调 borrow() (gc.rs collect_roots_into),
        // 与守卫重叠会让 RefCell 双借用 panic。
        #[cfg(not(feature = "fast_unsafe"))]
        {
            let needs_barrier =
                matches!(state.closure_upvals().borrow().get(b), Some(u) if !u.borrow().is_open());
            if needs_barrier {
                unsafe {
                    state.gc_mut().cond_gc();
                }
            }
            // safe 构建: 直接匹配字段 (借用仅覆盖 closure/empty_upvals, 与
            // 下方 &mut state.stack 不冲突)。
            let upvals_cell = match &state.closure {
                Some(cl) => &cl.upvals,
                None => &state.empty_upvals,
            };
            let upvals = upvals_cell.borrow_mut();
            if b < upvals.len() {
                let mut uv = upvals[b].borrow_mut();
                match &mut *uv {
                    UpVal::Closed { value } => {
                        *value = val;
                    }
                    UpVal::Open { stack_index, .. } => {
                        let idx = *stack_index as usize;
                        if idx < state.top {
                            state.stack[idx] = val;
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn op_gettabup<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
        #[cfg(feature = "fast_unsafe")] cl_upvals: *const UpValVec<'a>,
    ) -> Result<(bool, usize), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let kb_idx = opcodes::getarg_c(inst) as usize;
        let key = unsafe { state.cur_proto().constants.get_unchecked(kb_idx) };
        // perf 快速路径: 原始读 (命中即返回, 有无元表皆可) 用引用避免 key 和 upval_val 的 clone
        // (类似 op_getfield 优化)。
        // Split borrowing: 显式取 state 各字段引用,允许同时借用 stack/constants/closure_upvals。
        // uv_ref (RefCell::borrow) 在 block 内存活; get_and_metatable 返回 owned,
        // block 结束后释放借用,再调 write_stack。
        // perf: 单次探测特化 — find_str_ref 一次哈希查找返回命中槽引用,
        // 按值类型分支: BuiltinFn (Copy 直取零 clone) / Table (结构 copy)
        // / 其他 → 通用路径。元表/非短串键 → None 走原路径, 语义不变。
        // 借用冲突处理: BuiltinFn/Table 分支先提取 owned 值 (Copy/clone)
        // 后结束借用, 再调 write_stack (需要 &mut state)。
        let spec: Option<SpecValue<'a>> = {
            // fast_unsafe: 复用主循环缓存的闭包上值表指针 (对应 C 的 cl->upvals)
            #[cfg(feature = "fast_unsafe")]
            let upvals: &UpValVec<'a> = unsafe { &*cl_upvals };
            #[cfg(not(feature = "fast_unsafe"))]
            let upvals_guard = state.closure_upvals().borrow();
            #[cfg(not(feature = "fast_unsafe"))]
            let upvals: &UpValVec<'a> = &upvals_guard;
            if b < upvals.len() {
                #[cfg(feature = "fast_unsafe")]
                let uv: &UpVal<'a> = unsafe { &*upvals[b].as_ref().as_ptr() };
                #[cfg(not(feature = "fast_unsafe"))]
                let uv_guard = upvals[b].borrow();
                #[cfg(not(feature = "fast_unsafe"))]
                let uv: &UpVal<'a> = &uv_guard;
                let table_ref = match uv {
                    UpVal::Closed { value } => value,
                    UpVal::Open { stack_index, .. } => {
                        Self::read_stack_state(state, *stack_index as usize)
                    }
                };
                match table_ref {
                    // fast_unsafe: 命中槽引用 + 位拷贝/免 clone 提取
                    #[cfg(feature = "fast_unsafe")]
                    TValue::Table(t) => match t.find_str_ref(key) {
                        Some(TValue::BuiltinFn(bf)) => Some(SpecValue::Builtin(*bf)),
                        Some(TValue::Table(t2)) => {
                            // perf: 目标槽若已持同一表 (GETTABUP(math) 每迭代写同槽),
                            // 跳过 clone + 覆写 — Rc 计数无扰动, 免 inc/dec 往返。
                            // 判定用 data Rc 指针 (同 heap 对象)。命中跳过时槽内容
                            // 已是期望值, 无需写栈。
                            if a < state.top {
                                if let TValue::Table(old) = &state.stack[a] {
                                    if crate::objects::TableDataRc::ptr_eq(&old.data, &t2.data) {
                                        Some(SpecValue::Skip)
                                    } else {
                                        Some(SpecValue::Table(t2.clone()))
                                    }
                                } else {
                                    Some(SpecValue::Table(t2.clone()))
                                }
                            } else {
                                Some(SpecValue::Table(t2.clone()))
                            }
                        }
                        Some(v @ (TValue::Float(_) | TValue::Integer(_))) => {
                            // perf: trivial 值直取 — 同 GETFIELD 特化
                            let copy = unsafe { std::ptr::read(v) };
                            Some(SpecValue::Trivial(copy))
                        }
                        _ => None,
                    },
                    // 安全版: borrow 守卫内查找, 命中值 owned 返回
                    #[cfg(not(feature = "fast_unsafe"))]
                    TValue::Table(t) => match t.find_str_ref(key) {
                        Some(TValue::BuiltinFn(bf)) => Some(SpecValue::Builtin(bf)),
                        Some(TValue::Table(t2)) => {
                            // 目标槽若已持同一表 → 跳过覆写 (Rc 计数无扰动)
                            if a < state.top {
                                if let TValue::Table(old) = &state.stack[a] {
                                    if crate::objects::TableDataRc::ptr_eq(&old.data, &t2.data) {
                                        Some(SpecValue::Skip)
                                    } else {
                                        Some(SpecValue::Table(t2))
                                    }
                                } else {
                                    Some(SpecValue::Table(t2))
                                }
                            } else {
                                Some(SpecValue::Table(t2))
                            }
                        }
                        Some(v @ (TValue::Float(_) | TValue::Integer(_))) => {
                            Some(SpecValue::Trivial(v))
                        }
                        _ => None,
                    },
                    _ => None,
                }
            } else {
                None
            }
        };
        match spec {
            Some(SpecValue::Builtin(bf)) => {
                // 覆写跳过: 循环内同槽每迭代落同 BuiltinFn (全局 pure 函数直取)
                // — func 指针位级相等即同对象, 免 write_stack。跳过时仍须执行
                // write_stack 的 top 抬升语义 (top 可能曾被截到槽 a 之下, 漏抬
                // 会丢 nargs/GC 扫描, #130 类)。
                if !matches!(state.stack.get(a), Some(TValue::BuiltinFn(of)) if std::ptr::fn_addr_eq(of.func, bf.func))
                {
                    Self::write_stack_state(state, a, TValue::BuiltinFn(bf));
                }
                // 窄 superblock: `sin(i)` 直取字段后接 MOVE+CALL 连缀 → 在本
                // handler 内完成参数装载与纯调用, 省 2 次 dispatch。mv_idx =
                // GETFIELD 位 (cur+1); 命中返回 2 → 跳过 MOVE+CALL。
                let n = Self::fuse_pure_call(base, state, a, bf, pc)?;
                return Ok((true, pc + n));
            }
            Some(SpecValue::Table(t)) => {
                // perf: 融合紧随的 GETFIELD (B == A) — `_ENV.math.sin` 连读是
                // 浮点热循环的最常见形态 (bench 每迭代 3 组)。省一整次指令循环
                // (fetch+prefix+dispatch)。先在 t 上查字段值 (借表), 释放借用后
                // 写表槽, 最后写字段值 — GETFIELD 的 A' 常等于 GETTABUP 的 A
                // (`GETTABUP 4 0 math; GETFIELD 4 4 sin`), 后写覆盖先写, 顺序即语义。
                // 未命中/非短串键 → 走原 GETFIELD 全路径 (元表语义由原指令保证)。
                let fused: Option<TValue<'a>> = Self::try_fuse_getfield(state, a, &t, pc - 1);
                if let Some(v) = fused {
                    // 中间表写会被字段值覆写 (a2 == table_slot) — 直写终值。
                    // 旧槽为同 BuiltinFn 时跳过覆写: 判别式+函数指针位级相等
                    // (同 name 指针 ⇒ 同全局名表条目, 语义同对象)。
                    // 关键: 旧值恰为 BuiltinFn (非 Table) 时, 表写与字段写都被
                    // 省略 → t 在借用结束自然 drop, 无泄漏; 旧值为 Table 时
                    // 必须表写 (t 吸收其 Rc), 再字段写。
                    let mut skip = 1usize; // GETFIELD
                    match v {
                        TValue::BuiltinFn(nf) => {
                            if matches!(state.stack.get(a), Some(TValue::BuiltinFn(of)) if std::ptr::fn_addr_eq(of.func, nf.func))
                            {
                                // 跳过覆写仍需 top 抬升语义 (write_stack 副作用)
                                if a >= state.top {
                                    state.top = a + 1;
                                }
                            } else {
                                // write_stack 自带旧值 trivial/Copy 检查: 旧槽若
                                // 是其他指令刚写的 Table 等带 Rc 值, 正常走 drop,
                                // 不能裸 ptr::write (泄漏)。
                                Self::write_stack_state(state, a, v);
                            }
                            skip += Self::fuse_pure_call(base, state, a, nf, pc + 1)?;
                        }
                        other => {
                            Self::write_stack_state(state, a, TValue::Table(t));
                            Self::write_stack_state(state, a, other);
                        }
                    }
                    return Ok((true, pc + skip));
                } else {
                    Self::write_stack_state(state, a, TValue::Table(t));
                    return Ok((true, pc));
                }
            }
            Some(SpecValue::Trivial(v)) => {
                Self::write_stack_state(state, a, v);
                return Ok((true, pc));
            }
            Some(SpecValue::Skip) => {
                // 目标槽已持同对象: 槽内容即期望值, 只推进 pc (循环头已覆盖)
                return Ok((true, pc));
            }
            None => {} // fall through
        }
        let fast_result: Option<Option<TValue>> = {
            #[cfg(feature = "fast_unsafe")]
            let closure_upvals: &UpValVec<'a> = unsafe { &*cl_upvals };
            #[cfg(not(feature = "fast_unsafe"))]
            let closure_upvals = state.closure_upvals().borrow();
            if b < closure_upvals.len() {
                let uv_ref = closure_upvals[b].borrow();
                let table_ref = match &*uv_ref {
                    UpVal::Closed { value } => value,
                    UpVal::Open { stack_index, .. } => {
                        Self::read_stack_state(state, *stack_index as usize)
                    }
                };
                match table_ref {
                    TValue::Table(t) => {
                        let (val, has_mt) = t.get_and_metatable(key);
                        // perf: 原始读命中 → __index 不参与, 有元表也直接返回 (同 op_getfield)
                        if !has_mt || val.is_some() {
                            Some(val)
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(get_result) = fast_result {
            let val = get_result.unwrap_or(TValue::Nil(NilKind::Strict));
            Self::write_stack_state(state, a, val);
            return Ok((true, pc));
        }
        Ok((false, pc))
    }

    /// GETTABUP 冷路径: 原始读未命中且有元表 / 非 Table 类型, 需要走 table_get 查 __index。
    #[cold]
    fn op_gettabup_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let kb_idx = opcodes::getarg_c(inst) as usize;
        // 慢速路径: 原始读未命中且有元表 / 非 Table 类型 — 此处才 clone
        let key = unsafe { state.cur_proto().constants.get_unchecked(kb_idx) }.clone();
        let upval_val = if b < state.closure_upvals().borrow().len() {
            let upvals = state.closure_upvals().borrow();
            let uv_ref = upvals[b].borrow();
            match &*uv_ref {
                UpVal::Closed { value } => value,
                UpVal::Open { stack_index, .. } => {
                    Self::read_stack_state(state, *stack_index as usize)
                }
            }
            .clone()
        } else {
            TValue::Nil(NilKind::Strict)
        };
        match Self::table_get_missed_dest(state, &upval_val, &key, VarSource::Upval(b), a)? {
            GetOutcome::Value(result) => {
                Self::write_stack_state(state, a, result);
                Ok(Next::Continue)
            }
            // LClosure __index 帧已压: 结果由帧返回写入 a (return_base=a),
            // state.pc 已指向元方法帧第 0 条指令
            GetOutcome::Pushed => Ok(Next::ReloadSynced),
        }
    }

    /// GETTABLE 热路径 (同 [`Self::op_geti`]): 只做「原始读」的直查 (命中即返回,
    /// 有元表也可), 命中即写槽并返回 `Ok(true)`; 原始读未命中且有元表 / 非 Table
    /// 返回 `Ok(false)`, 由 [`Self::op_gettable_cold`] 走 `__index` / 报错。分离的收益:
    /// 主循环内联体只剩快路径 (慢路径的 clone / 元方法调用全部移出;
    /// savepc 由主循环在调用冷路径前完成),
    /// 且快路径不可能回调 Lua ⇒ 分发表无需在此刷新 `trap` (hook_mask 缓存)。
    #[inline]
    fn op_gettable<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let table_val = Self::read_stack(stack, b);
        let key = Self::read_stack(stack, c);
        // perf 快速路径: 原始读 (命中即返回, 有无元表皆可) 直接用 get_and_metatable,
        // 跳过 table_get 包装层
        // + table_val/key 两次 clone。直接用栈索引访问避免 read_stack 借用冲突。
        if let TValue::Table(t) = table_val {
            let (val, has_mt) = t.get_and_metatable(key);
            // perf: 原始读命中 → __index 不参与, 有元表也直接返回 (同 op_getfield)。
            // 直接在本层分流, 不再把结果包成 `Option<Option<TValue>>` 中转到调用方
            // (旧写法要多一次 Option 包装/解包与 unwrap_or 的 Nil 构造)。
            if has_mt && val.is_none() {
                return Ok(false);
            }
            let val = match val {
                Some(v) => v,
                None => TValue::Nil(NilKind::Strict),
            };
            Self::write_stack(drop_queue, stack, a, val);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// GETTABLE 冷路径: 原始读未命中且有元表 / 非 Table 类型, 需要走 table_get 查 __index。
    #[cold]
    fn op_gettable_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let table_val = Self::read_stack_state(state, b).clone();
        // perf: 单步特化 —— 原始读已确定未命中且操作数是 Table 时, 直接把 __index
        // 元方法查出来: 可调用者走 call_meta_push, 省掉 table_get_impl 的
        // `Option<TValue>` 搬运 (take/放回 16B 往返) 与第二次 table clone
        // (owned 值直接 move 进元方法帧槽)。__index 为表/非可调用值等链式场景
        // 仍回落到通用路径 (那里会重查一次, 但属冷门分支)。
        let index_fn = match &table_val {
            TValue::Table(t) => t.get_tm_lookup(&state.tmnames[TagMethod::Index as usize]),
            _ => None,
        };
        if let Some(f) = index_fn {
            if matches!(
                f,
                TValue::LClosure(_)
                    | TValue::LCFn(_)
                    | TValue::CClosure(_)
                    | TValue::BuiltinFn(_)
                    | TValue::RustClosure(_)
                    | TValue::LightUserData(_)
            ) {
                let key = Self::read_stack_state(state, c).clone();
                return match Self::call_meta_push(state, f, table_val, key, a, TagMethod::Index)? {
                    // 元方法帧已压: 结果由帧返回写入 a (return_base=a)
                    TmCall::Pushed => Ok(Next::ReloadSynced),
                    // 旧同步路径: call_tm_res 已把结果写进 a 槽, 无需再搬运
                    TmCall::Done => Ok(Next::Continue),
                };
            }
        }
        let key = Self::read_stack_state(state, c).clone();
        match Self::table_get_missed_dest(
            state,
            &table_val,
            &key,
            VarSource::Reg(opcodes::getarg_b(inst) as usize),
            a,
        )? {
            GetOutcome::Value(result) => {
                Self::write_stack_state(state, a, result);
                Ok(Next::Continue)
            }
            // LClosure __index 帧已压: 结果由帧返回写入 a (return_base=a),
            // state.pc 已指向元方法帧第 0 条指令
            GetOutcome::Pushed => Ok(Next::ReloadSynced),
        }
    }

    #[inline]
    fn op_geti<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as LuaInteger;
        let table_val = Self::read_stack(stack, b);
        let key = TValue::Integer(c);
        // perf 快速路径: 原始读 (命中即返回, 有无元表皆可) 直接用 get_and_metatable,
        // 跳过 table_get 包装层
        // (current.take/unwrap_or/match Table/MAXTAGLOOP 循环 + table_val clone)。
        // 大量数组访问 (t[i]) 操作普通数组表 (无 __index), 命中路径省去 TValue clone+drop。
        let fast_result: Option<Option<TValue>> = {
            if let TValue::Table(t) = table_val {
                let (val, has_mt) = t.get_and_metatable(&key);
                // perf: 原始读命中 → __index 不参与, 有元表也直接返回 (同 op_getfield)
                if !has_mt || val.is_some() {
                    Some(val)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(get_result) = fast_result {
            let val = get_result.unwrap_or(TValue::Nil(NilKind::Strict));
            Self::write_stack(drop_queue, stack, a, val);
            return Ok(true);
        }
        Ok(false)
    }

    /// GETI 冷路径: 原始读未命中且有元表 / 非 Table 类型, 需要走 table_get 查 __index。
    #[cold]
    fn op_geti_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = opcodes::getarg_c(inst) as LuaInteger;
        let table_val = Self::read_stack_state(state, b);
        let key = TValue::Integer(c);
        // 慢速路径: 原始读未命中且有元表 / 非 Table 类型, 需要走 table_get 查 __index
        let table_val = table_val.clone();
        match Self::table_get_missed_dest(
            state,
            &table_val,
            &key,
            VarSource::Reg(opcodes::getarg_b(inst) as usize),
            a,
        )? {
            GetOutcome::Value(result) => {
                Self::write_stack_state(state, a, result);
                Ok(Next::Continue)
            }
            // LClosure __index 帧已压: 结果由帧返回写入 a (return_base=a),
            // state.pc 已指向元方法帧第 0 条指令
            GetOutcome::Pushed => Ok(Next::ReloadSynced),
        }
    }

    #[inline]
    fn op_getfield<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<(bool, usize), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c_key = opcodes::getarg_c(inst) as usize;
        let table_val = Self::read_stack_state(state, b);
        let key = unsafe { state.cur_proto().constants.get_unchecked(c_key) };
        // perf 快速路径: 原始读 (命中即返回, 有无元表皆可) 直接用 get_and_metatable,
        // 跳过 table_get 包装层
        // + table_val clone。大量表字段访问 (t.field) 操作普通表 (无 __index)。
        //
        // perf 优化: 快速路径用 state.cur_proto().constants.get(c_key) 返回的 &TValue 引用,
        // 避免每次都 clone key (Str 类型 → Rc inc/dec)。state.cur_proto().constants 是 Rc<Vec<TValue>>,
        // get 返回 Option<&TValue>, 与 read_stack 的 &state.stack 借用兼容 (均不可变借用)。
        // get_and_metatable 返回 owned Option<TValue>, block 结束后借用释放, 再调 write_stack。
        // perf: 单次探测特化 — find_str_ref 一次哈希查找 (原始读, 与元表无关),
        // BuiltinFn (Copy) / Table (结构 copy) 直取免 TValue::clone; 其他/非短串键走原路径。
        let spec: Option<SpecValue> = {
            if let TValue::Table(t) = table_val {
                #[cfg(feature = "fast_unsafe")]
                {
                    match t.find_str_ref(key) {
                        Some(TValue::BuiltinFn(bf)) => Some(SpecValue::Builtin(*bf)),
                        Some(TValue::Table(t2)) => Some(SpecValue::Table(t2.clone())),
                        // perf: trivial 值 (number) 直取 — 免二次哈希查找 (get_and_metatable)
                        // 与 owned clone。字段持浮点/整数的表读 (d_field 基准) 大量命中。
                        Some(v @ (TValue::Float(_) | TValue::Integer(_))) => {
                            // trivially-droppable: 16B 位模式拷贝免 clone (同 op_move)
                            let copy = unsafe { std::ptr::read(v) };
                            Some(SpecValue::Trivial(copy))
                        }
                        _ => None,
                    }
                }
                #[cfg(not(feature = "fast_unsafe"))]
                {
                    match t.find_str_ref(key) {
                        Some(TValue::BuiltinFn(bf)) => Some(SpecValue::Builtin(bf)),
                        Some(TValue::Table(t2)) => Some(SpecValue::Table(t2)),
                        Some(v @ (TValue::Float(_) | TValue::Integer(_))) => {
                            Some(SpecValue::Trivial(v))
                        }
                        _ => None,
                    }
                }
            } else {
                None
            }
        };
        match spec {
            Some(SpecValue::Builtin(bf)) => {
                if !matches!(state.stack.get(a), Some(TValue::BuiltinFn(of)) if std::ptr::fn_addr_eq(of.func, bf.func))
                {
                    Self::write_stack_state(state, a, TValue::BuiltinFn(bf));
                }
                // 窄 superblock: `f(i)` 全局直取 (GETTABUP _ENV f + 此处融合) 或
                // 任意表字段 pure 函数后接 MOVE+CALL → 省 2 次 dispatch。
                let n = Self::fuse_pure_call(base, state, a, bf, pc)?;
                return Ok((true, pc + n));
            }
            Some(SpecValue::Table(t)) => {
                Self::write_stack_state(state, a, TValue::Table(t));
                return Ok((true, pc));
            }
            Some(SpecValue::Trivial(v)) => {
                Self::write_stack_state(state, a, v);
                return Ok((true, pc));
            }
            Some(SpecValue::Skip) => {
                // 目标槽已持同对象: 槽内容即期望值, 只推进 pc (循环头已覆盖)
                return Ok((true, pc));
            }
            None => {} // fall through
        }
        let fast_result: Option<Option<TValue>> = {
            if let TValue::Table(t) = table_val {
                let (val, has_mt) = t.get_and_metatable(key);
                // perf: 原始读命中时 __index 不会参与 (`luaV_finishget` 先做原始读,
                // 命中即返回), 所以有元表也能直接返回。原先「有元表一律交冷路径」会把
                // OOP 实例字段读 (`setmetatable` 的 table, 字段直接存在) 全部推给
                // table_get (key/table clone + pc sync + 二次查找), 是最常见形态。
                if !has_mt || val.is_some() {
                    Some(val)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(get_result) = fast_result {
            let val = get_result.unwrap_or(TValue::Nil(NilKind::Strict));
            Self::write_stack_state(state, a, val);
            return Ok((true, pc));
        }
        Ok((false, pc))
    }

    /// GETFIELD 冷路径: 原始读未命中且有元表 / 非 Table 类型, 需要走 table_get 查 __index。
    #[cold]
    fn op_getfield_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c_key = opcodes::getarg_c(inst) as usize;
        // 慢速路径: 原始读未命中且有元表 / 非 Table 类型 — 此处才 clone key
        let key = unsafe { state.cur_proto().constants.get_unchecked(c_key) }.clone();
        let table_val = Self::read_stack_state(state, b).clone();
        match Self::table_get_missed_dest(
            state,
            &table_val,
            &key,
            VarSource::Reg(opcodes::getarg_b(inst) as usize),
            a,
        )? {
            GetOutcome::Value(result) => {
                Self::write_stack_state(state, a, result);
                Ok(Next::Continue)
            }
            // LClosure __index 帧已压: 结果由帧返回写入 a (return_base=a),
            // state.pc 已指向元方法帧第 0 条指令
            GetOutcome::Pushed => Ok(Next::ReloadSynced),
        }
    }

    /// SETTABUP 热路径 (`_ENV.x = v` / `upval[k] = v`): upvalue 持「无元表 Table」
    /// 且 key 非 nil/NaN 时直接写并返回 `Ok(true)`; 有元表 / 非 Table / 非法 key
    /// 返回 `Ok(false)` 交 [`Self::op_settabup_cold`]。与 SETTABLE 同理, 本路径会
    /// 分配 (可能 GC → finalizer sethook) ⇒ 分发表两个分支后都要刷新 `trap`。
    #[inline]
    fn op_settabup<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b_key = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst);
        // 热路径不 clone 常量键 / upvalue 表: 命中才取表句柄 (Rc +1) 与解析值。
        let fast_t = {
            let upvals = state.closure_upvals().borrow();
            if a < upvals.len() {
                let uv_ref = upvals[a].borrow();
                match &*uv_ref {
                    UpVal::Closed { value } => match value {
                        TValue::Table(t) if !t.has_metatable() => Some(t.clone()),
                        _ => None,
                    },
                    UpVal::Open { stack_index, .. } => {
                        match Self::read_stack_state(state, *stack_index as usize) {
                            TValue::Table(t) if !t.has_metatable() => Some(t.clone()),
                            _ => None,
                        }
                    }
                }
            } else {
                None
            }
        };
        if let Some(t) = fast_t {
            // nil/NaN key 走慢速路径报错 (常量键同样可能是 nil/NaN, 同 SETTABLE)
            let key_ref = unsafe { state.cur_proto().constants.get_unchecked(b_key) };
            let key_ok = match key_ref {
                TValue::Nil(_) => false,
                TValue::Float(f) => !f.is_nan(),
                _ => true,
            };
            if key_ok {
                let key = key_ref.clone();
                let val = Self::resolve_val(base, state, inst, c);
                state.table_set(&t, key, val)?;
                // GC barrier — 与 table_set 的 key_exists 路径一致
                if let Some(tid) = t.data.borrow().gc_header.id() {
                    unsafe { state.gc_mut().barrier_back(tid) };
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// SETTABUP 冷路径: 有元表 / 非 Table / nil-NaN key。
    #[cold]
    fn op_settabup_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b_key = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst);
        let key = unsafe { state.cur_proto().constants.get_unchecked(b_key) }.clone();
        let val = Self::resolve_val(base, state, inst, c);
        let upval_val = if a < state.closure_upvals().borrow().len() {
            let upvals = state.closure_upvals().borrow();
            let uv_ref = upvals[a].borrow();
            match &*uv_ref {
                UpVal::Closed { value } => value.clone(),
                UpVal::Open { stack_index, .. } => {
                    Self::read_stack_state(state, *stack_index as usize).clone()
                }
            }
        } else {
            TValue::Nil(NilKind::Strict)
        };
        // table_set 通过 Rc<RefCell<TableData>> 的内部可变性修改表，
        // 不需要写回 upval_val
        Self::table_set(state, upval_val, key, val, VarSource::Upval(a))?;
        Ok(Next::Continue)
    }

    /// SETTABLE 热路径 (与 [`Self::op_gettable`] 同形): 「无元表 Table + 合法 key」
    /// 直接写并返回 `Ok(true)`; 有元表 / 非 Table / nil-NaN key 返回 `Ok(false)`,
    /// 由 [`Self::op_settable_cold`] 走 `__newindex` / 报错。
    /// 热路径不 clone 操作数 (命中才取表句柄 + 解析值), 慢路径的元方法调用全部移出
    /// 主循环内联体 (savepc 由主循环在调用冷路径前完成)。
    /// 注意: 与 GET* 不同, 本路径**会分配** (table_set 漏斗可能触发 GC, finalizer
    /// 可能 `debug.sethook`), 故分发表在两个分支后都要刷新 `trap` (hook_mask 缓存)。
    #[inline]
    fn op_settable<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = opcodes::getarg_c(inst);
        // perf 快速路径: table 无元表且 key 非 nil/NaN 时直接用 Table::set + GC barrier,
        // 跳过 table_set 包装层 (t.get(&key) 预检查 + 元方法查找 + MAXTAGLOOP 循环)。
        // nil/NaN key 必须走慢速路径以返回 "table index is nil/NaN" 错误 (attrib.lua:438)。
        // 取出表句柄（Rc 计数 +1）：随后的写入漏斗需要 `&mut LuaState`，
        // 不能再持有 `&state.stack` 的借用。
        let fast_t = match Self::read_stack_state(state, a) {
            TValue::Table(t) if !t.has_metatable() => Some(t.clone()),
            _ => None,
        };
        if let Some(t) = fast_t {
            // nil/NaN key 走慢速路径报错 (attrib.lua:438)
            // 用单个 match 一次读取 discriminant, 比两个独立 matches! 更高效
            let key_ref = Self::read_stack_state(state, b);
            let key_ok = match key_ref {
                TValue::Nil(_) => false,
                TValue::Float(f) => !f.is_nan(),
                _ => true,
            };
            if key_ok {
                let key = key_ref.clone();
                let val = Self::resolve_val(base, state, inst, c);
                state.table_set(&t, key, val)?;
                // GC barrier — 与 table_set 的 key_exists 路径一致
                if let Some(tid) = t.data.borrow().gc_header.id() {
                    unsafe { state.gc_mut().barrier_back(tid) };
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// SETTABLE 冷路径: 有元表 / 非 Table / nil-NaN key。
    #[cold]
    fn op_settable_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = opcodes::getarg_c(inst);
        let table_val = Self::read_stack_state(state, a).clone();
        let key = Self::read_stack_state(state, b).clone();
        let val = Self::resolve_val(base, state, inst, c);
        // 慢速路径: 有元表或非 Table 类型
        Self::table_set(
            state,
            table_val,
            key,
            val,
            VarSource::Reg(opcodes::getarg_a(inst) as usize),
        )?;
        Ok(Next::Continue)
    }

    /// SETI 热路径 (与 [`Self::op_gettable`] 同形): 「无元表 Table」直接写整数键并
    /// 返回 `Ok(true)`; 有元表 / 非 Table 返回 `Ok(false)` 交 [`Self::op_seti_cold`]。
    /// 热路径不 clone 表操作数 (命中才取表句柄 + 解析值)。与 SETTABLE 同理, 本路径
    /// 会分配 (可能 GC → finalizer sethook) ⇒ 分发表两个分支后都要刷新 `trap`。
    #[inline]
    fn op_seti<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as LuaInteger;
        let c = opcodes::getarg_c(inst);
        // perf 快速路径: table 无元表时直接用 Table::set + GC barrier, 跳过 table_set 包装层
        // (t.get(&key) 预检查 + 元方法查找 + MAXTAGLOOP 循环)。
        let fast_t = match Self::read_stack_state(state, a) {
            TValue::Table(t) if !t.has_metatable() => Some(t.clone()),
            _ => None,
        };
        if let Some(t) = fast_t {
            let val = Self::resolve_val(base, state, inst, c);
            state.table_set_int(&t, b, val)?;
            if let Some(tid) = t.data.borrow().gc_header.id() {
                unsafe { state.gc_mut().barrier_back(tid) };
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// SETI 冷路径: 有元表 / 非 Table。
    #[cold]
    fn op_seti_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as LuaInteger;
        let c = opcodes::getarg_c(inst);
        let table_val = Self::read_stack_state(state, a).clone();
        let val = Self::resolve_val(base, state, inst, c);
        // 慢速路径: 有元表或非 Table 类型
        Self::table_set(
            state,
            table_val,
            TValue::Integer(b),
            val,
            VarSource::Reg(opcodes::getarg_a(inst) as usize),
        )?;
        Ok(Next::Continue)
    }

    /// SETFIELD 热路径 (与 [`Self::op_gettable`] 同形): 「无元表 Table」直接写字段并
    /// 返回 `Ok(true)`; 有元表 / 非 Table 返回 `Ok(false)` 交
    /// [`Self::op_setfield_cold`]。热路径不 clone 表操作数 / 常量键 (命中才取)。
    /// 与 SETTABLE 同理, 本路径会分配 (可能 GC → finalizer sethook) ⇒ 分发表两个
    /// 分支后都要刷新 `trap`。
    #[inline]
    fn op_setfield<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<bool, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b_key = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst);
        // perf 快速路径: table 无元表时直接用 Table::set + GC barrier
        let fast_t = match Self::read_stack_state(state, a) {
            TValue::Table(t) if !t.has_metatable() => Some(t.clone()),
            _ => None,
        };
        if let Some(t) = fast_t {
            let key = unsafe { state.cur_proto().constants.get_unchecked(b_key) }.clone();
            let val = Self::resolve_val(base, state, inst, c);
            state.table_set(&t, key, val)?;
            if let Some(tid) = t.data.borrow().gc_header.id() {
                unsafe { state.gc_mut().barrier_back(tid) };
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// SETFIELD 冷路径: 有元表 / 非 Table。
    #[cold]
    fn op_setfield_cold<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b_key = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst);
        let key = unsafe { state.cur_proto().constants.get_unchecked(b_key) }.clone();
        let val = Self::resolve_val(base, state, inst, c);
        // 慢速路径: 有元表或非 Table 类型
        let table_val = Self::read_stack_state(state, a).clone();
        Self::table_set(
            state,
            table_val,
            key,
            val,
            VarSource::Reg(opcodes::getarg_a(inst) as usize),
        )?;
        Ok(Next::Continue)
    }

    fn op_newtable<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_vb(inst) as u32;
        let mut c = opcodes::getarg_vc(inst) as u32;
        if opcodes::testarg_k(inst) {
            let extra = opcodes::getarg_ax(state.cur_proto().code[state.pc + 1]);
            c += (extra as u32) * (1u32 << opcodes::SIZE_VC);
        }
        // C 总是 pc++ 跳过 extra argument（无论 k 是否为真）
        state.pc += 1; // skip extra argument
        let hash_size = if b > 0 { 1u32 << (b - 1) } else { 0 };
        let array_size = c as usize;
        state.maybe_collect_gc();
        // TableData 块经 MemState allocator 分配（对应 C 的 luaM_new(L, Table)）
        let table = state.new_table_with_capacity(array_size, hash_size as usize)?;
        state.register_fresh_table(&table)?;
        Self::write_stack_state(state, a, TValue::Table(table));
        state.pc += 1;
        Ok(())
    }

    #[inline]
    fn op_self<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let key = state
            .cur_proto()
            .constants
            .get(opcodes::getarg_c(inst) as usize)
            .cloned()
            .unwrap_or(TValue::Nil(NilKind::Strict));
        // perf 快速路径: 原始读 (命中即返回, 有无元表皆可) 直接用 get_and_metatable,
        // 跳过 table_get 包装层。
        // obj 只需 clone 一次 (写入 a+1), 慢速路径需两次 (obj + obj.clone for table_get)。
        let fast_result: Option<Option<TValue>> = {
            let stack = &state.stack;
            if b < stack.len() {
                let obj = &stack[b];
                if let TValue::Table(t) = obj {
                    let (val, has_mt) = t.get_and_metatable(&key);
                    // perf: 原始读命中 → __index 不参与, 有元表也直接返回 (同 op_getfield)
                    if !has_mt || val.is_some() {
                        Some(val)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(get_result) = fast_result {
            let method = get_result.unwrap_or(TValue::Nil(NilKind::Strict));
            // 先写 R[A+1] (obj), 再写 R[A] (method) — 与 C Lua 顺序一致
            let obj = Self::read_stack_state(state, b).clone();
            Self::write_stack_state(state, a + 1, obj);
            Self::write_stack_state(state, a, method);
            state.pc += 1;
            return Ok(());
        }
        // 慢速路径: 原始读未命中且有元表 / 非 Table 类型
        let obj = Self::read_stack_state(state, b).clone();
        Self::write_stack_state(state, a + 1, obj.clone());
        match Self::table_get_dest(
            state,
            &obj,
            &key,
            VarSource::Reg(opcodes::getarg_b(inst) as usize),
            a,
        )? {
            GetOutcome::Value(result) => {
                Self::write_stack_state(state, a, result);
                state.pc += 1;
                Ok(())
            }
            // LClosure __index 帧已压: 结果由帧返回写入 a (return_base=a),
            // state.pc 已指向元方法帧第 0 条指令 — 冷分发收尾的 reload_istream
            // 会从 state.pc 重载指令流, 直接交还即可 (不得 pc += 1)
            GetOutcome::Pushed => Ok(()),
        }
    }

    // ---- 算术运算 (param-pc: 成功 *pc += 1 跳过 MMBIN, 对应 C 宏内 pc++) ----

    #[inline]
    fn op_addi<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let imm = opcodes::getarg_sc(inst) as LuaInteger;
        let (has_imm_result, result) = {
            let val = Self::read_stack(stack, b);
            match val {
                TValue::Integer(iv) => (true, TValue::Integer(iv.wrapping_add(imm))),
                TValue::Float(fv) => (true, TValue::Float(fv + imm as LuaNumber)),
                _ => (false, TValue::Nil(NilKind::Strict)),
            }
        };
        if has_imm_result {
            Self::write_stack(drop_queue, stack, a, result);
            Ok(Next::Skip) // skip MMBINI
        } else {
            Ok(Next::Continue)
        }
    }

    fn op_addk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_add,
            LuaNumber::algebraic_add
        )
    }

    #[inline]
    fn op_subk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_sub,
            LuaNumber::algebraic_sub
        )
    }

    #[inline]
    fn op_mulk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_mul,
            LuaNumber::algebraic_mul
        )
    }
    #[inline]
    fn op_modk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        // perf: K 常量免 clone — 引用展开
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_bin3!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            modulus,
            VmError::ModuloByZero,
            modulus_float
        )
    }

    #[inline]
    fn op_powk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_float_bin!(drop_queue, stack, a, v1, v2, crate::config::float_pow)
    }

    #[inline]
    fn op_divk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_float_bin!(drop_queue, stack, a, v1, v2, LuaNumber::algebraic_div)
    }

    #[inline]
    fn op_idivk<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        constants: &[TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c_key = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = unsafe { constants.get_unchecked(c_key) };
        arith_bin3!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            idiv,
            VmError::DivisionByZero,
            |lhs, rhs| LuaNumber::algebraic_div(lhs, rhs).floor()
        )
    }

    #[inline]
    fn op_bandk<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c_key = opcodes::getarg_c(inst) as usize;
        let v2 = state
            .cur_proto()
            .constants
            .get(c_key)
            .cloned()
            .unwrap_or(TValue::Nil(NilKind::Strict));
        let v1 = Self::read_stack_state(state, b);
        if let (Some(i1), TValue::Integer(i2)) = (to_integer_ns(&v1, F2IMode::Eq), &v2) {
            Self::write_stack_state(state, a, TValue::Integer(i1 & i2));
            state.pc += 2; // skip MMBINK
        } else {
            state.pc += 1; // fall through to MMBINK
        }
        Ok(())
    }

    #[inline]
    fn op_bork<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c_key = opcodes::getarg_c(inst) as usize;
        let v2 = state
            .cur_proto()
            .constants
            .get(c_key)
            .cloned()
            .unwrap_or(TValue::Nil(NilKind::Strict));
        let v1 = Self::read_stack_state(state, b);
        if let (Some(i1), TValue::Integer(i2)) = (to_integer_ns(&v1, F2IMode::Eq), &v2) {
            Self::write_stack_state(state, a, TValue::Integer(i1 | i2));
            state.pc += 2; // skip MMBINK
        } else {
            state.pc += 1; // fall through to MMBINK
        }
        Ok(())
    }

    #[inline]
    fn op_bxork<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c_key = opcodes::getarg_c(inst) as usize;
        let v2 = state
            .cur_proto()
            .constants
            .get(c_key)
            .cloned()
            .unwrap_or(TValue::Nil(NilKind::Strict));
        let v1 = Self::read_stack_state(state, b);
        if let (Some(i1), TValue::Integer(i2)) = (to_integer_ns(&v1, F2IMode::Eq), &v2) {
            Self::write_stack_state(state, a, TValue::Integer(i1 ^ i2));
            state.pc += 2; // skip MMBINK
        } else {
            state.pc += 1; // fall through to MMBINK
        }
        Ok(())
    }

    #[inline]
    fn op_shli<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // C 使用 GETARG_sC (有符号常量), 与 C 版本一致
        let ic = opcodes::getarg_sc(inst) as LuaInteger;
        let v = Self::read_stack_state(state, b).clone();
        if let Some(ib) = to_integer_ns(&v, F2IMode::Eq) {
            Self::write_stack_state(state, a, TValue::Integer(shiftl(ic, ib)));
            state.pc += 2; // skip MMBINI
        } else {
            state.pc += 1; // fall through to MMBINI
        }
        Ok(())
    }

    #[inline]
    fn op_shri<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // C 使用 GETARG_sC (有符号常量), 与 C 版本一致
        let ic = opcodes::getarg_sc(inst) as LuaInteger;
        let v = Self::read_stack_state(state, b).clone();
        if let Some(ib) = to_integer_ns(&v, F2IMode::Eq) {
            Self::write_stack_state(state, a, TValue::Integer(shiftr(ib, ic)));
            state.pc += 2; // skip MMBINI
        } else {
            state.pc += 1; // fall through to MMBINI
        }
        Ok(())
    }

    #[inline]
    fn op_add<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        // C: op_arith — if both numbers, compute and pc++ (skip MMBIN); else fall through
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_add,
            LuaNumber::algebraic_add
        )
    }

    #[inline]
    fn op_sub<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_sub,
            LuaNumber::algebraic_sub
        )
    }

    #[inline]
    fn op_mul<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_bin2!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            LuaInteger::wrapping_mul,
            LuaNumber::algebraic_mul
        )
    }

    #[inline]
    fn op_mod<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_bin3!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            modulus,
            VmError::ModuloByZero,
            modulus_float
        )
    }

    #[inline]
    fn op_pow<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_float_bin!(drop_queue, stack, a, v1, v2, crate::config::float_pow)
    }

    #[inline]
    fn op_div<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_float_bin!(drop_queue, stack, a, v1, v2, LuaNumber::algebraic_div)
    }

    #[inline]
    fn op_idiv<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> Result<Next, VmError<'a>> {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as usize;
        let v1 = Self::read_stack(stack, b);
        let v2 = Self::read_stack(stack, c);
        arith_bin3!(
            drop_queue,
            stack,
            a,
            v1,
            v2,
            idiv,
            VmError::DivisionByZero,
            |lhs, rhs| LuaNumber::algebraic_div(lhs, rhs).floor()
        )
    }

    #[inline]
    fn op_band<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let v1 = Self::read_stack_state(state, b);
        let v2 = Self::read_stack_state(state, c);
        if let (Some(i1), Some(i2)) = (
            to_integer_ns(&v1, F2IMode::Eq),
            to_integer_ns(&v2, F2IMode::Eq),
        ) {
            Self::write_stack_state(state, a, TValue::Integer(i1 & i2));
            state.pc += 2; // skip MMBIN
        } else {
            state.pc += 1; // fall through to MMBIN
        }
        Ok(())
    }

    #[inline]
    fn op_bor<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let v1 = Self::read_stack_state(state, b);
        let v2 = Self::read_stack_state(state, c);
        if let (Some(i1), Some(i2)) = (
            to_integer_ns(&v1, F2IMode::Eq),
            to_integer_ns(&v2, F2IMode::Eq),
        ) {
            Self::write_stack_state(state, a, TValue::Integer(i1 | i2));
            state.pc += 2; // skip MMBIN
        } else {
            state.pc += 1; // fall through to MMBIN
        }
        Ok(())
    }

    #[inline]
    fn op_bxor<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let v1 = Self::read_stack_state(state, b);
        let v2 = Self::read_stack_state(state, c);
        if let (Some(i1), Some(i2)) = (
            to_integer_ns(&v1, F2IMode::Eq),
            to_integer_ns(&v2, F2IMode::Eq),
        ) {
            Self::write_stack_state(state, a, TValue::Integer(i1 ^ i2));
            state.pc += 2; // skip MMBIN
        } else {
            state.pc += 1; // fall through to MMBIN
        }
        Ok(())
    }

    #[inline]
    fn op_shl<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let v1 = Self::read_stack_state(state, b);
        let v2 = Self::read_stack_state(state, c);
        if let (Some(i1), Some(i2)) = (
            to_integer_ns(&v1, F2IMode::Eq),
            to_integer_ns(&v2, F2IMode::Eq),
        ) {
            Self::write_stack_state(state, a, TValue::Integer(shiftl(i1, i2)));
            state.pc += 2; // skip MMBIN
        } else {
            state.pc += 1; // fall through to MMBIN
        }
        Ok(())
    }

    #[inline]
    fn op_shr<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let c = Self::rc(base, inst);
        let v1 = Self::read_stack_state(state, b);
        let v2 = Self::read_stack_state(state, c);
        if let (Some(i1), Some(i2)) = (
            to_integer_ns(&v1, F2IMode::Eq),
            to_integer_ns(&v2, F2IMode::Eq),
        ) {
            Self::write_stack_state(state, a, TValue::Integer(shiftr(i1, i2)));
            state.pc += 2; // skip MMBIN
        } else {
            state.pc += 1; // fall through to MMBIN
        }
        Ok(())
    }

    fn op_mmbin<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        // C: ra = RA(i), rb = vRB(i), tm = GETARG_C(i), result = RA(pi)
        // C: luaT_trybinTM(L, s2v(ra), rb, result, tm)
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        state.pc = pc - 1; // sync (C savepc): 先同步, varinfo 回扫与元方法/错误都需要当前指令
                           // varinfo_str 需要相对于 base 的寄存器编号，而非绝对栈位置
        let p1 = Self::read_stack_state(state, a);
        let p2 = Self::read_stack_state(state, b);
        let tm_idx = opcodes::getarg_c(inst) as u8;

        if let Some(tm) = TagMethod::from_u8(tm_idx) {
            // result = RA(pi), pi = 前一条指令 (原始算术指令)
            let pi = state.cur_proto().code[pc - 2];
            let result = Self::ra(base, pi);
            // perf: varinfo 由 try_bin_tm 在报错路径惰性计算 (元方法存在时不分配)
            match try_bin_tm(
                state,
                p1.clone(),
                p2.clone(),
                result,
                tm,
                Some(opcodes::getarg_a(inst) as usize),
                Some(opcodes::getarg_b(inst) as usize),
            )? {
                // LClosure 元方法帧已压: 结果由帧返回写入 RA(pi) (return_base=result),
                // state.pc 已指向元方法帧第 0 条; 本指令 (MMBIN) 由帧的
                // return_pc (= 本指令 + 1) 在 poscall 中自然跳过
                TmCall::Pushed => return Ok(Next::ReloadSynced),
                TmCall::Done => {}
            }
        } else {
            state.pc += 1;
        }
        Ok(Next::Continue)
    }

    fn op_mmbini<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        // C: ra = RA(i), imm = GETARG_sB(i), tm = GETARG_C(i), flip = GETARG_k(i)
        // C: result = RA(pi)
        // C: luaT_trybiniTM(L, s2v(ra), imm, flip, result, tm)
        let a = Self::ra(base, inst);
        let imm = opcodes::getarg_b(inst) - 127;
        let p1 = Self::read_stack_state(state, a).clone();
        let flip = opcodes::testarg_k(inst);
        let tm_idx = opcodes::getarg_c(inst) as u8;
        if let Some(tm) = TagMethod::from_u8(tm_idx) {
            let pi = state.cur_proto().code[pc - 2];
            let result = Self::ra(base, pi);
            state.pc = pc - 1; // sync (C savepc): 先同步, varinfo 回扫需要当前指令
                               // perf: varinfo 惰性计算 (报错路径才查)
            match try_bini_tm(
                state,
                p1,
                imm as LuaInteger,
                flip,
                result,
                tm,
                Some(opcodes::getarg_a(inst) as usize),
            )? {
                // LClosure 元方法帧已压 — 见 op_mmbin 注释
                TmCall::Pushed => return Ok(Next::ReloadSynced),
                TmCall::Done => {}
            }
        }
        Ok(Next::Continue)
    }

    fn op_mmbink<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        // C: ra = RA(i), imm = KB(i), tm = GETARG_C(i), flip = GETARG_k(i)
        // C: result = RA(pi)
        // C: luaT_trybinassocTM(L, s2v(ra), imm, flip, result, tm)
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let p1 = Self::read_stack_state(state, a).clone();
        let p2 = unsafe { state.cur_proto().constants.get_unchecked(b) }.clone();
        let flip = opcodes::testarg_k(inst);
        let tm_idx = opcodes::getarg_c(inst) as u8;
        if let Some(tm) = TagMethod::from_u8(tm_idx) {
            let pi = state.cur_proto().code[pc - 2];
            let result = Self::ra(base, pi);
            state.pc = pc - 1; // sync (C savepc): 先同步, varinfo 回扫需要当前指令
                               // perf: varinfo 惰性计算 (报错路径才查)
            match try_bin_assoc_tm(
                state,
                p1,
                p2,
                flip,
                result,
                tm,
                Some(opcodes::getarg_a(inst) as usize),
                None,
            )? {
                // LClosure 元方法帧已压 — 见 op_mmbin 注释
                TmCall::Pushed => return Ok(Next::ReloadSynced),
                TmCall::Done => {}
            }
        }
        Ok(Next::Continue)
    }

    #[inline]
    fn op_unm<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        // C: ra = RA(i), rb = vRB(i)
        // C: if integer: setivalue(s2v(ra), -ib)
        // C: if float: setfltvalue(s2v(ra), -nb)
        // C: else: luaT_trybinTM(L, rb, rb, ra, TM_UNM)
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // 快速路径：number 直接取负，借用 state.stack 避免 TValue clone
        // （原实现对 read_stack 结果直接 .clone()，每次取负产生 1 次 TValue clone+drop）
        let result = {
            let v = Self::read_stack_state(state, b);
            match v {
                TValue::Integer(i) => Some(TValue::Integer(i.wrapping_neg())),
                TValue::Float(f) => Some(TValue::Float(-f)),
                _ => None,
            }
        };
        if let Some(r) = result {
            Self::write_stack_state(state, a, r);
        } else {
            // cold path：非 number，需调用 __unm 元方法（需 &mut state，必须 clone）
            let v = Self::read_stack_state(state, b).clone();
            // perf: varinfo 惰性计算 (报错路径才查)
            match try_bin_tm(
                state,
                v.clone(),
                v.clone(),
                a,
                TagMethod::Unm,
                Some(opcodes::getarg_b(inst) as usize),
                Some(opcodes::getarg_b(inst) as usize),
            )? {
                // LClosure 元方法帧已压: 结果由帧返回写入 a, state.pc 已指向
                // 元方法帧第 0 条 — 冷分发收尾 reload_istream 会重载指令流,
                // 直接交还即可 (不得 pc += 1)
                TmCall::Pushed => return Ok(()),
                TmCall::Done => {}
            }
        }
        state.pc += 1;
        Ok(())
    }

    #[inline]
    fn op_bnot<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        // C: ra = RA(i), rb = vRB(i)
        // C: if tointegerns(rb, &ib): setivalue(s2v(ra), ~ib)
        // C: else: luaT_trybinTM(L, rb, rb, ra, TM_BNOT)
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // 快速路径：可转整数时直接取反，借用 state.stack 避免 TValue clone
        let result = {
            let v = Self::read_stack_state(state, b);
            to_integer_ns(v, F2IMode::Eq).map(|i| TValue::Integer(!i))
        };
        if let Some(r) = result {
            Self::write_stack_state(state, a, r);
        } else {
            // cold path：非整数，需调用 __bnot 元方法（需 &mut state，必须 clone）
            let v = Self::read_stack_state(state, b).clone();
            // result = ra (与 C 一致)
            // perf: varinfo 惰性计算 (报错路径才查)
            match try_bin_tm(
                state,
                v.clone(),
                v.clone(),
                a,
                TagMethod::BNot,
                Some(opcodes::getarg_b(inst) as usize),
                Some(opcodes::getarg_b(inst) as usize),
            )? {
                // LClosure 元方法帧已压 — 见 op_unm 注释 (不得 pc += 1)
                TmCall::Pushed => return Ok(()),
                TmCall::Done => {}
            }
        }
        state.pc += 1;
        Ok(())
    }

    #[inline]
    fn op_not<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
    ) -> () {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let v = Self::read_stack(stack, b);
        let result = TValue::Boolean(is_false(v));
        Self::write_stack(drop_queue, stack, a, result);
    }

    #[inline]
    fn op_len<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        // C: StkId ra = RA(i); Protect(luaV_objlen(L, ra, vRB(i)));
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        let v = Self::read_stack_state(state, b).clone();
        let info = varinfo_str_state(state, opcodes::getarg_b(inst) as usize);
        obj_len(state, a, &v, &info)?;
        state.pc += 1;
        Ok(())
    }

    fn op_concat<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        // C: StkId ra = RA(i); int n = GETARG_B(i);
        //     L->top.p = ra + n; ProtectNT(luaV_concat(L, n));
        let a = Self::ra(base, inst);
        let n = opcodes::getarg_b(inst) as usize;
        // 对应 C 的 L->top.p = ra + n —— 只把 live top 提到操作数末尾。
        // 不能用 push_value 补 Nil: 那会写进 stack[top] (= ra), 覆写前面的
        // LOADK/GETTABUP 刚写入的寄存器 (collectgarbage 调用后 top < ra 的实证)。
        let need = a + n;
        if need > state.stack.len() {
            state.grow_stack_or_throw(need - state.stack.len());
        }
        state.top = need;
        // 用 split_off 替代 to_vec+truncate:移动尾部到独立 Vec,避免每个 TValue 的 Rc::clone (atomic inc)
        // (perf: op_concat 是热路径,to_vec 的 clone 占显著开销;split_off 是 O(剩余长度) 的 memcpy,零 clone)
        let mut saved_tail: Vec<TValue> =
            crate::state::take_slots(&mut state.stack[..], a + n, state.top);
        state.top -= saved_tail.len();

        // split_off 会把 [at,..) 移出 (源槽位成为 moved-out, 不可再被 drop-check 读)
        state.pad_frame_scratch();

        // 尝试直接拼接 (对应 C 的 luaV_concat)
        // concat_stack 在栈上操作，失败时返回 ConcatError
        // 注意: 即使返回 Err, vals 也可能已被部分拼接 (栈顶的 string 序列),
        // 必须保留 vals 以便写回 state.stack
        let concat_result = {
            // split_off 移动操作数到独立 Vec,避免 to_vec 的 clone
            let mut vals: Vec<TValue> =
                crate::state::take_slots(&mut state.stack[..], a, state.top);
            state.top -= vals.len();
            // split_off 会把 [at,..) 移出 (源槽位成为 moved-out, 不可再被 drop-check 读)
            state.reset_scratch();
            state.pad_frame_scratch();
            let top = vals.len();
            match concat_stack(state.alloc_slot(), &state.string_table, &mut vals, top, n) {
                Ok(()) => Ok(vals),
                Err(e) => Err((e, vals)),
            }
        };

        match concat_result {
            Ok(mut vals) => {
                // 拼接成功: concat_stack 保证 vals 长度为 1
                let result = vals
                    .pop()
                    .unwrap_or_else(|| state.string_table.intern_value(""));
                // state.stack 已被 split_off(a) 截断到 a,无需再 truncate
                state.push_value(result);
                // saved_tail 必须写回**原位置** `a + n`（C 从不移动帧内其它寄存器 ——
                // 它只是把 `L->top` 提到 ra+n 让元方法帧在其上临时使用）。原先用
                // push_value 紧跟结果写回（= a+1），把帧内更高编号的寄存器整体下移
                // n-1 格，实测 coroutine.lua 的 `a..b..c..a`（__concat yield）随后读到 nil。
                let tail_pos = a + n;
                for (i, val) in saved_tail.drain(..).enumerate() {
                    Self::write_stack_state(state, tail_pos + i, val);
                }
                // 关键: live 边界只到拼接结果 (对应 C 的 L->top.p = ra + 1)。
                // 不能设为 stack.len() — a+n 之上的槽位是"死寄存器"，Vec 表示必须保留
                // 其值（上面 append 回 saved_tail），但 top 必须只标记 live 区域，
                // 否则后续 vararg 函数调用 (VARARGPREP: totalargs = top - base) 或
                // B==0 调用会把死寄存器当成实参。
                // (CI skynet e2e 实证: 拼接后紧跟的 vararg 调用把上一轮 dispatch 的
                //  session/source/cmd 混进 `...`)
                state.top = a + 1;
            }
            Err((_, mut vals)) => {
                // 拼接失败: 尝试 __concat 元方法
                // 先把 concat_stack 部分拼接的结果写回 state.stack
                // (否则会对已被拼接的 string 重复调用 __concat，报 "attempt to concatenate a string value")
                // state.stack 已被 split_off(a) 截断到 a,直接 append 即可
                for ele in vals.drain(..) {
                    state.push_value(ele);
                }
                // C: luaT_tryconcatTM(L) — p1 = top-2, p2 = top-1, res = p1
                // 循环处理，每次处理 2 个值
                loop {
                    let top = state.top;
                    if top < a + 2 {
                        break;
                    }
                    let p1 = state.stack[top - 2].clone();
                    let p2 = state.stack[top - 1].clone(); // try_concat_tm 将结果写入 res (top-2)
                    try_concat_tm(state, &p1, &p2, top - 2)?;
                    // 移除 top-1
                    state.truncate_live(top - 1);
                    // 尝试再次直接拼接剩余值
                    let remaining = state.top - a;
                    if remaining <= 1 {
                        break;
                    }
                    // split_off 移动 [a..] 到独立 Vec,避免 to_vec 的 clone
                    let mut vals: Vec<TValue> =
                        crate::state::take_slots(&mut state.stack[..], a, state.top);
                    state.top -= vals.len();
                    // split_off 会把 [at,..) 移出 (源槽位成为 moved-out, 不可再被 drop-check 读)
                    state.reset_scratch();
                    state.pad_frame_scratch();
                    let top = vals.len();
                    match concat_stack(
                        state.alloc_slot(),
                        &state.string_table,
                        &mut vals,
                        top,
                        remaining,
                    ) {
                        Ok(()) => {
                            // concat_stack 后 vals 长度为 1,append 即可
                            for val in vals.drain(..) {
                                state.push_value(val);
                            }
                            break;
                        }
                        Err(crate::tm::TagMethodError::ConcatError { .. }) => {
                            // concat_stack 可能已拼接栈顶的 string 序列(在 vals 中),
                            // 必须写回 state.stack 以反映已拼接的结果,
                            // 否则下次循环会错误地对两个 string 调用 __concat
                            for val in vals.drain(..) {
                                state.push_value(val);
                            }
                            continue;
                        }
                    }
                }
                // 结果在 stack[a]
                // 清除剩余槽位，恢复 saved_tail
                while state.top > a + 1 {
                    state.pop_slot();
                }
                // 同成功路径: saved_tail 写回原位置 a + n (不动帧内其它寄存器)
                let tail_pos = a + n;
                for (i, val) in saved_tail.drain(..).enumerate() {
                    Self::write_stack_state(state, tail_pos + i, val);
                }
                // live 边界只到拼接结果 (对应 C 的 L->top.p = ra + 1)
                state.top = a + 1;
            }
        }
        // 对应 C 的 luaC_checkGC(L)（在 luaV_concat 结束时调用）
        // 字符串不注册到 GC metas，metas_len 无法反映拼接产生的分配压力，
        // 因此用计数器限制：每 N 次 op_concat 触发一次 GC，清理弱引用表等。
        state.concat_gc_check();
        state.pc += 1;
        Ok(())
    }

    fn op_close<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        crate::func::close(state, a, 0, 1)?;
        state.pc += 1;
        Ok(())
    }

    fn op_tbc<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        crate::func::new_tbc_upval(state, a)?;
        state.pc += 1;
        Ok(())
    }

    #[inline(always)]
    fn op_jmp<'a>(inst: Instruction, pc: usize) -> Next {
        let sj = opcodes::getarg_sj(inst);
        // pc 已 = cur+1 (对应 C fetch 后的 pc), 目标 = cur+1+sj == *pc + sj
        let target = ((pc as i32) + sj) as usize;
        Next::Jump(target)
    }

    // ---- 比较运算 ----

    #[inline]
    fn op_eq<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        // C: StkId ra = RA(i); TValue *rb = vRB(i);
        //     Protect(cond = luaV_equalobj(L, s2v(ra), rb));
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // 快速路径：number/string/同对象比较不 clone，仅 table/userdata metamethod 路径 clone。
        // 原 op_eq 对 read_stack 结果直接 .clone()，每次比较产生 2 次 TValue clone+drop
        // （perf 中 TValue clone 7.79% + drop glue 13.48% 的重要来源）。
        let fast: Option<bool> = {
            let v1 = Self::read_stack_state(state, a);
            let v2 = Self::read_stack_state(state, b);
            if v1.is_number() && v2.is_number() {
                Some(raw_equal(v1, v2))
            } else if std::mem::discriminant(v1) == std::mem::discriminant(v2) {
                if raw_equal(v1, v2) {
                    Some(true)
                } else {
                    None // 需元方法（仅 table/userdata）
                }
            } else if matches!(
                (v1, v2),
                (
                    TValue::LongStr(_) | TValue::ShortStr(_),
                    TValue::LongStr(_) | TValue::ShortStr(_)
                )
            ) {
                // 短 vs 长变体不同仍可按内容相等（外部字符串可短）——
                // 对应 C luaV_equalobj 的混合变体分支 → luaS_eqstr
                Some(raw_equal(v1, v2))
            } else {
                Some(false)
            }
        };
        match fast {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Ok(Next::Jump(target))
            }
            None => Ok(Next::Continue),
        }
    }

    #[inline]
    fn op_lt<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_order(L, l_lti, LTnum, lessthanothers)
        // lessthanothers: if (string) strcmp; else luaT_callorderTM(L, l, r, TM_LT)
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // 快速路径不 clone；仅非 number/string 路径 clone 调用 __lt
        let fast: Option<bool> = {
            let v1 = Self::read_stack_state(state, a);
            let v2 = Self::read_stack_state(state, b);
            if v1.is_number() && v2.is_number() {
                Some(crate::vm::lt_num(v1, v2))
            } else if let (
                s1 @ (TValue::LongStr(_) | TValue::ShortStr(_)),
                s2 @ (TValue::LongStr(_) | TValue::ShortStr(_)),
            ) = (v1, v2)
            {
                Some(crate::vm::strcmp(s1, s2) == std::cmp::Ordering::Less)
            } else {
                None
            }
        };
        match fast {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[inline]
    fn op_le<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_order(L, l_lei, LEnum, lessequalothers)
        // lessequalothers: if (string) strcmp; else luaT_callorderTM(L, l, r, TM_LE)
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);
        // 快速路径不 clone；仅非 number/string 路径 clone 调用 __le
        let fast: Option<bool> = {
            let v1 = Self::read_stack_state(state, a);
            let v2 = Self::read_stack_state(state, b);
            if v1.is_number() && v2.is_number() {
                Some(crate::vm::le_num(v1, v2))
            } else if let (
                s1 @ (TValue::LongStr(_) | TValue::ShortStr(_)),
                s2 @ (TValue::LongStr(_) | TValue::ShortStr(_)),
            ) = (v1, v2)
            {
                Some(crate::vm::strcmp(s1, s2) != std::cmp::Ordering::Greater)
            } else {
                None
            }
        };
        match fast {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[inline]
    fn op_eqk<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        let a = Self::ra(base, inst);
        let b_key = opcodes::getarg_b(inst) as usize;
        let v1 = Self::read_stack_state(state, a);
        let v2 = unsafe { state.cur_proto().constants.get_unchecked(b_key) };
        let cond = raw_equal(v1, v2);
        let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
        Next::Jump(target)
    }

    #[inline]
    fn op_eqi<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        let a = Self::ra(base, inst);
        // EQI 是 IABC 模式,使用 sB 参数 (有符号 B, 8 位)
        // 对应 C: int im = GETARG_sB(i);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        let v = Self::read_stack_state(state, a);
        let cond = match v {
            TValue::Integer(i) => *i == im,
            TValue::Float(f) => (*f - im as LuaNumber).abs() < LuaNumber::EPSILON,
            _ => false,
        };
        let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
        Next::Jump(target)
    }

    #[inline]
    fn op_lti<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_orderI(L, l_lti, luai_numlt, 0, TM_LT)
        // flip = 0, event = LT → __lt(a, im)
        // C 字段 (isfloat): 原常量是否为浮点数（如 5.0）
        let a = Self::ra(base, inst);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        // 快速路径：number 直接比较，借用 state.stack 避免 TValue clone
        let cond = {
            let v = Self::read_stack_state(state, a);
            match v {
                TValue::Integer(i) => Some(*i < im),
                TValue::Float(f) => Some(*f < (im as LuaNumber)),
                _ => None,
            }
        };
        match cond {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[inline]
    fn op_lei<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_orderI(L, l_lei, luai_numle, 0, TM_LE)
        // flip = 0, event = LE → __le(a, im)
        let a = Self::ra(base, inst);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        let cond = {
            let v = Self::read_stack_state(state, a);
            match v {
                TValue::Integer(i) => Some(*i <= im),
                TValue::Float(f) => Some(*f <= (im as LuaNumber)),
                _ => None,
            }
        };
        match cond {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[inline]
    fn op_gti<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_orderI(L, l_gti, luai_numgt, 1, TM_LT)
        // flip = 1, event = LT → __lt(im, a)  (a > im 等价于 im < a)
        let a = Self::ra(base, inst);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        let cond = {
            let v = Self::read_stack_state(state, a);
            match v {
                TValue::Integer(i) => Some(*i > im),
                TValue::Float(f) => Some(*f > (im as LuaNumber)),
                _ => None,
            }
        };
        match cond {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[inline]
    fn op_gei<'a>(base: usize, state: &mut LuaState<'a>, inst: Instruction, pc: usize) -> Next {
        // C: op_orderI(L, l_gei, luai_numge, 1, TM_LE)
        // flip = 1, event = LE → __le(im, a)  (a >= im 等价于 im <= a)
        let a = Self::ra(base, inst);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        let cond = {
            let v = Self::read_stack_state(state, a);
            match v {
                TValue::Integer(i) => Some(*i >= im),
                TValue::Float(f) => Some(*f >= (im as LuaNumber)),
                _ => None,
            }
        };
        match cond {
            Some(cond) => {
                let target = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
                Next::Jump(target)
            }
            None => Next::Continue,
        }
    }

    #[cold]
    #[inline]
    fn equal_jump_cold<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);

        // cold path：clone 后调用 __eq 元方法
        let v1 = Self::read_stack_state(state, a).clone();
        let v2 = Self::read_stack_state(state, b).clone();
        state.pc = pc - 1; // sync (C savepc): 元方法/错误需要当前指令
        let cond = equal_obj(state, &v1, &v2)?;
        let pc = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
        Ok(Next::Jump(pc))
    }

    #[cold]
    #[inline]
    fn order_jump_cold<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
        tm: TagMethod,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = Self::rb(base, inst);

        state.pc = pc - 1; // sync (C savepc): 元方法/错误需要当前指令
        let v1 = Self::read_stack_state(state, a).clone();
        let v2 = Self::read_stack_state(state, b).clone();
        let cond = call_order_tm(state, &v1, &v2, tm)?;
        let pc = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
        Ok(Next::Jump(pc))
    }

    #[cold]
    #[inline]
    fn order_int_jump_cold<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
        flip: bool,
        tm: TagMethod,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let im = opcodes::getarg_sb(inst) as LuaInteger;
        let isfloat = opcodes::getarg_c(inst) != 0;

        state.pc = pc - 1; // sync (C savepc): 元方法/错误需要当前指令
        let v = Self::read_stack_state(state, a).clone();
        let cond = call_orderi_tm(state, &v, im, flip, isfloat, tm)?;
        let pc = Self::do_conditional_jump_state(state, inst, cond, pc - 1);
        Ok(Next::Jump(pc))
    }

    #[inline]
    fn op_test<'a>(
        stack: &mut [TValue<'a>],
        code: &[Instruction],
        inst: Instruction,
        pc: usize,
    ) -> Next {
        let a = opcodes::getarg_a(inst) as usize;
        let v = Self::read_stack(stack, a);
        let cond = !is_false(v);
        Next::Jump(Self::do_conditional_jump(code, inst, cond, pc - 1))
    }

    #[inline]
    fn op_testset<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        code: &[Instruction],
        inst: Instruction,
        pc: usize,
    ) -> Next {
        let a = opcodes::getarg_a(inst) as usize;
        let b = opcodes::getarg_b(inst) as usize;
        let v = Self::read_stack(stack, b);
        let cond = !is_false(v);
        let expected = opcodes::testarg_k(inst);
        let cur = pc - 1; // 当前 TESTSET 指令索引
        let new_pc = if cond == expected {
            // 对应 C: setobj2s(L, ra, rb); donextjump(ci);
            Self::write_stack(drop_queue, stack, a, v.clone());
            Self::do_conditional_jump(code, inst, cond, cur)
        } else {
            // 对应 C: pc++ (跳过 JMP) — TESTSET 和 JMP 共 2 条, pc 已 = cur+1
            pc + 1
        };
        Next::Jump(new_pc)
    }
    /// 窄 superblock 第二阶段: 字段值 (pure BuiltinFn) 已写入 a2 后, 探测紧随的
    /// 实参装载+调用连缀并在本 handler 内执行。命中省 2-3 次完整 dispatch
    /// (fetch + prefix hook 测 + match + 返回簿记) — wave5 实测每次调用
    /// ~14ns 包络差的主体。两种形态:
    /// A. `MOVE a2+1 src; CALL a2 2 2` (math.sin(i) 直传参) → 省 2;
    /// B. `MODK a2+1 b c; MMBINK; CALL a2 2 2` (math.sqrt(i%1000) 带表达式
    ///    实参; b/c 均 Integer 且除数非零时 MODK 必成功跳 MMBINK, 其余落回
    ///    原路径) → 省 3。
    /// mv_idx = 形态首指令索引; 返回省掉的指令数 (0 = 原样执行)。前提逐项与
    /// op_call 快速探测一致: 任一 hook 位开启放弃 (#147 行号/计数语义),
    /// 函数 pure, CALL 固定 B=2/C=2 非 k 形态。出错 sync state.pc = CALL 索引
    /// (traceback 行号 = 原 CALL 行, cold 路径补推 CallInfoEntry)。
    fn fuse_pure_call<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        a2: usize,
        bf: crate::objects::BuiltinFn,
        mv_idx: usize,
    ) -> Result<usize, VmError<'a>> {
        if state.hook_mask != 0 || !bf.is_pure() {
            return Ok(0);
        }
        let (i0, i1) = {
            let code = &*state.cur_proto().code;
            if mv_idx + 1 >= code.len() {
                return Ok(0);
            }
            (code[mv_idx], code[mv_idx + 1])
        };
        // CALL 检查提取共用: 形态 A 在 i1, 形态 B 在 i2
        let call_ok = |ic: Instruction| -> bool {
            opcodes::get_opcode(ic) == OpCode::CALL
                && opcodes::getarg_a(ic) as usize + base == a2
                && opcodes::getarg_b(ic) == 2
                && opcodes::getarg_c(ic) == 2
                && !opcodes::testarg_k(ic)
        };
        // 形态 A: MOVE + CALL
        if opcodes::get_opcode(i0) == OpCode::MOVE
            && opcodes::getarg_a(i0) as usize + base == a2 + 1
            && call_ok(i1)
        {
            // 参数装载: 复用 op_move (恒 Ok; 越界走其 grow 分支, 与原指令逐位相同)
            #[cfg(feature = "fast_unsafe")]
            let stack = unsafe {
                std::slice::from_raw_parts_mut(state.stack.as_mut_ptr().add(base), state.top - base)
            };
            #[cfg(not(feature = "fast_unsafe"))]
            let stack = &mut state.stack[base..state.top];
            Self::op_move(&mut state.drop_queue, stack, i0);
            state.top = a2 + 2;
            state.pc = mv_idx + 1; // CALL 索引 (C savepc 同形)
            Self::call_pure_builtin(state, a2, 2, 2, bf)?;
            return Ok(2);
        }
        // 形态 B: MODK + MMBINK + CALL (双 Integer 参、除数非零才融)
        if opcodes::get_opcode(i0) == OpCode::MODK
            && opcodes::get_opcode(i1) == OpCode::MMBINK
            && opcodes::getarg_a(i0) as usize + base == a2 + 1
        {
            let code = &*state.cur_proto().code;
            let i2 = if mv_idx + 2 < code.len() {
                code[mv_idx + 2]
            } else {
                return Ok(0);
            };
            if !call_ok(i2) {
                return Ok(0);
            }
            let b_src = opcodes::getarg_b(i0) as usize + base;
            let k_idx = opcodes::getarg_c(i0) as usize;
            let arg = match (
                state.stack.get(b_src),
                state.cur_proto().constants.get(k_idx),
            ) {
                (Some(TValue::Integer(v1)), Some(TValue::Integer(v2))) => {
                    modulus(*v1, *v2).ok().map(|r| TValue::Integer(r))
                }
                _ => None,
            };
            if let Some(v) = arg {
                Self::write_stack_state(state, a2 + 1, v);
                state.top = a2 + 2;
                state.pc = mv_idx + 2; // CALL 索引
                Self::call_pure_builtin(state, a2, 2, 2, bf)?;
                return Ok(3);
            }
        }
        Ok(0)
    }

    fn try_fuse_getfield<'a>(
        state: &LuaState<'a>,
        table_slot: usize,
        t: &Table<'a>,
        cur: usize,
    ) -> Option<TValue<'a>> {
        // hook 前提: line hook (4) / count hook (8) 启用时放弃融合 — 融合跳过
        // GETFIELD 的指令级 hook 事件 (行号变化 / 计数递减), 语义要求每条
        // 指令都被 traceexec 观察。
        if state.hook_mask & (4 | 8) != 0 {
            return None;
        }
        // 下一条指令 (C 形状 pc 寄存器化: state.pc 已不实时, 用 cur 定位)
        let next_pc = cur + 1;
        let code = &*state.cur_proto().code;
        if next_pc >= code.len() {
            return None;
        }
        let next = code[next_pc];
        if opcodes::get_opcode(next) != OpCode::GETFIELD {
            return None;
        }
        // GETFIELD A' B C': B' 必须读刚写的表槽
        if opcodes::getarg_b(next) as usize + state.base != table_slot {
            return None;
        }
        let a2 = state.base + opcodes::getarg_a(next) as usize;
        // GETFIELD 目标槽必须与表槽相同 — 融合路径由调用方"后写覆盖"保证语义;
        // 否则下一条 GETFIELD 的写序与融合值写序可能交错, 保守放弃。
        if a2 != table_slot {
            return None;
        }
        let c_key = opcodes::getarg_c(next) as usize;
        let key = state.cur_proto().constants.get(c_key)?;
        #[cfg(feature = "fast_unsafe")]
        {
            match t.find_str_ref(key) {
                Some(TValue::BuiltinFn(bf)) => Some(TValue::BuiltinFn(*bf)),
                Some(v @ (TValue::Float(_) | TValue::Integer(_))) => {
                    let copy = unsafe { std::ptr::read(v) };
                    Some(copy)
                }
                _ => None, // Table/其他: 交还原 GETFIELD (clone 语义/元表检查)
            }
        }
        #[cfg(not(feature = "fast_unsafe"))]
        {
            match t.find_str_ref(key) {
                Some(TValue::BuiltinFn(bf)) => Some(TValue::BuiltinFn(bf)),
                Some(v @ (TValue::Float(_) | TValue::Integer(_))) => Some(v),
                _ => None, // Table/其他: 交还原 GETFIELD (clone 语义/元表检查)
            }
        }
    }

    // ---- 调用 / 返回 ----

    fn op_call<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<CallOutcome, VmError<'a>> {
        let a = Self::ra(base, inst);
        let b = opcodes::getarg_b(inst) as usize;
        let c = opcodes::getarg_c(inst) as i32;
        // 对应 C 的 OP_CALL: if (b != 0) L->top.p = ra + b
        // 设置栈顶为函数+参数末尾，用于 GC 栈遍历和栈空间检查
        if b != 0 {
            state.top = a + b;
        }
        state.pc = pc - 1;

        // perf: LClosure 快速路径 — 避免 TValue clone (Rc incq + discriminant match)
        // LClosure 是最常见的调用对象, 且不经过 __call 元方法循环。
        // 直接从栈提取 Rc::clone(closure), 跳过 TValue::clone 的 discriminant match +
        // Rc incq + 构造新 TValue 开销。慢路径 (Table/__call/BuiltinFn 等) 仍走原逻辑。
        //
        // perf: pure BuiltinFn 快速路径 — 在 LClosure 探测同一处栈读取中检查
        // BuiltinFn(pure)。math.sin 等纯函数调用是浮点热循环的主体, 提前到此可省去
        // 慢路径的第二次栈读 + TValue clone + __call 循环匹配 + match func_val 分发,
        // 剩余仅: is_pure 位测试 + hook_mask 检查 + 函数指针调用。
        // (成功时不维护 CallInfoEntry; 错误时慢路径补推; hook 启用时回退慢路径)
        // perf: 单次栈读分发 — LClosure 走快速路径 (Rc::clone 后帧建立),
        // pure BuiltinFn 走零簿记快速路径 (BuiltinFn 是 Copy, 提取后立即释放
        // 栈借用再调用, 避免可变借用冲突), 其余走 op_call_generic 慢路径。
        // pure 路径成功时: 无 CallInfoEntry push/pop、无 name_str() strlen、
        // 无 TValue clone — 与 C precallC 开销同级; 错误时补推 entry,
        // traceback / debug.getinfo 语义不变。
        // perf: 单次栈读三分支探测 — LClosure / pure BuiltinFn / 其余。
        // 两次独立 read_stack (LClosure 探测 + pure 探测) 各有一次栈访问 + match;
        // 合并为一次读: LClosure → Rc::clone 走帧建立; pure BuiltinFn → Copy 提取
        // 走零簿记调用; 其他 → 慢路径。BuiltinFn 分支不 clone TValue (16B Copy)。
        let func_at_a = Self::read_stack_state(state, a);
        match func_at_a {
            TValue::LClosure(closure) => {
                let closure = closure.clone();
                Self::op_call_lclosure(state, a, b, c, closure).map(|known| match known {
                    Some((ceiling, vararg)) => CallOutcome::InPlace(ceiling, vararg),
                    None => CallOutcome::Reload,
                })
            }
            TValue::BuiltinFn(bf) if state.hook_mask & 3 == 0 && bf.is_pure() => {
                let bf = *bf; // Copy — 借用结束
                Self::call_pure_builtin(state, a, b, c, bf).map(|_| CallOutcome::Fast)
            }
            _ => Self::op_call_generic(state, a, b, c).map(|_| CallOutcome::Reload),
        }
    }

    /// op_call 的 pure BuiltinFn 调用体 — 从单次栈读探测进入。
    ///
    /// perf: 薄中转设计 — nargs/nresults 计算与 `call rax` 留在本函数
    /// (#[inline] 让 LLVM 将其折叠进 op_call 内联体), 两个 Err 分支的
    /// CallInfoEntry 补推 (大体积: name_str + 结构体构造) 提取到 #[cold]
    /// 恢复函数。相比整函数 #[inline] (体积 +7%, CI 已证无益), 这里错误
    /// 路径体积被剥离, 内联膨胀仅剩 ~15 条指令的成功路径。
    #[inline]
    fn call_pure_builtin<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        b: usize,
        c: i32,
        bf: crate::objects::BuiltinFn,
    ) -> Result<(), VmError<'a>> {
        let nargs = if b == 0 {
            state.mret_payload_end(a).saturating_sub(a + 1)
        } else {
            b.saturating_sub(1)
        };
        let nresults = if c == 0 { -1 } else { c - 1 };
        // 对应 C 的 `L->top.p = ra + b`: C 函数从实参末尾开始压栈 (`lua_gettop` 也按它算)。
        // 本实现 live top 在指令边界被抬到帧上界, 必须在调用前压回精确的实参末尾。
        state.top = a + 1 + nargs;
        match (bf.call_target())(state, a, nargs, nresults) {
            Ok(()) => {
                // 记录产出末尾 (C 的 `L->top = res + nres`): 紧跟的 OP_CALL b==0 /
                // OP_SETLIST c==0 按它取个数。内建函数自己只 push 结果 (不写 mret_end),
                // 漏记时 MULTRET 产出的多返回值对调用者不可见 —— 实测
                // `select("#", coroutine.running())` 得到 0 个实参 (CI all.lua 的
                // strings.lua:176 `string.format("%p", coroutine.running())` 即此)。
                state.set_mret_end(state.top);
                // perf: 不写 state.pc — 主循环 CALL Fast 臂保持循环局部 pc 有效,
                // 不回载 pc = state.pc。state.pc 在纯调用后停留在 CALL 指令索引
                // (call_pure_builtin 前主循环已 state.pc = pc - 1)。这与所有
                // deleted/param handler 的既有不变量一致: state.pc 仅在 flow/
                // error/hook 同步点被消费, 且每个消费点先重写它 (#134/#147)。
                // 省一次对 1300B 结构体字段的 load+add+store 内存往返。
                //
                // 调用收尾: live top 被压成实参末尾、结果落位后只到结果末尾, 抬回指令
                // 边界上界 (见 LuaState::sync_live_top)。调用点 = 本函数 (CALL 的 pure
                // 快路径 + GETTABUP/GETFIELD 的融合调用形态)。这里抬升是安全的: pure
                // 契约保证不回调 Lua / 不 yield ⇒ 不会有嵌套 VM 改动 lua_frame_ceiling
                // (不纯的 C 调用走 op_call_generic 臂, 那里必须在 reload_istream 之后
                // 再抬 —— 嵌套帧的上界是陈旧的)。
                state.sync_live_top();
                Ok(())
            }
            Err(VmError::Yield(values)) => Err(Self::pure_builtin_yielded(state, a, bf, values)),
            Err(e) => Err(Self::pure_builtin_errored(state, a, bf, e)),
        }
    }

    /// pure BuiltinFn 防御路径 — 被误标 pure 的函数 yield。
    /// 补推 CallInfoEntry 后按 impure 慢路径语义传播 yield
    /// (call_info 保留供 resume 使用, 对应 op_call_generic 的 is_yield 分支:
    /// 不 pop、不截断)。
    #[cold]
    #[inline(never)]
    fn pure_builtin_yielded<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        bf: crate::objects::BuiltinFn,
        values: Vec<TValue<'a>>,
    ) -> VmError<'a> {
        state.call_info.push(crate::state::CallInfoEntry::full(
            true,
            None,
            a + 1,
            a,
            state.pc,
            Some(bf.name_str()),
            "function",
            state.proto_flag,
            state.nextraargs,
        ));
        VmError::Yield(values)
    }

    /// pure BuiltinFn 错误路径 — 补推 CallInfoEntry 供 traceback / debug.getinfo。
    #[cold]
    #[inline(never)]
    fn pure_builtin_errored<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        bf: crate::objects::BuiltinFn,
        e: VmError<'a>,
    ) -> VmError<'a> {
        state.call_info.push(crate::state::CallInfoEntry::full(
            true,
            None,
            a + 1,
            a,
            state.pc,
            Some(bf.name_str()),
            "function",
            state.proto_flag,
            state.nextraargs,
        ));
        e
    }

    /// 元方法直调压帧 — 对应 C 的 `luaT_callTMres` + `luaD_callnoyield`, 但被调者为
    /// **非变参 Lua 闭包**时不再走 `state.pcall` 嵌套解释器, 而是像 op_call 一样在
    /// VM 内直接压帧: 帧的 `return_base = res`(结果寄存器)、`return_pc = 被中断
    /// 指令 + 1`(跳过 OP_MMBIN/MMBIN*/GET*/SELF 等), 由标准 poscall (op_return*)
    /// 自然完成 continuation —— 帧本身就是 continuation 状态, 无需 PcallProtection。
    ///
    /// 语义对齐旧 call_tm_res 路径:
    /// - CallInfo Meta 条目照旧在调用前压栈 (debug.getinfo/error 层级);
    /// - yield 穿过元方法: Err(VmError::Yield) 沿同一解释器自然上抛, 帧保留,
    ///   resume 后元方法体继续 → 返回时标准弹出恢复调用者并跳过被中断指令;
    /// - 元方法内错误: 自然上抛给外层 pcall (对应 luaD_callnoyield 语义)。
    ///
    /// 返回:
    /// - `Ok(TmCall::Pushed)`: 帧已压入, 调用方返回 `Next::Reload` 交还主循环;
    /// - `Ok(TmCall::Done)`: 走了旧同步路径 (C 函数元方法等), 结果已写 res 槽。
    ///
    /// 调用前提: 调用方 opcode 臂已把 `state.pc` 同步为**被中断指令**的索引
    /// (savepc 约定), 其 +1 即恢复点。
    #[inline(never)]
    pub(crate) fn call_meta_push<'a>(
        state: &mut LuaState<'a>,
        f: TValue<'a>,
        p1: TValue<'a>,
        p2: TValue<'a>,
        res: usize,
        tm: TagMethod,
    ) -> Result<TmCall, VmError<'a>> {
        // 非 Lua 闭包 / 变参闭包 (VARARGPREP 会位移 func 槽, 破坏清算边界 =
        // frame.func 的前提): 走旧 pcall 同步路径
        let callee = match &f {
            TValue::LClosure(c) if !c.proto.is_vararg() => c.clone(),
            _ => {
                crate::tm::call_tm_res(state, f, p1, p2, res, tm)?;
                return Ok(TmCall::Done);
            }
        };
        // C 调用深度检查在任何 state 变更前 (失败时无需清算) — 对应 op_call
        state.n_ccalls = state.n_ccalls.saturating_add(1);
        let cc = state.get_ccalls();
        if cc == LUAI_MAXCCALLS || cc >= LUAI_MAXCCALLS * 11 / 10 {
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            let msg = if cc >= LUAI_MAXCCALLS * 11 / 10 {
                "error in error handling"
            } else {
                "C stack overflow"
            };
            return Err(VmError::RuntimeError(msg.to_string()));
        }
        // 压栈前抬高 live top 到帧上界 (对应 C 的 Protect; 与旧 call_tm_res 一致)。
        // perf: 解释器热路径上 top 恒 ≥ 帧上界 (execute_loop 的边界不变量: 每次帧切换
        // 由 enter_frame_sync / sync_live_top 只升不降地抬到 max(mret_end, ceiling)),
        // 故这里只需一次字段比较; 完整 savestate (frame_top 推导 + scratch 预填) 只在
        // 冷路径 (C API / 直接调用 try_bin_tm) 触发。压入的三槽由下方
        // fast_resize_stack_nil 就地初始化, 不依赖 savestate 的 EXTRA_STACK 预填。
        if state.top < state.lua_frame_ceiling {
            state.savestate();
        }
        let func_idx = state.top;
        // 三个槽一次就位: 先确保物理长度覆盖 [func_idx, func_idx+3), 再直写 +
        // 单次 top 更新 —— 省掉 3 次 push_value 的逐次长度检查与 top 递增。
        if state.stack.len() < func_idx + 3 {
            Self::fast_resize_stack_nil(state, func_idx + 3);
        }
        // 三槽覆盖写: 旧内容为 trivially-droppable (scratch Nil) 时直接 ptr::write
        // 跳过 drop_glue; 若旧值仍是 live 引用 (见 clear_meta_frame 的清算边界说明:
        // 被调帧 max_stack_size < 3 时 p2 槽可能残留), 退回赋值语义释放, 语义与
        // `stack[i] = v` 完全一致。
        unsafe {
            let p = state.stack.as_mut_ptr().add(func_idx);
            // 不变量 (调试期校验): 上一帧返回时 `clear_meta_frame` 已把这三个槽清算成
            // trivial scratch; 万一被破坏, `write_scratch_slot` 会兜底 drop (不泄漏)。
            debug_assert!(
                state.stack[func_idx..func_idx + 3].iter().all(|v| matches!(
                    v,
                    TValue::Nil(_) | TValue::Boolean(_) | TValue::Integer(_) | TValue::Float(_)
                )),
                "call_meta_push: 元方法三槽残留非 trivial 值"
            );
            Self::write_scratch_slot(p, f);
            Self::write_scratch_slot(p.add(1), p1);
            Self::write_scratch_slot(p.add(2), p2);
        }
        state.top = func_idx + 3;

        // CallInfo Meta 条目必须在调用**前**压栈 (元方法体内 debug.getinfo(1)
        // .namewhat/name 与 error(msg, 2) 层级依赖它; 与旧 call_tm_res 一致)
        // perf: 调用者 func 槽恒为 `base - 1` (见 `LuaState::frame_top` 说明),
        // 直接算而不用 `cur_func()` (后者还要读保护栈判 barrier, 每次 ~14 条指令)。
        state.call_info.push(crate::state::CallInfoEntry::meta(
            state.base,
            state.base.saturating_sub(1),
            state.pc, // 调用方已同步为被中断指令
            tm,
            state.proto_flag,
            state.nextraargs,
        ));

        // perf: 一次性取 proto 标量 (与 op_call_lclosure 一致)
        let fsize = callee.proto.max_stack_size as usize;
        let proto_num_params = callee.proto.num_params;
        let nfixparams = proto_num_params as usize;
        let proto_flag = callee.proto.flag;
        debug_assert!(!callee.proto.is_vararg(), "变参元方法走旧同步路径");

        // 压帧 — return_base=res / return_pc=被中断指令+1 / num_results=META 哨兵
        let saved_closure = std::mem::replace(&mut state.closure, Some(callee));
        state.call_stack.push(CallFrame {
            func: func_idx as u32,
            base: state.base as u32,
            top: (func_idx + 1 + fsize) as u32,
            return_base: res as u32,
            return_pc: (state.pc + 1) as u32,
            num_results: META_NUM_RESULTS,
            num_params: state.num_params,
            is_vararg: state.is_vararg,
            proto_flag: state.proto_flag,
            nextraargs: state.nextraargs,
            caller_closure: saved_closure,
            tbc_list: crate::objects::tbc_to_u32(state.tbc_list.take()),
        });

        state.base = func_idx + 1;
        state.pc = 0;
        state.num_params = proto_num_params;
        state.is_vararg = false;
        state.proto_flag = proto_flag;
        state.nextraargs = 0;
        state.tbc_list = None;
        state.hook_old_pc = 0;
        let frame_end = func_idx + 1 + fsize;
        // 帧上界缓存 (sync_live_top / 冷分发收尾的边界; 与 pcall_impl 一致)
        state.lua_frame_ceiling = frame_end;
        if state.stack.len() < frame_end {
            Self::fast_resize_stack_nil(state, frame_end);
        }
        // 补缺失定参 (实参数 nargs=2)
        for i in 2..nfixparams {
            state.stack[func_idx + 1 + i] = TValue::Nil(NilKind::Strict);
        }
        state.top = frame_end;
        if state.hook_mask & 1 != 0 {
            Self::call_hook(state, "call", -1, None, 1, nfixparams as i32)?;
        }
        state.pad_frame_scratch();
        Ok(TmCall::Pushed)
    }

    /// op_call 的 LClosure 路径 — Lua 函数调用帧建立。
    /// 从 op_call 快速路径进入 (closure 已从栈提取, Rc 已 +1)。
    /// 注: 保持 inline(never) —— 实测内联进巨型主循环后基准反而变慢
    /// (代码体积/i-cache 压力), 见 bench 对比。
    #[inline(never)]
    fn op_call_lclosure<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        b: usize,
        c: i32,
        closure: MyRc<LClosure<'a>, SlotAlloc>,
    ) -> Result<Option<(usize, bool)>, VmError<'a>> {
        let nargs = if b == 0 {
            // perf: 用 state.top 而非 state.stack.len() — smart_clear_stack 不截断 Vec
            state.mret_payload_end(a).saturating_sub(a + 1)
        } else {
            b.saturating_sub(1)
        };
        let nresults = c - 1; // -1 表示 MULTRET (对应 C 的 nresults = GETARG_C(i) - 1)
                              // perf: 不再 Rc::clone(&closure.proto) — 直接访问 closure.proto 字段
                              // closure 在下方被 move 进 state.closure, 移动前需要的值提前缓存
        let callee_closure = closure;
        let fsize = callee_closure.proto.max_stack_size as usize;
        // perf: 一次性取出 proto 的标量字段（旧写法 num_params/is_vararg 各读两遍）
        let proto_num_params = callee_closure.proto.num_params;
        let nfixparams = proto_num_params as usize;
        let proto_is_vararg_val = callee_closure.proto.is_vararg();
        let proto_flag = callee_closure.proto.flag;

        // perf: caller_proto 不再在 op_call 中 Rc::clone, 改为 traceback/getinfo 时
        // 从 state.stack[entry.func] 延迟计算 (见 state::get_caller_proto_ref)

        // 检查 C 调用深度 (对应 C 的 luaE_incCstack / luaE_checkcstack)
        state.n_ccalls = state.n_ccalls.saturating_add(1);
        let cc = state.get_ccalls();
        if cc == LUAI_MAXCCALLS || cc >= LUAI_MAXCCALLS * 11 / 10 {
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            let msg = if cc >= LUAI_MAXCCALLS * 11 / 10 {
                "error in error handling"
            } else {
                "C stack overflow"
            };
            return Err(VmError::RuntimeError(msg.to_string()));
        }

        // perf: mem::replace closure — move old to frame, move new to state
        // 省 1 次 Rc::clone (旧: clone old → frame) + 1 次 Rc::drop (old state value)
        // cur_proto 派生自 closure: 调用者视图由 frame.caller_closure 持有, 帧不再存 code/constants/protos
        let saved_closure = std::mem::replace(&mut state.closure, Some(callee_closure));

        state.call_stack.push(CallFrame {
            // 被调帧身份 (func/top = C 的 ci->func.p / ci->top.p) + 调用者快照
            func: a as u32,
            base: state.base as u32,
            top: (a + 1 + fsize) as u32,
            return_base: a as u32,
            return_pc: (state.pc + 1) as u32,
            num_results: nresults,
            num_params: state.num_params,
            is_vararg: state.is_vararg,
            proto_flag: state.proto_flag,
            nextraargs: state.nextraargs,
            caller_closure: saved_closure,
            tbc_list: crate::objects::tbc_to_u32(state.tbc_list.take()),
        });

        // perf: 薄条目 (16B) — 与上方 CallFrame 同一次压入, 字段全部延迟派生:
        // base/func/saved_pc/proto_flag/nextraargs ← frame, closure ← stack[frame.func]
        state.call_info.push(crate::state::CallInfoEntry::Lua {
            frame_idx: (state.call_stack.len() - 1) as u32,
            is_tailcall: false,
        });

        state.base = a + 1;
        state.pc = 0;
        state.num_params = proto_num_params;
        state.is_vararg = proto_is_vararg_val;
        state.proto_flag = proto_flag;
        state.nextraargs = 0;
        // state.closure 已通过 mem::replace 设置
        state.tbc_list = None;
        state.hook_old_pc = 0;

        if proto_is_vararg_val {
            state.truncate_live(a + 1 + nargs);
            if nargs < nfixparams {
                Self::fast_resize_stack_nil(state, a + 1 + nfixparams);
            }
            // 设置 state.top 供 VARARGPREP 计算 totalargs, 同时把 live top 推到补齐后的
            // 实参末尾 (对应 C 的 luaD_precall: 补 nil 循环里 L->top 随之逐格前移,
            // 故 top = func + 1 + max(nargs, nfixparams))。
            // 顺序关键: 补 nil 写的是**帧内寄存器**, 必须先落在 live top 之内 ——
            // 抬 top 在前, 写在后, 写边界不必也不应放宽。
            state.top = a + 1 + nargs.max(nfixparams);
            for i in nargs..nfixparams {
                // truncate_live 只保证逻辑上界, 槽位里的旧值(整数等 trivial 值)仍在;
                // 对应 C luaD_precall 的补 nil 循环, 必须显式写 nil。
                Self::write_stack_state(state, a + 1 + i, TValue::Nil(NilKind::Strict));
            }
            state.reset_mret(); // 新帧: 丢弃上一帧遗留的产出末尾 (C: precall 重设 L->top)
        } else {
            let frame_end = a + 1 + fsize;
            if state.stack.len() < frame_end {
                Self::fast_resize_stack_nil(state, frame_end);
            }
            for i in nargs..nfixparams {
                state.stack[a + 1 + i] = TValue::Nil(NilKind::Strict);
            }
            state.top = frame_end;
            if state.hook_mask & 1 != 0 {
                Self::call_hook(state, "call", -1, None, 1, nfixparams as i32)?;
            }
        }
        // 补齐帧寄存器 scratch: 帧函数槽处已是被调闭包 (有 ci 时 ci.func, 入口帧 base - 1)
        state.pad_frame_scratch();
        // 非变参帧: 帧上界 = a + 1 + fsize, live top 也已精确等于它 (除 hook 回调
        // 可能改动嵌套 VM 状态外, 状态完全可知) → 交 CALL 臂就地重载缓存。
        let frame_end = a + 1 + fsize;
        if !proto_is_vararg_val && state.hook_mask & 1 != 0 {
            Ok(None)
        } else {
            Ok(Some((frame_end, proto_is_vararg_val)))
        }
    }

    /// op_call 慢路径 — Table/__call/impure BuiltinFn/RustClosure/LCFn/CClosure/错误。
    /// 从 op_call 快速路径兜底进入, 完整流程与原 op_call 慢路径一致。
    #[inline(never)]
    fn op_call_generic<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        mut b: usize,
        c: i32,
    ) -> Result<(), VmError<'a>> {
        let mut func_val = Self::read_stack_state(state, a).clone();

        // __call 元方法支持 — 对应 C 的 luaT_tryfuncTM + precall 的 goto retry
        // 循环处理 __call 链:当 __call 元方法本身也是表时,继续查找其 __call,
        // 直到找到真正的可调用对象 (LClosure/LCFn/CClosure/LightUserData)。
        // 对应 C precall 中的 default 分支: func = luaT_tryfuncTM(L, func); goto retry;
        // MAX_CCMT = 0xf (15): 对应 C 的 4 位计数器,超过 15 层时报 "too long"
        let mut chain_len: usize = 0;
        loop {
            if let TValue::Table(ref t) = func_val {
                let mt_opt = t.get_metatable();
                let call_fn = mt_opt.as_ref().and_then(|mt| {
                    let call_key = state.intern_str("__call");
                    mt.get(&call_key)
                });
                if let Some(call_fn) = call_fn {
                    // 对应 C: for (st = L->top; st > func; st--) setobj(st, st-1);
                    // 在位置 a 插入 __call 函数,原 table 和所有参数右移 1 位
                    // 调用变为 __call(original_value, original_args...)
                    // 右移范围止于**实参末尾** (C 的 L->top), 不能用 state.top —— 新模型下
                    // state.top 是帧寄存器上界(远大于实参末尾), 会把死寄存器一并搬动。
                    // 实参末尾: b==0 取多返回值产出末尾, 否则 a+b。
                    let args_end = if b == 0 {
                        state.mret_payload_end(a)
                    } else {
                        a + b
                    };
                    if args_end + 1 > state.stack.len() {
                        state.ensure_scratch_to(args_end + 1);
                    }
                    state.stack[a..args_end + 1].rotate_right(1);
                    state.stack[a] = call_fn.clone();
                    if b == 0 {
                        // 插入的 self 使实参末尾右移一位 (对应 C 的 `L->top.p++`); 只动
                        // 产出末尾, 不动 state.top —— 后者是 C 帧内 lua_gettop 的依据。
                        state.set_mret_end(args_end + 1);
                    } else {
                        state.top = args_end + 1;
                    }
                    // 对应 C 的 luaT_tryfuncTM: 只 `L->top.p++` 一次 (插入 __call 占位),
                    // 固定参数个数时再 `narg1++` 反映多出来的 self。
                    // MULTRET (b == 0) 时**不能**再抬一次 top: 调用方按 top 数实参,
                    // 多抬一次会把参数区下面的一条陈旧栈值算成实参 —— 实测 `obj()`
                    // 经 __call 后 `select("#", ...)` 多出 1 个值 (luarocks 的 argparse
                    // 正是被这个值喂成 boolean, 报 bad property 'name')。
                    if b > 0 {
                        b += 1;
                    }
                    // 对应 C: if ((status & MAX_CCMT) == MAX_CCMT) luaG_runerror(...)
                    if chain_len >= MAX_CALL_CHAIN {
                        return Err(VmError::RuntimeError("'__call' chain too long".to_string()));
                    }
                    chain_len += 1;
                    func_val = call_fn;
                    continue; // 对应 C 的 goto retry
                }
                let type_name = state.typename(func_val.ty());
                return Err(VmError::RuntimeError(call_error_message(state, &type_name)));
            }
            break;
        }

        match func_val {
            TValue::LClosure(closure) => {
                let nargs = if b == 0 {
                    state.mret_payload_end(a).saturating_sub(a + 1)
                } else {
                    b.saturating_sub(1)
                };
                let nresults = c - 1; // -1 表示 MULTRET (对应 C 的 nresults = GETARG_C(i) - 1)
                let fsize = closure.proto.max_stack_size as usize;
                let nfixparams = closure.proto.num_params as usize;
                let proto_is_vararg = closure.proto.is_vararg();

                // 提前提取 proto 和闭包引用，使后续可以 move closure（而非 clone）
                // perf: 消除 CallInfoEntry.closure 的 Box 堆分配
                let proto = Rc::clone(&closure.proto);
                // 注意：此处保持 clone 而非 move —— A/B 实测 clone 版基准快 ~0.35s
                // （clone+drop 对可被 LLVM 消除；move 会延长栈槽生命周期妨碍其它优化）
                let callee_closure = closure.clone();

                // perf: caller_proto 延迟计算 (同 fast path), 从 state.stack[entry.func] 获取

                // 检查 C 调用深度 (对应 C 的 luaE_incCstack / luaE_checkcstack)
                // 每次 Lua 闭包调用递增 n_ccalls,达到 LUAI_MAXCCALLS(200) 时
                // 抛出 "C stack overflow",防止无限递归导致内存耗尽。
                state.n_ccalls = state.n_ccalls.saturating_add(1);
                let cc = state.get_ccalls();
                // 对应 C 的 luaE_checkcstack:
                // cc == LUAI_MAXCCALLS → "C stack overflow"
                // cc >= LUAI_MAXCCALLS * 11 / 10 → "error in error handling"
                // cc 在 (MAXCCALLS, MAXCCALLS*1.1) 之间 → 不触发错误（error handler 中的调用）
                if cc == LUAI_MAXCCALLS || cc >= LUAI_MAXCCALLS * 11 / 10 {
                    state.n_ccalls = state.n_ccalls.saturating_sub(1);
                    let msg = if cc >= LUAI_MAXCCALLS * 11 / 10 {
                        "error in error handling"
                    } else {
                        "C stack overflow"
                    };
                    return Err(VmError::RuntimeError(msg.to_string()));
                }

                // perf: 取完 proto 的 Copy 标量后立即 drop(proto) ——
                // 下面的 `pad_frame_scratch` / `fast_resize_stack_nil` 是扩容点, 失败会
                // raise (longjmp / panic 跳过本帧), 那时仍被持有的 Rc 克隆即泄漏。
                // cur_proto 派生自 closure: 帧不存 code/constants/protos。
                let callee_num_params = proto.num_params;
                let callee_is_vararg = proto.is_vararg();
                let callee_flag = proto.flag;
                drop(proto);

                state.call_stack.push(CallFrame {
                    // 被调帧身份 (func/top = C 的 ci->func.p / ci->top.p) + 调用者快照
                    func: a as u32,
                    base: state.base as u32,
                    top: (a + 1 + fsize) as u32,
                    return_base: a as u32,
                    return_pc: (state.pc + 1) as u32,
                    num_results: nresults,
                    num_params: state.num_params,
                    is_vararg: state.is_vararg,
                    proto_flag: state.proto_flag,
                    nextraargs: state.nextraargs,
                    caller_closure: state.closure.clone(),
                    tbc_list: crate::objects::tbc_to_u32(state.tbc_list.take()),
                });

                // 推入调用栈信息（用于 debug.getinfo 和 traceback）
                // perf: Lua 帧薄条目 (16B) — 与上方 CallFrame 同一次压入, 字段全部延迟派生
                state.call_info.push(crate::state::CallInfoEntry::Lua {
                    frame_idx: (state.call_stack.len() - 1) as u32,
                    is_tailcall: false,
                });

                state.base = a + 1;
                // 安全: 闭包同样在扩容点之前交给 state (move, 不再留克隆) —— 失败时
                // 本帧不持有它; 出错由最近的 pcall 保护点按 saved_closure 复原。
                state.closure = Some(callee_closure);
                state.pad_frame_scratch();
                state.pc = 0;
                state.num_params = callee_num_params;
                state.is_vararg = callee_is_vararg;
                state.proto_flag = callee_flag;
                state.nextraargs = 0;
                state.tbc_list = None;
                // 对应 C 的 luaD_hookcall: L->oldpc = 0
                // 新函数的 oldpc 设为 0，第一条指令会触发 hook（因为 0 不是有效 pc）
                state.hook_old_pc = 0;

                if proto_is_vararg {
                    // vararg 函数: 截断栈到实际参数末尾，VARARGPREP 会处理变参并扩展栈
                    // 对应 C 的 L->top = ra + b (OP_CALL 中设置)
                    state.truncate_live(a + 1 + nargs);
                    // 填充不足的固定参数为 nil
                    // perf: resize 自动填 Nil(Strict), 代替循环赋值
                    // 必须 resize: truncate 后栈长 a+1+nargs, 直接索引 a+1+nargs 会越界
                    if nargs < nfixparams {
                        Self::fast_resize_stack_nil(state, a + 1 + nfixparams);
                        // truncate_live 保留 trivial 旧值(整数等), 必须显式补 nil
                        for i in nargs..nfixparams {
                            Self::write_stack_state(state, a + 1 + i, TValue::Nil(NilKind::Strict));
                        }
                    }
                    // 设置 state.top 供 VARARGPREP 计算 totalargs
                    // (缺失固定参数已补 nil 并计入 live top, 与 C luaD_precall 一致)
                    state.top = a + 1 + nargs.max(nfixparams);
                    state.reset_mret(); // 新帧 (C: precall 重设 L->top)
                                        // VARARGPREP 会扩展栈到 fsize 并更新 self.top
                                        // call hook 对 vararg 函数在 VARARGPREP 中触发
                } else {
                    // 非 vararg 函数: 直接扩展到 fsize
                    // perf: fast_resize_stack_nil 用 slice::fill 填充 Nil, 比 Vec::resize 更轻量
                    let frame_end = a + 1 + fsize;
                    if state.stack.len() < frame_end {
                        Self::fast_resize_stack_nil(state, frame_end);
                    }
                    for i in nargs..nfixparams {
                        state.stack[a + 1 + i] = TValue::Nil(NilKind::Strict);
                    }
                    // 对应 C 的 ci->top = func + 1 + fsize
                    // GC 遍历栈时需要覆盖整个函数帧，包含所有局部变量和临时寄存器
                    state.top = frame_end;
                    // 对应 C 的 luaG_tracecall -> luaD_hookcall: 触发 call hook
                    if state.hook_mask & 1 != 0 {
                        // LUA_MASKCALL
                        // ftransfer=1 (参数从 func+1 开始), ntransfer=numparams
                        Self::call_hook(state, "call", -1, None, 1, nfixparams as i32)?;
                    }
                }
                Ok(())
            }
            TValue::BuiltinFn(_) | TValue::RustClosure(_) => {
                // Rust 原生函数派发（BuiltinFn 无状态，RustClosure 携带 upvalues）
                // 直接调用函数指针，无需 tag 范围匹配
                //
                // perf: pure 快速路径 — BuiltinFn::pure 声明的纯函数
                // (math.sin 等: 不回调 Lua / 不 yield / 错误仅返回 Err) 成功时
                // 完全跳过 CallInfoEntry push/pop (~72B 结构体写往返, ~20ns/次)
                // 与 name_str() strlen。错误时在慢路径补推 entry, traceback 语义不变。
                // impure 函数 (可能回调 Lua/yield) 仍走原完整路径。
                let nargs = if b == 0 {
                    state.mret_payload_end(a).saturating_sub(a + 1)
                } else {
                    b.saturating_sub(1)
                };
                let nresults: i32 = if c == 0 { -1 } else { c - 1 };

                let (func, name) = match &func_val {
                    TValue::BuiltinFn(bf) => (bf.call_target(), bf.name_str()),
                    TValue::RustClosure(rc) => (rc.func, rc.name_str()),
                    _ => unreachable!(),
                };
                // 安全: 提前释放函数值克隆 —— RustClosure 是 Rc 变体, 而被调函数内部
                // 可能抛错 (`lua_error` / capi 分配失败 → longjmp / panic 跳过本帧)，
                // 持有这份克隆即泄漏。name_str() 返回 &'static str 不借用闭包; 被调
                // 函数经栈槽 a 读取自己的 upvalues, 同样不依赖本帧。
                drop(func_val);

                // 推入 CallInfoEntry（对应 C 的 luaD_precall -> inc_ci）
                // name 直接从函数取，无需调用 get_func_name
                let c_name = name;
                let c_namewhat: &'static str = "function";
                state.call_info.push(crate::state::CallInfoEntry::full(
                    true,
                    None,
                    a + 1,
                    a,
                    state.pc,
                    Some(c_name),
                    c_namewhat,
                    state.proto_flag,
                    state.nextraargs,
                ));

                // 对应 C 的 `L->top.p = ra + b`: 内建/C 函数的参数访问与 lua_gettop
                // 都以精确的实参末尾为上界。缺这一步时函数会读到实参之上的陈旧寄存器
                // (实测 all.lua: `string.format` 无参调用读到陈旧字符串后切片 panic)。
                state.top = a + 1 + nargs;

                // 对应 C 的 luaG_tracecall -> luaD_hookcall: 触发 call hook
                if state.hook_mask & 1 != 0 {
                    // LUA_MASKCALL
                    Self::call_hook(state, "call", -1, Some(a + 1), 1, nargs as i32)?;
                }

                // 直接调用函数指针 — 无 tag 派发层
                let dispatch_result = func(state, a, nargs, nresults);

                let is_yield = matches!(&dispatch_result, Err(VmError::Yield(_)));
                let is_error = dispatch_result.is_err();
                if !is_yield && !is_error {
                    state.call_info.pop();
                }

                // 对应 C 的 luaD_poscall -> rethook: 触发 return hook
                if state.hook_mask & 2 != 0 {
                    // LUA_MASKRET
                    let (ftransfer, nres) = match state.pending_return_adjust {
                        Some((_, _, n_actual, first_result_pos)) => {
                            ((first_result_pos as i32) - (a as i32), n_actual as i32)
                        }
                        None => (1, 0),
                    };
                    let saved_pending = state.pending_return_adjust.take();
                    state.call_info.push(crate::state::CallInfoEntry::full(
                        true,
                        None,
                        a + 1,
                        a,
                        state.pc,
                        Some(c_name),
                        c_namewhat,
                        state.proto_flag,
                        state.nextraargs,
                    ));
                    Self::call_hook(state, "return", -1, Some(a + 1), ftransfer, nres)?;
                    state.call_info.pop();
                    state.pending_return_adjust = saved_pending;
                }

                // 执行待定的返回值调整
                if !is_yield {
                    state.finish_pending_adjust();
                    // 记录产出末尾 (C 的 `L->top = res + nres`); 见 call_pure_builtin 处的说明
                    state.set_mret_end(state.top);
                }

                dispatch_result?;

                // 对应 C 的 rethook: C 函数返回时设置 oldpc
                state.hook_old_pc = state.pc as i32;
                state.pc += 1;
                Ok(())
            }
            TValue::LightUserData(_) => {
                // LightUserData 不再承担函数派发职责：
                // - base 库已迁移到 BuiltinFn
                // - io.lines 迭代器已迁移到 RustClosure
                // - coroutine.wrap 返回 RustClosure（由 RustClosure 分支自动派发）
                // 普通用户传入的 LightUserData 永远不是可调用对象。
                let type_name = state.typename(func_val.ty());
                Err(VmError::RuntimeError(call_error_message(state, &type_name)))
            }
            TValue::LCFn(lcf) => {
                Self::call_c_function(state, a, b, c, lcf.func)?;
                Ok(())
            }
            TValue::CClosure(cc) => {
                // perf/安全: 先取出函数指针并**释放闭包引用** —— C 函数内部抛错
                // （`lua_error` / capi 分配失败 → longjmp / panic）会跳过本帧的 Drop，
                // 持有 Rc 即泄漏（函数值本身仍在栈槽 a 上，C 侧不依赖本帧这份克隆）。
                let f = cc.f;
                drop(cc);
                Self::call_c_function(state, a, b, c, f)?;
                Ok(())
            }
            other => {
                // 非可调用对象: 抛出 "attempt to call a {type} value" 错误
                // 对应 C 的 luaG_callerror
                let type_name = state.typename(other.ty());
                Err(VmError::RuntimeError(call_error_message(state, &type_name)))
            }
        }
    }

    /// 调用 C 函数（轻量 C 函数或 C 闭包），对应 C 的 precallC + luaD_poscall。
    ///
    /// 语义:
    /// 1. precallC: 设置 api_func_base = a，确保栈空间，调用 f(L)
    /// 2. poscall: 把栈顶 n 个结果移动到 a 位置，根据 nresults 调整栈顶
    ///
    /// 参数:
    /// - a: 函数在栈中的位置（0-based）
    /// - b: 指令的 B 操作数（参数数+1，0 表示 MULTRET）
    /// - c: 指令的 C 操作数（结果数+1，0 表示 MULTRET）
    /// - f: C 函数指针
    fn call_c_function<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        b: usize,
        c: i32,
        f: unsafe extern "C" fn(*mut c_void) -> i32,
    ) -> Result<(), VmError<'a>> {
        // nresults: -1 = MULTRET, >=0 = 固定结果数
        let nresults: i32 = if c == 0 { -1 } else { c - 1 };
        // 对应 C 的 `L->top.p = ra + b`: C 函数从实参末尾开始压栈 —— `lua_gettop`、
        // `lua_push*` 都以此为准。本实现 live top 在指令边界被抬到帧上界, 调用前必须
        // 压回精确的实参末尾 (否则 C 函数的返回值会落在帧上界之上, 调用者看不到)。
        let nargs_c = if b == 0 {
            state.mret_payload_end(a).saturating_sub(a + 1)
        } else {
            b.saturating_sub(1)
        };
        if state.top != a + 1 + nargs_c {
            state.top = a + 1 + nargs_c;
        }

        // 关键修复：truncate 栈到参数末尾，使 stack.len() == 参数边界。
        // OP_CALL 设置了 state.top = a + b（b>0 时）；b == 0（MULTRET，实参列表
        // 以多值表达式结尾）时参数末尾就是 state.top。stack.len() 可能更大（包含
        // 外层函数在 a+b 之后的"死亡"寄存器）。lua_gettop 基于 stack.len() 计算，
        // 如果不 truncate，C 函数会看到错误的参数数量：轻则报 "expected N arguments"，
        // 重则把死寄存器当成实参搬走（skynet 实证：coroutine.resume 的 session/source
        // 泄漏进协程实参，导致 debug_console 的 arg.n 断言失败）。
        // a+b 之后的寄存器在 CALL 后是"死亡"的（Lua 编译器保证），可安全丢弃。
        // 对应 C Lua 的 L->top.p = ra + b（只设指针，不删内存；Vec 需 truncate）。
        //
        // 这段与下面的容量预留都必须发生在**任何 state 变更之前**: 扩容点会经
        // raise_memory_error 抛内存错误 (longjmp 跳过本帧), 若此时已设置
        // api_func_base / 递增 n_ccalls|c_frame_depth / push call_info, 跳过后这些
        // 状态就停在半切换处 (对应 C 的 luaD_precall: 先 ensurestack 再创建 ci)。
        let arg_end = if b != 0 { a + b } else { state.top }.max(a + 1);
        if state.top > arg_end {
            state.truncate_live(arg_end);
        }

        // 预留 capacity，但不 push nil（push 会改变 stack.len()，导致 C 函数中
        // lua_gettop 返回值偏移）。C 函数需要空间时通过 lua_checkstack 或
        // lua_pushxxx 自动扩展栈。
        //
        // 走漏斗而非 raise: 此刻本帧尚未改任何 state（api_func_base / n_ccalls /
        // c_frame_depth / call_info 都在下面才动），分配失败直接作为
        // VmError::MemoryError 向上返回（对应 C 的 luaM_error → luaD_throw(ERRMEM),
        // 一样落到最近保护点，但不必 longjmp 跳过本帧）。
        if state.stack.len() < state.top + LUA_MINSTACK
            && state
                .reserve_stack(state.top + LUA_MINSTACK - state.stack.len())
                .is_err()
        {
            return Err(VmError::MemoryError);
        }

        // precallC: 设置 api_func_base，确保栈 capacity
        let saved_api_base = state.api_func_base;
        state.api_func_base = a;
        state.n_ccalls = state.n_ccalls.saturating_add(1);
        // 外部 C 帧开始：C 代码只经 C API 压栈（不推进 top），GC 根须覆盖到 stack.len()
        state.c_frame_depth = state.c_frame_depth.saturating_add(1);

        // 推入 CallInfoEntry — 对应 C 的 luaD_precall 创建新 CallInfo
        // 外部 C 函数（通过 dlopen 加载的 .so）也需要 call_info 条目，
        // 否则 lua_getstack/lua_getinfo 返回 0，导致 luaL_argerror 无法获取
        // 函数名（如 cjson.encode_max_depth 错误消息缺少 "to 'xxx'" 部分）。
        // perf: caller_proto 延迟计算 (get_caller_proto_for_ci 从前一个 call_info
        // 条目的 closure 获取), 不能从栈上的帧函数槽读取, 因为元方法
        // 调用路径 (__index/__newindex) 在调用 call_c_function 前已更新 state.base。
        state.call_info.push(crate::state::CallInfoEntry::full(
            true,
            None,
            a + 1,
            a,
            state.pc,
            None,
            "",
            state.proto_flag,
            state.nextraargs,
        ));

        // 调用 C 函数: n = f(L)
        // 捕获 lua_error 抛出的错误:
        // - 非 lua_use_longjmp: 用 catch_unwind 捕获 panic (lua_error → panic)
        // - lua_use_longjmp: 用 setjmp/longjmp (panic=abort 下 catch_unwind 不工作)
        // 返回 Ok(n) 表示成功, Err(()) 表示 lua_error (pending_error 已设置)
        state.pending_error = None;

        let call_result: Result<i32, ()> = {
            #[cfg(not(lua_use_longjmp))]
            {
                // C 模块 .so 需用 -fexceptions 编译，使 GCC 生成栈展开表。
                // 将 f 转换为 extern "C-unwind" 以允许 panic 跨 C 帧展开回 catch_unwind
                // （与 state.rs::pcall_c_function 保持一致，否则 panic 跨 extern "C" 边界会 abort）
                let f_unwind: unsafe extern "C-unwind" fn(*mut c_void) -> i32 =
                    unsafe { std::mem::transmute(f) };
                let ptr: *mut LuaState = state as *mut LuaState;
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                    f_unwind(ptr as *mut c_void)
                })) {
                    Ok(n) => Ok(n),
                    Err(_panic) => Err(()),
                }
            }
            #[cfg(lua_use_longjmp)]
            {
                // lua_use_longjmp 模式: 用 setjmp/longjmp 替代 catch_unwind。
                // 取 state 裸指针必须在最后一次 &mut state 访问**之后** —— 之后一律
                // 经 ptr 访问, 否则裸指针会被 &mut 的重用作废 (Stacked/Tree Borrows)。
                let mut jmp_buf = crate::helper::JmpBuf::uninit();
                state.error_jmp_bufs.push(jmp_ptr(&mut jmp_buf));
                let ptr: *mut LuaState = state as *mut LuaState;
                let result = unsafe {
                    crate::state::lua_rs_pcall_c(Some(f), ptr as *mut c_void, jmp_ptr(&mut jmp_buf))
                };
                state.error_jmp_bufs.pop();
                if result == -1 {
                    Err(())
                } else {
                    Ok(result)
                }
            }
        };

        let n = match call_result {
            Ok(n) => n,
            Err(()) => {
                // lua_error 被调用：恢复状态并返回错误
                state.api_func_base = saved_api_base;
                state.n_ccalls = state.n_ccalls.saturating_sub(1);
                state.c_frame_depth = state.c_frame_depth.saturating_sub(1);
                state.call_info.pop();
                let err_msg = match state.pending_error.take() {
                    Some(s @ (TValue::LongStr(_) | TValue::ShortStr(_))) => {
                        lua_string_as_str(&s).to_string()
                    }
                    Some(TValue::Integer(i)) => crate::float_utils::i64_to_string(i),
                    Some(TValue::Float(f)) => crate::float_utils::f64_to_string(f),
                    Some(other) => format!("{:?}", other.ty()),
                    None => "error in C function".to_string(),
                };
                return Err(VmError::RuntimeError(err_msg));
            }
        };

        // 检查 C 函数内部是否发生了 yield（通过 lua_pcall → pcall → pending_yield）
        // 对应 C Lua 中 yield 通过 longjmp 跨 C 函数传播到 lua_resume:
        // C 函数调用 lua_pcall，Lua 代码 yield 时 longjmp 跳过 C 函数栈帧，
        // 直接回到 lua_resume。Rust 无 longjmp，pcall 将 yield 存入 pending_yield，
        // 这里检测并传播，使外层 execute_loop 能收到 Yield 信号。
        if let Some(values) = state.pending_yield.take() {
            // yield: 恢复 api_func_base 和 n_ccalls，pop call_info
            // 不处理结果（不移动、不截断栈）— 栈保留 yield 时的状态
            state.api_func_base = saved_api_base;
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            state.c_frame_depth = state.c_frame_depth.saturating_sub(1);
            state.call_info.pop();
            return Err(VmError::Yield(values));
        }

        // poscall: 把栈顶 n 个结果移动到 a 位置
        let top = state.top;
        let n = n as usize;
        let first_result = top.saturating_sub(n);

        // 恢复 api_func_base 和 n_ccalls
        state.api_func_base = saved_api_base;
        state.n_ccalls = state.n_ccalls.saturating_sub(1);
        state.c_frame_depth = state.c_frame_depth.saturating_sub(1);
        state.call_info.pop();

        // 移动结果到 a 位置（对应 C 的 moveresults）
        // 用 mem::replace 从源位置移出值（填 Nil(Empty)），避免 clone。
        // 源位置在后续 truncate 中被删除，不会留下垃圾。
        if nresults >= 0 {
            // 固定结果数
            let nresults = nresults as usize;
            let copy_count = n.min(nresults);
            // 确保 a + nresults 在栈范围内
            while state.top <= a + nresults {
                state.push_nil();
            }
            for i in 0..copy_count {
                let val = std::mem::replace(
                    &mut state.stack[first_result + i],
                    TValue::Nil(NilKind::Empty),
                );
                state.stack[a + i] = val;
            }
            for i in copy_count..nresults {
                state.stack[a + i] = TValue::Nil(NilKind::Strict);
            }
            state.truncate_live(a + nresults);
            // 记录产出末尾 (C 的 `L->top = res + nres`): 紧随的 OP_CALL b==0 /
            // OP_SETLIST c==0 按它取个数。漏记时多返回值会变成 0 个
            // (实测 deps/lua-cjson test124: `cjson.encode_sparse_array()` 的 3 个返回值丢失)。
            state.set_mret_end(a + nresults);
        } else {
            // MULTRET: 保留所有 n 个结果
            while state.top < a + n {
                state.push_nil();
            }
            for i in 0..n {
                let val = std::mem::replace(
                    &mut state.stack[first_result + i],
                    TValue::Nil(NilKind::Empty),
                );
                state.stack[a + i] = val;
            }
            state.truncate_live(a + n);
            state.set_mret_end(a + n);
        }

        // 同步 state.top：poscall 后栈顶 = 结果末尾
        // 对应 C Lua poscall 中 L->top.p = ci->func.p + 1 + nresults

        // 对应 C 的 rethook: L->oldpc = pcRel(ci->u.l.savedpc, ci_func(ci)->p)
        // C 函数返回时，设置 oldpc 为 CALL 指令的 pc，这样下一条指令的
        // changedline 检查会正确判断行号是否变化
        state.hook_old_pc = state.pc as i32;
        state.pc += 1;
        Ok(())
    }

    fn op_tailcall<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        let a = Self::ra(base, inst);
        let mut b = opcodes::getarg_b(inst) as usize;
        // 对应 C 的 OP_TAILCALL:
        //   if (b != 0) L->top.p = ra + b;
        //   else b = cast_int(L->top.p - ra);
        // 必须用 state.top 而非 stack.len(): smart_clear_stack 可能不截断 Vec,
        // stack.len() > top 时会多读 stale 栈元素 (MULTRET 参数场景, 如 return f(g()))。
        // b != 0 时设置 top 供后续 BuiltinFn 分支的 nargs 计算使用。
        if b != 0 {
            state.top = a + b;
        } else {
            b = state.mret_payload_end(a).saturating_sub(a);
        }
        state.pc = pc - 1;

        // 对应 C 的 OP_TAILCALL: if (TESTARG_k(i)) luaF_closeupval(L, base);
        // K 标志位表示可能有 open upvalues,必须在移动栈数据之前关闭,
        // 否则 open upvalue 指向的栈位置会被覆盖,导致 upvalue 值错误
        // (如 Z combinator 中 a 的 upvalue le 被尾调用的参数覆盖)
        if opcodes::testarg_k(inst) {
            // 对应 C 的 OP_TAILCALL: 先把 L->top 抬到 ci->top 再 luaF_close，
            // 避免 __close 调用帧覆盖仍被开 upvalue 引用的寄存器
            let saved_top = state.top;
            let floor = state.frame_floor();
            if saved_top < floor {
                state.top = floor;
            }
            match crate::func::close(state, state.base, 0, 0) {
                Ok(()) => state.top = saved_top,
                Err(e) => return Err(e),
            }
        }

        // perf: pure BuiltinFn 快速路径 (同 op_call) — close 之后判断。
        // 成功时跳过 __call 循环 + TValue clone + CallInfoEntry push/pop;
        // 结果留在栈上由后续 RETURN 调整 (对应 C precallC + poscall 由 RETURN 执行)。
        // BuiltinFn 是 Copy, 提取后结束栈借用, 再调用避免借用冲突。
        let pure_bf: Option<crate::objects::BuiltinFn> = {
            let func_at_a = Self::read_stack_state(state, a);
            match func_at_a {
                TValue::BuiltinFn(bf) if state.hook_mask & 3 == 0 && bf.is_pure() => Some(*bf),

                _ => None,
            }
        };
        if let Some(bf) = pure_bf {
            let nargs = if b == 0 {
                state.mret_payload_end(a).saturating_sub(a + 1)
            } else {
                b.saturating_sub(1)
            };
            state.top = a + 1 + nargs; // 见 BuiltinFn 臂: 调用前压回实参末尾
            match (bf.call_target())(state, a, nargs, -1) {
                Ok(()) => {
                    state.pc += 1;
                    return Ok(Next::Continue);
                }
                Err(VmError::Yield(values)) => {
                    // 防御: 被误标 pure 的函数 yield — 补推 entry 后传播
                    state.call_info.push(crate::state::CallInfoEntry::full(
                        true,
                        None,
                        a + 1,
                        a,
                        state.pc,
                        Some(bf.name_str()),
                        "function",
                        state.proto_flag,
                        state.nextraargs,
                    ));
                    return Err(VmError::Yield(values));
                }
                Err(e) => {
                    // 补推 CallInfoEntry 供 traceback/getinfo 读取
                    state.call_info.push(crate::state::CallInfoEntry::full(
                        true,
                        None,
                        a + 1,
                        a,
                        state.pc,
                        Some(bf.name_str()),
                        "function",
                        state.proto_flag,
                        state.nextraargs,
                    ));
                    return Err(e);
                }
            }
        }

        let mut func_val = Self::read_stack_state(state, a).clone();

        // __call 元方法支持 — 对应 C 的 luaT_tryfuncTM + precall 的 goto retry
        // (同 op_call 的处理,循环解析 __call 链,处理嵌套 __call 表)
        // MAX_CCMT = 0xf (15): 对应 C 的 4 位计数器,超过 15 层时报 "too long"
        let mut chain_len: usize = 0;
        loop {
            if let TValue::Table(ref t) = func_val {
                let mt_opt = t.get_metatable();
                let call_fn = mt_opt.as_ref().and_then(|mt| {
                    let call_key = state.intern_str("__call");
                    mt.get(&call_key)
                });
                if let Some(call_fn) = call_fn {
                    // 对应 C 的 luaT_tryfuncTM: 在 a 处插入 __call, 原有值及参数右移一位
                    state.ensure_scratch_to(state.top + 1);
                    // 右移范围止于**实参末尾** (C 的 L->top), 不能用 state.top —— 新模型下
                    // state.top 是帧寄存器上界(远大于实参末尾), 会把死寄存器一并搬动。
                    // 实参末尾: b==0 取多返回值产出末尾, 否则 a+b。
                    let args_end = if b == 0 {
                        state.mret_payload_end(a)
                    } else {
                        a + b
                    };
                    if args_end + 1 > state.stack.len() {
                        state.ensure_scratch_to(args_end + 1);
                    }
                    state.stack[a..args_end + 1].rotate_right(1);
                    state.stack[a] = call_fn.clone();
                    if b == 0 {
                        // 插入的 self 使实参末尾右移一位 (对应 C 的 `L->top.p++`); 只动
                        // 产出末尾, 不动 state.top —— 后者是 C 帧内 lua_gettop 的依据。
                        state.set_mret_end(args_end + 1);
                    } else {
                        state.top = args_end + 1;
                    }
                    if b > 0 {
                        b += 1;
                    }
                    // 对应 C: if ((status & MAX_CCMT) == MAX_CCMT) luaG_runerror(...)
                    if chain_len >= MAX_CALL_CHAIN {
                        return Err(VmError::RuntimeError("'__call' chain too long".to_string()));
                    }
                    chain_len += 1;
                    func_val = call_fn;
                    continue;
                }
                let type_name = state.typename(func_val.ty());
                return Err(VmError::RuntimeError(call_error_message(state, &type_name)));
            }
            break;
        }

        match func_val {
            TValue::LClosure(closure) => {
                // 用 state.top 而非 stack.len(): smart_clear_stack 可能不截断 Vec,
                // stack.len() > top 时会多读 stale 栈元素 (MULTRET 参数场景)。
                // 对应 C: b = cast_int(L->top.p - ra) (已在上方计算 b)
                let nargs_total = b;
                let fsize = closure.proto.max_stack_size as usize;
                let nfixparams = closure.proto.num_params as usize;
                let nargs = nargs_total.saturating_sub(1);
                // 本帧函数槽（被调函数下移到此处，复用当前帧的 ci）
                let func_slot = state.cur_func();
                let proto_is_vararg = closure.proto.is_vararg();
                // 提前提取 proto 和闭包引用，使后续可以 move closure（而非 clone）
                // perf: 消除 CallInfoEntry.closure 的 Box 堆分配
                let proto = Rc::clone(&closure.proto);
                let callee_closure = closure.clone();

                for i in 0..nargs_total {
                    let src = a + i;
                    let dst = func_slot + i;
                    if dst < state.top {
                        state.stack[dst] = std::mem::take(&mut state.stack[src]);
                    }
                }

                // 尾调用复用当前帧: proto 视图派生自 closure（下方 state.closure 赋值），无需重载
                state.pc = 0;
                state.num_params = proto.num_params;
                state.is_vararg = proto.is_vararg();
                state.proto_flag = proto.flag;
                state.nextraargs = 0;
                // 关键: 将闭包的上值转移到 state，供 GETUPVAL/SETUPVAL 使用
                // 安全: proto / closure 在此之后立即释放 —— 本臂尾部的 call hook 等
                // 可能 raise 的路径不得再持有 Rc 克隆 (longjmp / panic 跳过本帧即泄漏)。
                state.closure = Some(callee_closure);
                drop(proto);
                state.tbc_list = None;

                // 对应 C 的 ci->callstatus |= CIST_TAIL
                // 标记当前 CallInfoEntry 为尾调用，供 debug.getinfo(1).istailcall 读取。
                // 薄条目: 只翻 is_tailcall 位 —— closure 经 stack[frame.func] 派生,
                // 尾调参数已移到 func_slot, 派生自然得到尾调闭包; Full 条目 (如 pcall
                // 入口条目) 显式更新 closure。
                match state.call_info.last_mut() {
                    Some(crate::state::CallInfoEntry::Lua { is_tailcall, .. }) => {
                        *is_tailcall = true;
                    }
                    // 元方法条目: 尾调用标记不支持就地翻转 → 物化为 Full 再标记
                    Some(e @ crate::state::CallInfoEntry::Meta { .. }) => {
                        let mut full = crate::state::materialize_entry_slices(
                            &state.stack,
                            &state.call_stack,
                            e,
                        );
                        full.is_tailcall = true;
                        full.closure = Some(closure);
                        *e = crate::state::CallInfoEntry::Full(Box::new(full));
                    }
                    Some(crate::state::CallInfoEntry::Full(f)) => {
                        f.is_tailcall = true;
                        f.closure = Some(closure);
                    }
                    None => {
                        drop(closure);
                    }
                }
                // 对应 C 的 luaD_hookcall: L->oldpc = 0
                // 新函数的 oldpc 设为 0，第一条指令会触发 line hook
                state.hook_old_pc = 0;

                // 对应 C 的 luaD_pretailcall: `ci->top.p = func + 1 + fsize`
                // 本帧复用（`ci.func` 即 func_slot 不变，只有 top 随新函数重算），
                // VARARGPREP 之后再按 totalargs 上移。
                // floor 化: pcall 窗口内的入口帧（尾调发生在被保护函数自身）没有
                // ci 记录 — last() 是外层帧, 不得改写其 top。
                if state.call_stack.len() > state.call_stack_barrier() {
                    if let Some(ci) = state.call_stack.last_mut() {
                        ci.top = (func_slot + 1 + fsize) as u32;
                    }
                }
                state.lua_frame_ceiling = func_slot + 1 + fsize;

                if proto_is_vararg {
                    // vararg 函数: 截断栈到实际参数末尾，VARARGPREP 会处理
                    state.truncate_live(func_slot + 1 + nargs);
                    // 设置 state.top 供 VARARGPREP 计算 totalargs (对应 C 的 L->top = ra + b)。
                    // 先抬 top 再补缺失定参: 补 nil 写的是帧内寄存器, 必须落在 live top
                    // 之内 (放宽写边界不是解 —— 见 write_stack_state 的不变量说明)。
                    state.top = func_slot + 1 + nargs.max(nfixparams);
                    for i in nargs..nfixparams {
                        Self::write_stack_state(
                            state,
                            func_slot + 1 + i,
                            TValue::Nil(NilKind::Strict),
                        );
                    }
                    state.reset_mret(); // 新帧 (尾调用, C: precall 重设 L->top)
                                        // call hook 对 vararg 函数在 VARARGPREP 中触发 (tail call 事件)
                } else {
                    let frame_end = func_slot + 1 + fsize;
                    // 对应 C 的 ci->top = ci->func.p + 1 + p->maxstacksize
                    // 截断栈到帧末尾,丢弃尾调用遗留的额外元素
                    // (如 __call 链产生的中间表),防止栈无限增长导致 O(n^2) 卡死
                    if state.top > frame_end {
                        state.truncate_live(frame_end);
                    }
                    while state.top < frame_end {
                        state.push_nil();
                    }
                    for i in nargs..nfixparams {
                        state.stack[func_slot + 1 + i] = TValue::Nil(NilKind::Strict);
                    }
                    // 设置 state.top 为帧末尾 (对应 C 的 L->top = ci->top)
                    state.top = frame_end;
                    state.lua_frame_ceiling = frame_end;
                    // 对应 C 的 startfunc -> luaG_tracecall -> luaD_hookcall:
                    // 非 vararg 尾调用触发 "tail call" hook (CIST_TAIL 已设置)
                    if state.hook_mask & 1 != 0 {
                        // LUA_MASKCALL
                        Self::call_hook(state, "tail call", -1, None, 1, nfixparams as i32)?;
                    }
                }
                Ok(Next::Continue)
            }
            TValue::LCFn(lcf) => {
                // TAILCALL C 函数: 调用后结果放在 a 位置，后续 RETURN 指令处理返回
                Self::call_c_function(state, a, b, 0, lcf.func)?;
                Ok(Next::Continue)
            }
            TValue::CClosure(cc) => {
                // 安全: 同 op_call_generic —— 调用前释放闭包引用 (被调 C 函数内的
                // raise 会跳过本帧, 持有 Rc 即泄漏)。
                let f = cc.f;
                drop(cc);
                Self::call_c_function(state, a, b, 0, f)?;
                Ok(Next::Continue)
            }
            TValue::BuiltinFn(_) | TValue::RustClosure(_) => {
                // TAILCALL Rust 原生函数: 调用后结果放在 a 位置，后续 RETURN 处理返回
                // 对应 C 的 luaD_callnoyield + precallC + poscall（nresults=-1 由 RETURN 调整）
                let nargs = if b == 0 {
                    state.mret_payload_end(a).saturating_sub(a + 1)
                } else {
                    b.saturating_sub(1)
                };

                // perf: pure 快速路径 (同 op_call) — 成功时跳过 CallInfoEntry
                // push/pop 与 name_str()。TAILCALL 的 nresults 恒为 -1 (由后续
                // RETURN 调整), pure 函数成功时结果已在栈上, 直接放行。

                let (func, name) = match &func_val {
                    TValue::BuiltinFn(bf) => (bf.call_target(), bf.name_str()),
                    TValue::RustClosure(rc) => (rc.func, rc.name_str()),
                    _ => unreachable!(),
                };
                // 安全: 同 op_call_generic —— 被调函数内的 raise 会跳过本帧, 持有
                // RustClosure 的 Rc 克隆即泄漏 (被调函数经栈槽 a 读自己的 upvalues)。
                drop(func_val);
                // 推入 CallInfoEntry（与 op_call 一致，但 nresults=-1 表示 MULTRET，
                // 由后续 RETURN 指令根据返回值数量调整）
                let c_name = name;
                let c_namewhat: &'static str = "function";
                state.call_info.push(crate::state::CallInfoEntry::full(
                    true,
                    None,
                    a + 1,
                    a,
                    state.pc,
                    Some(c_name),
                    c_namewhat,
                    state.proto_flag,
                    state.nextraargs,
                ));
                // 对应 C 的 luaG_tracecall -> luaD_hookcall: 触发 call hook
                if state.hook_mask & 1 != 0 {
                    // LUA_MASKCALL
                    Self::call_hook(state, "tail call", -1, Some(a + 1), 1, nargs as i32)?;
                }
                let dispatch_result = func(state, a, nargs, -1);

                let is_yield = matches!(&dispatch_result, Err(VmError::Yield(_)));
                let is_error = dispatch_result.is_err();
                if !is_yield && !is_error {
                    state.call_info.pop();
                }

                // 对应 C 的 luaD_poscall -> rethook: 触发 return hook
                // 必须处理 pending_return_adjust，否则推迟的调整会被后续 op_call 错误执行
                if state.hook_mask & 2 != 0 {
                    // LUA_MASKRET
                    let (ftransfer, nres) = match state.pending_return_adjust {
                        Some((_, _, n_actual, first_result_pos)) => {
                            ((first_result_pos as i32) - (a as i32), n_actual as i32)
                        }
                        None => (1, 0),
                    };
                    let saved_pending = state.pending_return_adjust.take();
                    state.call_info.push(crate::state::CallInfoEntry::full(
                        true,
                        None,
                        a + 1,
                        a,
                        state.pc,
                        Some(c_name),
                        c_namewhat,
                        state.proto_flag,
                        state.nextraargs,
                    ));
                    Self::call_hook(state, "return", -1, Some(a + 1), ftransfer, nres)?;
                    state.call_info.pop();
                    state.pending_return_adjust = saved_pending;
                }

                // 执行待定的返回值调整
                if !is_yield {
                    state.finish_pending_adjust();
                    // 记录产出末尾 (C 的 `L->top = res + nres`); 见 call_pure_builtin 处的说明
                    state.set_mret_end(state.top);
                }

                dispatch_result?;

                // 对应 C 的 rethook: C 函数返回时设置 oldpc
                state.hook_old_pc = state.pc as i32;
                state.pc += 1;
                Ok(Next::Continue)
            }
            other => {
                // 非可调用对象: 抛出 "attempt to call a {type} value" 错误
                // 对应 C 的 luaG_callerror (同 op_call)
                let type_name = state.typename(other.ty());
                Err(VmError::RuntimeError(call_error_message(state, &type_name)))
            }
        }
    }

    fn op_return<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        let a = Self::ra(base, inst);
        let n = opcodes::getarg_b(inst) as i32 - 1;
        let nresults = if n < 0 {
            // perf: 用 state.top 而非 state.stack.len() — smart_clear_stack 不截断 Vec 时
            // stack.len() > top, 用 top 才能正确计算 MULTRET 返回值数
            state.mret_payload_end(a).saturating_sub(a)
        } else {
            n as usize
        };
        state.pc = pc - 1;
        // C 在 OP_RETURN 里把 `L->top = ra + n` (isIT 时 = 解析出的实际个数) —— 这是
        // 该帧的「返回栈顶」, 关闭 to-be-closed / return hook / poscall 都按它算。本实现
        // 用 `mret_end` 承载这个语义, 且**必须在此刻写入**: 随后触发的 __close 若 yield,
        // continuation 重新执行本指令时要靠它取回正确的 MULTRET 个数 (实测 locals.lua 的
        // `table.pack(co())` 在 close-yield 后返回 0 个值 —— 捕获到的是别的指令残留值)。
        state.set_mret_end(a + nresults);

        // perf: 快速路径 — 保护栈顶对本帧返回不可能生效且无 open upvalue 时,
        // 跳过 3 个 continuation 检查 (is_metamethod_return / finish_close_continuation /
        // try_finish_pcall_return 各做一次 pcall_protection_stack.last() Vec 访问)。
        // 注意: 保护栈非空 ≠ 需要检查 —— bench 常被外层 pcall 包住, 此时栈非空但
        // 被保护帧在更外层; 三者都要求 `func_idx + 1 == base`, 故用
        // [`Self::protection_adjacent`] 一次判定。
        if !Self::protection_adjacent(state) && !Self::need_close_upvals(state, state.base) {
            state.g_mut().twups_linked = false;
            // 直接走 call_stack.pop() 主路径 (下方代码)
            return Self::op_return_finish(state, a, nresults);
        }

        // 元方法 continuation 检查 (在 call_stack.pop() 之前)
        // resume 后 call_stack 不为空 (包含调用者帧)，所以必须在 pop 之前检查
        // 对应 C Lua 的 luaV_finishOp + unroll 机制
        // perf: 先用 is_metamethod_return 检查 (只读 state), 仅 is_mm=true 才 clone
        // (主路径 is_mm=false, 完全避免 clone TValue, 节省 ~15% 热点)
        if Self::is_metamethod_return(state) {
            let result_val = state.stack.get(a).cloned();
            if Self::try_finish_metamethod(state, result_val)? {
                return Ok(None); // 元方法 continuation 已处理，继续循环
            }
        }

        // close continuation 检查 (在 close 之前)
        // __close 函数返回时检测 is_close_continuation 的 PcallProtection
        // 恢复 close 调用者的执行上下文，重新执行 OP_RETURN/OP_CLOSE
        // 对应 C Lua 的 luaV_finishOp 对 OP_RETURN/OP_CLOSE 的 savedpc-- 机制
        if Self::finish_close_continuation(state)? {
            return Ok(None);
        }

        // 先关闭 TBC 变量和 upvalues（在 call_stack.pop() 之前）
        // 对应 C 的 OP_RETURN: luaF_close (line 1774) 在 luaD_poscall (line 1781) 之前执行
        // close yield 时不 pop call_stack，resume 后重新执行 OP_RETURN（对应 C 的 savedpc--）
        // perf: 快速路径 — 无 open upvalue 时跳过 close() 函数调用开销 (1.34%)
        Self::close_or_skip(state)?;
        // pcall 保护函数返回检查 (在 call_stack.pop() 之前)
        // yield 穿过 pcall 后 resume 继续执行，被保护函数返回时应由
        // finish_pcall_return 恢复 pcall 调用者状态，而非弹出外层帧
        if Self::try_finish_pcall_return(state, nresults, a)? {
            return Ok(None);
        }
        Self::op_return_finish(state, a, nresults)
    }

    /// op_return / op_return1 的共享收尾: pop call_stack 恢复调用者状态
    /// perf: 从 op_return 快速路径直接调用, 避免重复 pcall_protection_stack 检查
    #[inline]
    fn op_return_finish<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        nresults: usize,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        // return hook 将在帧弹出后触发 —— 帧弹出后栈顶 Lua 薄条目的 frame_idx
        // 将失效（旧实现字段烘焙在条目中不受影响）。先物化为自包含条目，
        // hook 期间 getinfo/traceback 才能解析该帧。
        if state.hook_mask & 2 != 0 {
            if let Some(e) = state.call_info.last_mut() {
                if matches!(e, crate::state::CallInfoEntry::Lua { .. }) {
                    *e = crate::state::CallInfoEntry::Full(Box::new(
                        crate::state::materialize_entry_slices(&state.stack, &state.call_stack, e),
                    ));
                }
            }
        }
        // floor 化 pop 守卫: pcall 窗口内触底（入口帧返回）不弹外层帧 ——
        // 外层帧归调用者链所有, 由 finish_pcall_return / pcall_impl 按 floor 截断。
        let popped = if state.call_stack.len() > state.call_stack_barrier() {
            state.call_stack.pop()
        } else {
            None
        };
        if let Some(frame) = popped {
            // 递减 C 调用深度 (对应 op_call 中递增的 n_ccalls)
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            // 结果落点 = 调用者槽位（C 的 `ci->func.p - delta`，变参帧下 ≠ `ci->func.p`）
            let return_base = frame.return_base as usize;
            // 元方法直调帧 (META_NUM_RESULTS): 恒 1 个结果落在 return_base
            // (调用者寄存器, 可低于本帧 func 槽); return_pc = 被中断指令 + 1,
            // 上方已按 frame.return_pc 恢复 — 被中断的 MMBIN/GET* 等由此自然
            // 跳过 (对应 C 的 luaV_finishOp)
            let is_meta = frame.num_results == META_NUM_RESULTS;
            let num_results = if is_meta { 1 } else { frame.num_results };
            // 对应 C 的 rethook: 触发 return hook (在 close 之后, 弹出 call_info 之前)
            // C 的 OP_RETURN: luaF_close 先执行 (可能设置 hook), 然后 luaD_poscall 触发 rethook
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                let ftransfer = (a as i32) - (state.base as i32) + 1;
                Self::call_hook(state, "return", -1, None, ftransfer, nresults as i32)?;
            }
            // close 成功: 弹出 call_info (对应 C 的 luaD_poscall: L->ci = L->ci->previous)
            state.call_info.pop();
            // perf: 直接在栈上 move 结果, 避免中间 Vec 分配
            // 旧实现: Vec::new() + push(take) + 再写回目标位置 → 1 次 malloc + N 次 push
            // 新实现: 先 resize 目标区间, 用 mem::take 直接从源位置移到目标位置
            state.base = frame.base as usize;
            state.pad_frame_scratch();
            state.pc = frame.return_pc as usize;
            state.num_params = frame.num_params;
            state.is_vararg = frame.is_vararg;
            state.proto_flag = frame.proto_flag;
            state.nextraargs = frame.nextraargs;
            state.closure = frame.caller_closure;
            state.tbc_list = crate::objects::tbc_from_u32(frame.tbc_list);
            // 对应 C 的 rethook: L->oldpc = pcRel(ci->u.l.savedpc, ci_func(ci)->p)
            // C 的 pcRel 宏为 (cast_int((pc) - (p)->code) - 1)，有 -1 偏移
            // state.pc = frame.return_pc = CALL 指令的下一条 (pc+1)
            // 因此 oldpc 应为 (pc+1) - 1 = pc，即 CALL 指令本身的索引
            state.hook_old_pc = state.pc as i32 - 1;

            // perf: fast_resize_stack_nil 代替 Vec::resize, 减少 10.52% resize 开销
            if num_results >= 0 {
                let target_len = return_base + num_results as usize;
                if state.stack.len() < target_len {
                    Self::fast_resize_stack_nil(state, target_len);
                }
            }
            // perf: 直接从源位置 take 到目标位置, 无需中间 Vec
            let copy_count = if num_results >= 0 {
                nresults.min(num_results as usize)
            } else {
                nresults
            };
            for i in 0..copy_count {
                let src = a + i;
                let dst = return_base + i;
                if src < state.top {
                    // 源位置在栈范围内: take 出来填 Nil(Empty), 写入目标位置
                    state.stack[dst] =
                        std::mem::replace(&mut state.stack[src], TValue::Nil(NilKind::Empty));
                } else {
                    state.stack[dst] = TValue::Nil(NilKind::Strict);
                }
            }
            if num_results >= 0 {
                // 剩余位置填 Nil(Strict) (期望返回值多于实际返回值)
                for i in copy_count..num_results as usize {
                    state.stack[return_base + i] = TValue::Nil(NilKind::Strict);
                }
                // perf: smart_clear_stack 不截断 Vec (当值全 trivial), 避免 write_stack_grow
                // 元方法帧: 清算边界 = 本帧 func 槽 (帧恒非变参, func 未被 VARARGPREP
                // 位移)。return_base 是调用者寄存器, 若按 return_base + nresults 清算
                // 会把调用者 [return_base+1, func) 区间的活寄存器 (局部变量!) 一起清掉;
                // 而 [func, ...) 区间 (压入的 f/p1/p2 + 被调帧 scratch) 归本帧所有。
                if is_meta {
                    Self::clear_meta_frame(state, frame.func as usize, return_base);
                } else {
                    Self::smart_clear_stack(state, return_base + num_results as usize);
                }
            } else {
                // MULTRET: 截断到实际返回值末尾
                Self::smart_clear_stack(state, return_base + nresults);
            }
            Ok(None)
        } else {
            // 正常协程底部函数返回 / pcall 调用的函数返回
            // close 已在 if 分支前执行（幂等，upvalue 已关闭）
            // 对应 C 的 rethook: 触发 return hook (在 close 之后)
            // pcall 调用的 Lua 函数返回时也走此分支，需触发 return hook
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                let ftransfer = (a as i32) - (state.base as i32) + 1;
                Self::call_hook(state, "return", -1, None, ftransfer, nresults as i32)?;
            }
            // pcall 正常返回 continuation 检查
            // yield 穿过 pcall 后，pcall 的 C 函数栈帧被销毁，但保护状态保留。
            // 当被保护的 Lua 函数返回时，由此检查处理 pcall 的正常返回。
            if Self::finish_pcall_return(state, nresults, a)? {
                return Ok(None); // pcall continuation 已处理，继续循环
            }
            Ok(Some(VmResult::Return {
                nresults,
                result_base: a,
            }))
        }
    }

    fn op_return0<'a>(
        state: &mut LuaState<'a>,
        _inst: Instruction,
        pc: usize,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        state.pc = pc - 1;
        // perf: 快速路径 — 保护栈顶对本帧返回不可用生效且无 open upvalue 时
        // 跳过 continuation 检查 (见 op_return 注释 / [`Self::protection_adjacent`])
        if !Self::protection_adjacent(state) && !Self::need_close_upvals(state, state.base) {
            state.g_mut().twups_linked = false;
            return Self::op_return0_finish(state);
        }
        // 元方法 continuation 检查 (在 call_stack.pop() 之前)
        // resume 后 call_stack 不为空 (包含调用者帧)，所以必须在 pop 之前检查
        // 对应 C Lua 的 luaV_finishOp + unroll 机制
        // perf: 传 None 引用, 无 clone (op_return0 无返回值)
        if Self::try_finish_metamethod(state, None)? {
            return Ok(None); // 元方法 continuation 已处理，继续循环
        }
        // close continuation 检查 (在 close 之前)
        // __close 函数返回时检测 is_close_continuation 的 PcallProtection
        // 恢复 close 调用者的执行上下文，重新执行 OP_RETURN/OP_CLOSE
        // 对应 C Lua 的 luaV_finishOp 对 OP_RETURN/OP_CLOSE 的 savedpc-- 机制
        if Self::finish_close_continuation(state)? {
            return Ok(None); // 重新执行 OP_RETURN/OP_CLOSE
        }
        // 先关闭 TBC 变量和 upvalues（在 call_stack.pop() 之前）
        // 对应 C 的 OP_RETURN: luaF_close (line 1774) 在 luaD_poscall (line 1781) 之前执行
        // close yield 时不 pop call_stack，resume 后重新执行 OP_RETURN（对应 C 的 savedpc--）
        // perf: 快速路径 — 无 open upvalue 时跳过 close() 函数调用开销
        Self::close_or_skip(state)?;
        // pcall 保护函数返回检查 (在 call_stack.pop() 之前)
        if Self::try_finish_pcall_return(state, 0, state.base)? {
            return Ok(None);
        }
        Self::op_return0_finish(state)
    }

    /// op_return0 收尾: pop call_stack 恢复调用者状态
    /// perf: 从快速路径直接调用
    #[inline]
    fn op_return0_finish<'a>(
        state: &mut LuaState<'a>,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        // return hook 将在帧弹出后触发 —— 帧弹出后栈顶 Lua 薄条目的 frame_idx
        // 将失效（旧实现字段烘焙在条目中不受影响）。先物化为自包含条目，
        // hook 期间 getinfo/traceback 才能解析该帧。
        if state.hook_mask & 2 != 0 {
            if let Some(e) = state.call_info.last_mut() {
                if matches!(e, crate::state::CallInfoEntry::Lua { .. }) {
                    *e = crate::state::CallInfoEntry::Full(Box::new(
                        crate::state::materialize_entry_slices(&state.stack, &state.call_stack, e),
                    ));
                }
            }
        }
        // floor 化 pop 守卫 (见 op_return_finish)
        let popped = if state.call_stack.len() > state.call_stack_barrier() {
            state.call_stack.pop()
        } else {
            None
        };
        if let Some(frame) = popped {
            // 递减 C 调用深度 (对应 op_call 中递增的 n_ccalls)
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            // 结果落点 = 调用者槽位（C 的 `ci->func.p - delta`，变参帧下 ≠ `ci->func.p`）
            let return_base = frame.return_base as usize;
            // 元方法直调帧 (META_NUM_RESULTS): 期望 1 个结果 (元方法返回了 0 个值
            // → 结果槽填 nil), 清算边界 = 本帧 func 槽 (见 op_return_finish 注释)
            let is_meta = frame.num_results == META_NUM_RESULTS;
            let num_results = if is_meta { 1 } else { frame.num_results };
            // 对应 C 的 rethook: 触发 return hook (在 close 之后, 弹出 call_info 之前)
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                Self::call_hook(state, "return", -1, None, 0, 0)?;
            }
            // close 成功: 弹出 call_info (对应 C 的 luaD_poscall: L->ci = L->ci->previous)
            state.call_info.pop();
            state.base = frame.base as usize;
            state.pad_frame_scratch();
            state.pc = frame.return_pc as usize;
            state.num_params = frame.num_params;
            state.is_vararg = frame.is_vararg;
            state.proto_flag = frame.proto_flag;
            state.nextraargs = frame.nextraargs;
            state.closure = frame.caller_closure;
            state.tbc_list = crate::objects::tbc_from_u32(frame.tbc_list);
            // 对应 C 的 rethook: L->oldpc = pcRel(ci->u.l.savedpc, ci_func(ci)->p)
            state.hook_old_pc = state.pc as i32 - 1;
            // op_return0 返回 0 个值
            // perf: 用 smart_clear_stack 跳过 trivial TValue 的 drop_glue 且不截断 Vec
            // 必须覆写 return_base 位置: op_call 未清理 state.stack[a], 残留函数本身
            if num_results >= 0 {
                let target_len = return_base + num_results as usize;
                if state.stack.len() < target_len {
                    Self::fast_resize_stack_nil(state, target_len);
                }
                for i in 0..num_results as usize {
                    state.stack[return_base + i] = TValue::Nil(NilKind::Strict);
                }
                // 元方法帧: 清算边界 = 本帧 func 槽 (见 clear_meta_frame 注释)
                if is_meta {
                    Self::clear_meta_frame(state, frame.func as usize, return_base);
                } else {
                    Self::smart_clear_stack(state, target_len);
                }
            } else {
                // MULTRET: 必须清除到 return_base (0 个返回值)
                Self::smart_clear_stack(state, return_base);
            }
            Ok(None)
        } else {
            // 正常协程底部函数返回 / pcall 调用的函数返回
            // close 已在 if 分支前执行（幂等，upvalue 已关闭）
            // 对应 C 的 rethook: 触发 return hook (在 close 之后)
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                Self::call_hook(state, "return", -1, None, 0, 0)?;
            }
            // pcall 正常返回 continuation 检查 (nret=0)
            if Self::finish_pcall_return(state, 0, state.base)? {
                return Ok(None); // pcall continuation 已处理，继续循环
            }
            Ok(Some(VmResult::Return {
                nresults: 0,
                result_base: state.base,
            }))
        }
    }

    fn op_return1<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
        pc: usize,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        let a = Self::ra(base, inst);
        // 对应 C 的 OP_RETURN1: L->top = ra + 1 (寄存器槽位恒已初始化)
        state.top = a + 1;
        state.pc = pc - 1;
        // perf: 快速路径 — 保护栈顶对本帧返回不可用生效且无 open upvalue 时
        // 跳过 continuation 检查 (见 op_return 注释 / [`Self::protection_adjacent`])
        if !Self::protection_adjacent(state) && !Self::need_close_upvals(state, state.base) {
            state.g_mut().twups_linked = false;
            let val = std::mem::take(&mut state.stack[a]);
            return Self::op_return1_finish(state, a, val);
        }
        // perf: 元方法 continuation 检查在 take 之前, 仅 is_mm=true 才 clone
        // 旧实现: 先 take 再 clone 给 try_finish_metamethod → 多 1 次 clone+drop
        // 新实现: is_metamethod_return 只读检查, is_mm=true 才 clone+take
        if Self::is_metamethod_return(state) {
            let result_val = state.stack.get(a).cloned();
            if Self::try_finish_metamethod(state, result_val)? {
                return Ok(None); // 元方法 continuation 已处理，继续循环
            }
        }
        let val = if a < state.stack.len() {
            std::mem::take(&mut state.stack[a])
        } else {
            TValue::Nil(NilKind::Strict)
        };
        // close continuation 检查 (在 close 之前)
        // __close 函数返回时检测 is_close_continuation 的 PcallProtection
        // 恢复 close 调用者的执行上下文，重新执行 OP_RETURN/OP_CLOSE
        // 对应 C Lua 的 luaV_finishOp 对 OP_RETURN/OP_CLOSE 的 savedpc-- 机制
        if Self::finish_close_continuation(state)? {
            return Ok(None); // 重新执行 OP_RETURN/OP_CLOSE
        }
        // 先关闭 TBC 变量和 upvalues（在 call_stack.pop() 之前）
        // 对应 C 的 OP_RETURN: luaF_close (line 1774) 在 luaD_poscall (line 1781) 之前执行
        // close yield 时不 pop call_stack，resume 后重新执行 OP_RETURN（对应 C 的 savedpc--）
        // perf: 快速路径 — 无 open upvalue 时跳过 close() 函数调用开销
        Self::close_or_skip(state)?;
        // pcall 保护函数返回检查 (在 call_stack.pop() 之前)
        // 注意: val 已被 take，需要先放回栈，让 try_finish_pcall_return 能读到。
        // perf: 仅存在 pcall 保护帧时才需要写回 —— 否则这次 clone+写栈纯属浪费
        // (返回值紧接着由 op_return1_finish 写入 return_base)。
        if !state.pcall_protection_stack.is_empty() && a < state.top {
            state.stack[a] = val.clone();
        }
        if Self::try_finish_pcall_return(state, 1, a)? {
            return Ok(None);
        }
        Self::op_return1_finish(state, a, val)
    }

    /// op_return1 收尾: pop call_stack 恢复调用者状态
    /// perf: 从快速路径直接调用
    #[inline]
    fn op_return1_finish<'a>(
        state: &mut LuaState<'a>,
        a: usize,
        val: TValue<'a>,
    ) -> Result<Option<VmResult<'a>>, VmError<'a>> {
        // return hook 将在帧弹出后触发 —— 帧弹出后栈顶 Lua 薄条目的 frame_idx
        // 将失效（旧实现字段烘焙在条目中不受影响）。先物化为自包含条目，
        // hook 期间 getinfo/traceback 才能解析该帧。
        if state.hook_mask & 2 != 0 {
            if let Some(e) = state.call_info.last_mut() {
                if matches!(e, crate::state::CallInfoEntry::Lua { .. }) {
                    *e = crate::state::CallInfoEntry::Full(Box::new(
                        crate::state::materialize_entry_slices(&state.stack, &state.call_stack, e),
                    ));
                }
            }
        }
        // floor 化 pop 守卫 (见 op_return_finish)
        let popped = if state.call_stack.len() > state.call_stack_barrier() {
            state.call_stack.pop()
        } else {
            None
        };
        if let Some(frame) = popped {
            // 递减 C 调用深度 (对应 op_call 中递增的 n_ccalls)
            state.n_ccalls = state.n_ccalls.saturating_sub(1);
            // 结果落点 = 调用者槽位（C 的 `ci->func.p - delta`，变参帧下 ≠ `ci->func.p`）
            let return_base = frame.return_base as usize;
            // 元方法直调帧 (META_NUM_RESULTS): 恒 1 个结果落在 return_base,
            // 清算边界 = 本帧 func 槽 (见 op_return_finish 注释)
            let is_meta = frame.num_results == META_NUM_RESULTS;
            let num_results = if is_meta { 1 } else { frame.num_results };
            // 对应 C 的 rethook: 触发 return hook (在 close 之后, 弹出 call_info 之前)
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                let ftransfer = (a as i32) - (state.base as i32) + 1;
                Self::call_hook(state, "return", -1, None, ftransfer, 1)?;
            }
            // close 成功: 弹出 call_info (对应 C 的 luaD_poscall: L->ci = L->ci->previous)
            state.call_info.pop();
            state.base = frame.base as usize;
            state.pad_frame_scratch();
            state.pc = frame.return_pc as usize;
            state.num_params = frame.num_params;
            state.is_vararg = frame.is_vararg;
            state.proto_flag = frame.proto_flag;
            state.nextraargs = frame.nextraargs;
            state.closure = frame.caller_closure;
            state.tbc_list = crate::objects::tbc_from_u32(frame.tbc_list);
            // 对应 C 的 rethook: L->oldpc = pcRel(ci->u.l.savedpc, ci_func(ci)->p)
            state.hook_old_pc = state.pc as i32 - 1;
            // op_return1 返回 1 个值
            // perf: 用 fast_truncate_stack 跳过 trivial TValue 的 drop_glue
            if num_results >= 0 {
                let target_len = return_base + num_results as usize;
                if state.stack.len() < target_len {
                    Self::fast_resize_stack_nil(state, target_len);
                }
                // num_results >= 1 时写入 val; num_results == 0 时丢弃 val (drop 由赋值语句完成)
                if num_results >= 1 {
                    state.stack[return_base] = val;
                }
                // 剩余位置填 Nil (num_results > 1 时, 期望返回值多于实际返回值)
                for i in 1..num_results as usize {
                    state.stack[return_base + i] = TValue::Nil(NilKind::Strict);
                }
                // 元方法帧: 清算边界 = 本帧 func 槽 (不得清除调用者活寄存器)
                if is_meta {
                    Self::clear_meta_frame(state, frame.func as usize, return_base);
                } else {
                    Self::smart_clear_stack(state, target_len);
                }
            } else {
                // MULTRET: 把 val 放到 return_base
                if state.stack.len() < return_base + 1 {
                    Self::fast_resize_stack_nil(state, return_base + 1);
                }
                state.stack[return_base] = val;
                Self::smart_clear_stack(state, return_base + 1);
            }
            Ok(None)
        } else {
            // 正常协程底部函数返回 / pcall 调用的函数返回
            // close 已在 if 分支前执行（幂等，upvalue 已关闭）
            // 对应 C 的 rethook: 触发 return hook (在 close 之后)
            if state.hook_mask & 2 != 0 {
                // LUA_MASKRET
                let ftransfer = (a as i32) - (state.base as i32) + 1;
                Self::call_hook(state, "return", -1, None, ftransfer, 1)?;
            }
            // 把返回值放到本帧函数槽（入口帧没有 ci 记录，此时 = base - 1）
            let result_base = state.cur_func();
            if state.base > 0 && result_base < state.top {
                state.stack[result_base] = val;
            }
            // pcall 正常返回 continuation 检查 (nret=1)
            if Self::finish_pcall_return(state, 1, result_base)? {
                return Ok(None); // pcall continuation 已处理，继续循环
            }
            // 多返回值交接: 结果末尾 = result_base + 1 (live top 保持调用者帧上界)
            state.set_mret_end(result_base + 1);
            state.top = state.frame_top();
            Ok(Some(VmResult::Return {
                nresults: 1,
                result_base,
            }))
        }
    }

    // ---- 循环 ----

    #[inline]
    fn op_forloop<'a>(
        drop_queue: &mut Vec<TValue<'a>>,
        stack: &mut [TValue<'a>],
        inst: Instruction,
        pc: usize,
    ) -> Next {
        let ra = opcodes::getarg_a(inst) as usize;
        let bx = opcodes::getarg_bx(inst);

        #[cfg(feature = "fast_unsafe")]
        let (count_val, step_val, idx_val) = unsafe {
            let p = stack.as_ptr().add(ra);
            (&*p, &*p.add(1), &*p.add(2))
        };
        #[cfg(not(feature = "fast_unsafe"))]
        let (count_val, step_val, idx_val) = (&stack[ra], &stack[ra + 1], &stack[ra + 2]);
        match (count_val, step_val, idx_val) {
            (TValue::Integer(i), TValue::Integer(step), TValue::Integer(idx)) => {
                // ra+1, ra+2 相邻槽; FORPREP 保证三槽均为 Integer
                let count = *i as LuaUnsigned;
                let step = *step as LuaUnsigned;
                let idx = *idx as LuaUnsigned;

                if count > 0 {
                    Self::write_stack(
                        drop_queue,
                        stack,
                        ra,
                        TValue::Integer((count - 1) as LuaInteger),
                    );
                    let new_idx =
                        (idx as LuaUnsigned).wrapping_add(step as LuaUnsigned) as LuaInteger;
                    Self::write_stack(drop_queue, stack, ra + 2, TValue::Integer(new_idx));
                    // 回跳: pc 已 = cur+1, 目标 = cur+1-bx (对应 C 的 pc -= bx)
                    let target = ((pc as i32) - bx) as usize;
                    return Next::Jump(target);
                }
            }
            (TValue::Float(limit), TValue::Float(step), TValue::Float(idx)) => {
                let new_idx = idx + step;
                let should_continue = if *step > 0.0 {
                    new_idx <= *limit
                } else {
                    new_idx >= *limit
                };
                if should_continue {
                    Self::write_stack(drop_queue, stack, ra + 2, TValue::Float(new_idx));
                    let target = ((pc as i32) - bx) as usize;
                    return Next::Jump(target);
                }
            }
            _ => {} // pc 已 = cur+1 (循环头覆盖)
        }
        Next::Continue
    }

    fn op_forprep<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        state.pc = pc - 1;

        let init_val = Self::read_stack_state(state, ra).clone();
        let limit_val = Self::read_stack_state(state, ra + 1).clone();
        let step_val = Self::read_stack_state(state, ra + 2).clone();

        match (&init_val, &step_val) {
            (TValue::Integer(init_i), TValue::Integer(step_i)) => {
                if *step_i == 0 {
                    return Err(VmError::RuntimeError("'for' step is zero".into()));
                }
                // 对应 C 的 forlimit: 将 limit 转为整数
                // 返回 Ok(Some(i)) = 成功, Ok(None) = 跳过循环 (超范围), Err(()) = 转换失败
                let limit_i = match Self::forlimit(&limit_val, *step_i) {
                    Ok(Some(i)) => i,
                    Ok(None) => {
                        let bx = opcodes::getarg_bx(inst);
                        state.pc = ((state.pc as i32) + bx + 2) as usize;
                        return Ok(());
                    }
                    Err(()) => {
                        let what = match &limit_val {
                            TValue::LongStr(_) | TValue::ShortStr(_) => "string",
                            _ => "value",
                        };
                        return Err(VmError::RuntimeError(format!(
                            "bad 'for' limit (number expected, got {})",
                            what
                        )));
                    }
                };

                let skip = if *step_i > 0 {
                    *init_i > limit_i
                } else {
                    *init_i < limit_i
                };
                if skip {
                    let bx = opcodes::getarg_bx(inst);
                    state.pc = ((state.pc as i32) + bx + 2) as usize;
                    return Ok(());
                }
                let count: LuaUnsigned = if *step_i > 0 {
                    let diff = (limit_i as LuaUnsigned).wrapping_sub(*init_i as LuaUnsigned);
                    let step_u = *step_i as LuaUnsigned;
                    if step_u == 1 {
                        diff
                    } else {
                        diff / step_u
                    }
                } else {
                    let diff = (*init_i as LuaUnsigned).wrapping_sub(limit_i as LuaUnsigned);
                    // 'step + 1' 避免对 MIN_INTEGER 取负 (C: l_castS2U(-(step + 1)) + 1u)
                    let step_u = ((-(*step_i + 1)) as LuaUnsigned).wrapping_add(1);
                    diff / step_u
                };
                let saved_init = *init_i;
                let saved_step = *step_i;
                Self::write_stack_state(state, ra, TValue::Integer(count as LuaInteger));
                Self::write_stack_state(state, ra + 1, TValue::Integer(saved_step));
                Self::write_stack_state(state, ra + 2, TValue::Integer(saved_init));
            }
            _ => {
                // 浮点分支: 对应 C 的 tonumber 转换 (含字符串)
                let limit_f = match to_number(&limit_val) {
                    Some(f) => f,
                    None => {
                        return Err(VmError::RuntimeError(format!(
                            "bad 'for' limit (number expected, got {})",
                            obj_type_name(state, &limit_val)
                        )))
                    }
                };
                let step_f = match to_number(&step_val) {
                    Some(f) => f,
                    None => {
                        return Err(VmError::RuntimeError(format!(
                            "bad 'for' step (number expected, got {})",
                            obj_type_name(state, &step_val)
                        )))
                    }
                };
                let init_f = match to_number(&init_val) {
                    Some(f) => f,
                    None => {
                        return Err(VmError::RuntimeError(format!(
                            "bad 'for' initial value (number expected, got {})",
                            obj_type_name(state, &init_val)
                        )))
                    }
                };

                if step_f == 0.0 {
                    return Err(VmError::RuntimeError("'for' step is zero".into()));
                }
                let skip = if step_f > 0.0 {
                    limit_f < init_f
                } else {
                    init_f < limit_f
                };
                if skip {
                    let bx = opcodes::getarg_bx(inst);
                    state.pc = ((state.pc as i32) + bx + 2) as usize;
                    return Ok(());
                }
                Self::write_stack_state(state, ra, TValue::Float(limit_f));
                Self::write_stack_state(state, ra + 1, TValue::Float(step_f));
                Self::write_stack_state(state, ra + 2, TValue::Float(init_f));
            }
        }

        state.pc += 1;
        Ok(())
    }

    /// 对应 C 的 forlimit: 将 limit 转为整数 (整数循环分支用)
    /// 返回 Ok(Some(i)) = 转换成功, Ok(None) = 超范围需跳过循环, Err(()) = tonumber 失败
    fn forlimit<'a>(lim: &TValue<'a>, step: LuaInteger) -> Result<Option<LuaInteger>, ()> {
        let mode = if step < 0 {
            F2IMode::Ceil
        } else {
            F2IMode::Floor
        };
        // 1. luaV_tointeger: integer/float (不转字符串)
        if let Some(i) = to_integer_ns(lim, mode) {
            return Ok(Some(i));
        }
        // 2. tonumber (转字符串/其他)
        let f = to_number(lim).ok_or(())?;
        // 3. float_to_integer
        if let Some(i) = float_to_integer(f, mode) {
            return Ok(Some(i));
        }
        // 4. 超范围: f 超出整数范围
        if f > 0.0 {
            if step < 0 {
                Ok(None)
            } else {
                Ok(Some(MAX_INTEGER))
            }
        } else {
            if step > 0 {
                Ok(None)
            } else {
                Ok(Some(MIN_INTEGER))
            }
        }
    }

    fn op_tforprep<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        let tmp = Self::read_stack_state(state, ra + 2).clone();
        let closing = Self::read_stack_state(state, ra + 3).clone();
        let need_tbc = !closing.is_false();
        Self::write_stack_state(state, ra + 3, tmp);
        Self::write_stack_state(state, ra + 2, closing);
        if need_tbc {
            crate::func::new_tbc_upval(state, ra + 2)?;
        }
        let bx = opcodes::getarg_bx(inst);
        state.pc = ((state.pc as i32) + bx + 1) as usize;
        Ok(())
    }

    fn op_tforcall<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        let c = opcodes::getarg_c(inst) as usize;
        let f = Self::read_stack_state(state, ra).clone();
        let s = Self::read_stack_state(state, ra + 1).clone();
        let ctrl = Self::read_stack_state(state, ra + 3).clone();
        // perf: clone f 到 ra+3 (而非 move), 使 f 保留在局部变量中供后续 func_val 使用,
        // 省去一次 read_stack(ra+3).clone() 的栈访问 + 边界检查开销。
        Self::write_stack_state(state, ra + 3, f.clone());
        Self::write_stack_state(state, ra + 4, s);
        Self::write_stack_state(state, ra + 5, ctrl);

        let mut func_val = f;
        // 可调用表 (带 __call 元方法) 支持 — 对应 op_call 中的 luaT_tryfuncTM
        // string.gmatch 返回的迭代器是带 __call 的表,这里提取 __call 作为
        // 实际函数,原表作为 self 参数放到 ra+4,ra+5 保持 ctrl
        if let TValue::Table(t) = &func_val {
            if let Some(mt) = t.get_metatable() {
                let call_key = state.intern_str("__call");
                if let Some(call_fn) = mt.get(&call_key) {
                    let table_clone = func_val.clone();
                    Self::write_stack_state(state, ra + 4, table_clone);
                    Self::write_stack_state(state, ra + 3, call_fn.clone());
                    func_val = call_fn;
                }
            }
        }

        // 检查是否是 coroutine.wrap 返回的 RustClosure（由 RustClosure 分支自动派发）
        // wrap RustClosure 不需要特殊处理，op_tforcall 的 BuiltinFn/RustClosure 分支会处理

        // 对应 C 的 TFORCALL: 调用前 L->top = ra + 6 (func + 2 参数), 内建/C 函数
        // 经 get_arg / lua_tointegerx 读取实参时以 top 为界。
        state.ensure_scratch_to(ra + 6);
        state.top = ra + 6;

        match &func_val {
            TValue::LClosure(closure) => {
                // proto 视图派生自 closure（cur_proto），无需克隆 code/constants/protos
                let proto_num_params = closure.proto.num_params;
                let proto_is_vararg = closure.proto.is_vararg();
                let proto_flag = closure.proto.flag;
                let proto_max_stack = closure.proto.max_stack_size;

                // perf: caller_proto 延迟计算 (同 op_call), 从 state.stack[entry.func] 获取
                // "for iterator" name 由 compute_caller_info 从 TFORCALL opcode 检测
                // TFORCALL 的 C 操作数 = 实际结果数（与 OP_CALL 的 C = nresults+1 不同）
                let nresults = c as i32;
                let fsize = proto_max_stack as usize;
                let nfixparams = proto_num_params as usize;
                let nargs = 2;

                // cur_proto 派生自 closure: 帧不存 code/constants/protos
                state.call_stack.push(CallFrame {
                    // 被调迭代器帧身份：函数值被复制到 ra+3
                    func: (ra + 3) as u32,
                    base: state.base as u32,
                    top: (ra + 4 + fsize) as u32,
                    return_base: (ra + 3) as u32,
                    return_pc: (state.pc + 1) as u32,
                    num_results: nresults,
                    num_params: state.num_params,
                    is_vararg: state.is_vararg,
                    proto_flag: state.proto_flag,
                    nextraargs: state.nextraargs,
                    caller_closure: state.closure.clone(),
                    tbc_list: crate::objects::tbc_to_u32(state.tbc_list.take()),
                });

                // 推入调用栈信息 — Lua 帧薄条目 (与上方 CallFrame 同一次压入, 字段延迟派生)
                // "for iterator" name 由 compute_caller_info 从 caller_proto 的 TFORCALL opcode 实时检测
                state.call_info.push(crate::state::CallInfoEntry::Lua {
                    frame_idx: (state.call_stack.len() - 1) as u32,
                    is_tailcall: false,
                });

                state.base = ra + 4;
                state.pad_frame_scratch();
                state.pc = 0;
                state.num_params = proto_num_params;
                state.is_vararg = proto_is_vararg;
                state.proto_flag = proto_flag;
                state.nextraargs = 0;
                // 关键: 将闭包转移到 state，供 GETUPVAL/SETUPVAL 使用
                state.closure = Some(closure.clone());
                state.tbc_list = None;

                if proto_is_vararg {
                    // vararg 函数: truncate 到实际参数末尾 (对应 op_call 的 vararg 分支)
                    state.truncate_live(ra + 4 + nargs);
                    for i in nargs..nfixparams {
                        Self::write_stack_state(state, ra + 4 + i, TValue::Nil(NilKind::Strict));
                    }
                    // 关键: 设置 state.top — VARARGPREP 用 state.top 计算 totalargs
                    // 若不设置, state.top 保留上一次迭代的值 (可能很大),
                    // 导致 totalargs > 2, vararg 函数的 ... 包含多余的栈上残留值
                    state.top = ra + 4 + nfixparams;
                } else {
                    let frame_end = ra + 4 + fsize;
                    while state.top < frame_end {
                        state.push_nil();
                    }
                    for i in nargs..nfixparams {
                        state.stack[ra + 4 + i] = TValue::Nil(NilKind::Strict);
                    }
                    state.top = frame_end;
                }
                Ok(())
            }
            TValue::BuiltinFn(_) | TValue::RustClosure(_) => {
                // Rust 原生函数作为 TFORCALL 迭代器（如 ipairs/pairs 的迭代器、io.lines）
                // 处理方式与 op_call 的 BuiltinFn 分支一致：不推 CallFrame，只推
                // CallInfoEntry（用于 traceback）。迭代器函数（call_ipairs_aux /
                // call_next_iter）只通过 `a` 参数访问栈，不依赖 state.base，
                // 因此无需修改 state.base。
                let func = match func_val {
                    TValue::BuiltinFn(bf) => bf.call_target(),
                    TValue::RustClosure(rc) => rc.func,
                    _ => unreachable!(),
                };
                // TFORCALL 的 C 操作数 = 实际结果数（BuiltinFn 期望实际结果数，非 C 操作数约定）
                let nresults = c as i32;
                let nargs = 2;
                state.call_info.push(crate::state::CallInfoEntry::full(
                    true,
                    None,
                    ra + 4,
                    ra + 3,
                    state.pc,
                    Some("for iterator"),
                    "for iterator",
                    state.proto_flag,
                    state.nextraargs,
                ));
                let dispatch_result = func(state, ra + 3, nargs, nresults);
                let is_yield = matches!(&dispatch_result, Err(VmError::Yield(_)));
                if !is_yield {
                    state.call_info.pop();
                }
                dispatch_result?;
                state.finish_pending_adjust();
                state.pc += 1;
                Ok(())
            }
            TValue::CClosure(cc) => {
                // call_c_function 的 c 参数使用 C 操作数约定（nresults+1），
                // TFORCALL 的 C 操作数 = 实际结果数，故传 c + 1。
                // b = 3（2 个参数：state + control，+1 为 Lua 惯例）。
                // 不推 CallFrame、不修改 state.base：call_c_function 通过 api_func_base
                // 和 call_info 自管理，与 op_call 的 CClosure 分支一致。
                // 注意：call_c_function 内部已执行 state.pc += 1（指向 TFORLOOP），
                // 此处不再重复递增 PC，否则会跳过 TFORLOOP 导致循环体不执行。
                // 安全: 调用前释放函数值 (本处 match 的 scrutinee 是 &func_val, 借用
                // 使 func_val 活到函数末尾; 被调 C 函数内的 raise 会跳过本帧 → 泄漏)。
                let fp = cc.f;
                let owned = std::mem::replace(&mut func_val, TValue::Nil(NilKind::Strict));
                drop(owned);
                Self::call_c_function(state, ra + 3, 3, (c + 1) as i32, fp)?;
                state.finish_pending_adjust();
                Ok(())
            }
            TValue::LCFn(lcf) => {
                // 同 CClosure 分支：call_c_function 内部已递增 PC
                Self::call_c_function(state, ra + 3, 3, (c + 1) as i32, lcf.func)?;
                state.finish_pending_adjust();
                Ok(())
            }
            _ => {
                // 非可调用对象: 抛出 "attempt to call a {type} value" 错误
                let type_name = state.typename(func_val.ty());
                Err(VmError::RuntimeError(call_error_message(state, &type_name)))
            }
        }
    }

    fn op_tforloop<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        let control = Self::read_stack_state(state, ra + 3).clone();
        match control {
            TValue::Nil(_) => {
                state.pc += 1;
            }
            _ => {
                let bx = opcodes::getarg_bx(inst);
                state.pc = ((state.pc as i32) - bx + 1) as usize;
            }
        }
        Ok(())
    }

    fn op_setlist<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        let n = opcodes::getarg_vb(inst) as usize;
        let mut last = opcodes::getarg_vc(inst) as usize;
        if opcodes::testarg_k(inst) {
            let extra = opcodes::getarg_ax(state.cur_proto().code[state.pc + 1]);
            last += (extra as usize) * (1usize << opcodes::SIZE_VC);
            state.pc += 1;
        }

        // 对应 C: n = cast_uint(L->top.p - ra) - 1
        // 必须用 state.top 而非 state.stack.len(): smart_clear_stack 在 MULTRET 返回后
        // 可能不截断 Vec (待清除区域全是 trivial 类型时仅设 top), stack.len() > top,
        // 用 stack.len() 会多读 stale 栈元素 (如 packvalue 的局部变量 id)。
        let n_actual = if n == 0 {
            state.mret_payload_end(ra).saturating_sub(ra + 1)
        } else {
            n
        };
        last += n_actual;

        let table_val = Self::read_stack_state(state, ra);
        if let TValue::Table(ref table) = table_val {
            let t = table.clone();
            for i in 0..n_actual {
                let val = Self::read_stack_state(state, ra + 1 + i).clone();
                let pos = last - n_actual + i;
                state.table_set_int(&t, (pos + 1) as LuaInteger, val)?;
            }
            // 表可能已增长（array.push / hash.insert），更新 GC 估算大小
            if let Some(id) = t.data.borrow().gc_header.id() {
                unsafe { state.gc_mut().set_obj_size(id, t.mem_size()) };
            }
            // 表增长后检查是否需要 GC
            state.maybe_collect_gc();
            Self::write_stack_state(state, ra, TValue::Table(t));
        }
        state.pc += 1;
        Ok(())
    }

    fn op_closure<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        // C: OP_CLOSURE — 创建新闭包并初始化上值
        // 对应 C 源码:
        //   Proto *p = p->p[bx];
        //   int nup = p->sizeupvalues;
        //   for (i = 0; i < nup; i++) {
        //     if (p->upvalues[i].instack)
        //       upv[i] = luaF_findupval(L, base + p->upvalues[i].idx);
        //     else
        //       upv[i] = cl->upvals[p->upvalues[i].idx];
        //   }
        let ra = Self::ra(base, inst);
        let bx = opcodes::getarg_bx(inst) as usize;
        if bx < state.cur_proto().protos.len() {
            let proto = state.cur_proto().protos[bx].clone();
            let nup = proto.size_upvalues as usize;
            // perf: UpValVec 内联存储 (≤4 上值零堆分配), 直接内联进 LClosure 对象
            let mut upvals = UpValVec::with_capacity(nup);
            for i in 0..nup {
                if i < proto.upvalues.len() {
                    let desc = &proto.upvalues[i];
                    if desc.in_stack {
                        // 上值来自当前栈帧: 通过 find_upval 创建/查找 Open 上值
                        // 对应 C: upv[i] = luaF_findupval(L, base + p->upvalues[i].idx);
                        let stack_idx = state.base + desc.idx as usize;
                        let uv_idx = crate::func::find_upval(state, stack_idx)?;
                        let uv_ref = crate::func::upval_slot(state, uv_idx)
                            .expect("find_upval returns a live slot")
                            .clone();
                        upvals.push_ref(uv_ref);
                    } else {
                        // 上值来自外层闭包: 共享同一个 Rc<RefCell<UpVal>>
                        // 对应 C: upv[i] = cl->upvals[p->upvalues[i].idx];
                        let parent_idx = desc.idx as usize;
                        let parent_uv = state.closure_upvals().borrow().get(parent_idx).cloned();
                        match parent_uv {
                            Some(uv_ref) => upvals.push_ref(uv_ref),
                            None => upvals.push_val(
                                state,
                                UpVal::Closed {
                                    value: TValue::Nil(NilKind::Strict),
                                },
                            )?,
                        }
                    }
                } else {
                    upvals.push_val(
                        state,
                        UpVal::Closed {
                            value: TValue::Nil(NilKind::Strict),
                        },
                    )?;
                }
            }
            // GC: 在创建新闭包前检查 GC 阈值，回收不可达的旧闭包。
            // 对应 C Lua 的 luaC_checkGC（OP_CLOSURE 中调用 luaC_checkGC(L)）。
            state.maybe_collect_gc();
            // new_closure 完成「构造 + 对象块分配 + GC 登记 + id 写回」，
            // 登记使 gc_estimate 增长，让 maybe_collect_gc 的阈值检查能正常工作
            let closure = state.new_closure(proto, upvals)?;
            Self::write_stack_state(state, ra, TValue::LClosure(closure));
        }
        state.pc += 1;
        Ok(())
    }

    /// VARARG: 获取变参列表（对应 C 的 OP_VARARG + luaT_getvarargs）
    ///
    /// 指令格式: A B C k
    /// - A: 目标寄存器起始位置
    /// - C - 1: 需要的结果数（0 = MULTRET，取全部）
    /// - k 位 + B: 如果 k=1，B 是 vararg 表的寄存器偏移；否则无表（PF_VAHID 模式）
    fn op_vararg<'a>(
        state: &mut LuaState<'a>,
        base: usize,
        inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        let ra = Self::ra(base, inst);
        let c = opcodes::getarg_c(inst) as i32;
        let wanted: i32 = c - 1; // -1 = MULTRET
        let has_vatab = opcodes::testarg_k(inst);
        let vatab = if has_vatab {
            opcodes::getarg_b(inst) as usize
        } else {
            usize::MAX
        };

        if has_vatab {
            // PF_VATAB: 从 vararg 表取值
            // 表在 state.base + vatab（对应 C 的 ci->func.p + vatab + 1，因为 state.base = func + 1）
            let table_pos = state.base + vatab;
            // 只**借用**栈槽读标量 n: `ensure_scratch_to` 是扩容点, 失败会 raise
            // (longjmp / panic 跳过本帧) —— 此处持有 Table 的 Rc 克隆即泄漏。
            // 表的克隆推迟到扩容之后取 (元素读取期间目的寄存器可能覆盖该槽)。
            let nargs = if let TValue::Table(t) = &state.stack[table_pos] {
                match t.get(&(state.string_table.intern_value("n"))) {
                    Some(TValue::Integer(n)) => {
                        // 对应 C getnumargs: l_castS2U(n) > cast_uint(INT_MAX/2) 报错
                        if (n as LuaUnsigned) > (i32::MAX as LuaUnsigned) / 2 {
                            state.pc = pc - 1; // sync (C savepc): 错误行号需要当前指令
                            return Err(VmError::RuntimeError(
                                "vararg table has no proper 'n'".to_string(),
                            ));
                        }
                        n as usize
                    }
                    _ => {
                        state.pc = pc - 1; // sync (C savepc): 错误行号需要当前指令
                        return Err(VmError::RuntimeError(
                            "vararg table has no proper 'n'".to_string(),
                        ));
                    }
                }
            } else {
                0
            };
            let (touse, need_fill) = if wanted < 0 {
                (nargs, 0) // MULTRET
            } else {
                let w = wanted as usize;
                if w < nargs {
                    (w, 0) // 全部由调用者提供，不用填充
                } else {
                    (nargs, w - nargs) // 只填充缺少的
                }
            };

            state.ensure_scratch_to(ra + touse + need_fill + 1);
            // 先落 live top 到变参写出末尾 (对应 C 的 luaT_getvarargs: 写完
            // where+i 后置 L->top = where + wanted)。MULTRET 时写出区可以越过
            // 帧上界 (C 用 luaD_checkstack 保证空间, 之后由 OP_CALL/OP_RETURN
            // b==0 消费) —— 把 top 一并推过去, 保持「寄存器写 idx < live top」
            // 不变量, 而不是放宽写边界。
            if state.top < ra + touse + need_fill {
                state.top = ra + touse + need_fill;
            }
            // 扩容点已过: 取表克隆供元素读取 (此时再取, 即使 raise 也不再持有它)
            let table_val = state.stack[table_pos].clone();
            for i in 0..touse {
                let val = if let TValue::Table(t) = &table_val {
                    t.get_int((i + 1) as LuaInteger)
                        .unwrap_or(TValue::Nil(NilKind::Strict))
                } else {
                    TValue::Nil(NilKind::Strict)
                };
                Self::write_stack_state(state, ra + i, val);
            }
            for i in 0..need_fill {
                Self::write_stack_state(state, ra + touse + i, TValue::Nil(NilKind::Strict));
            }
            if wanted < 0 {
                // MULTRET (对应 C 的 `L->top = ra + nargs`): 记录给随后的
                // OP_CALL/OP_RETURN (b==0) / OP_SETLIST (c==0) 用 (见 mret_end)
                state.set_mret_end(ra + touse);
            }
        } else {
            // PF_VAHID: 从隐藏变参取值
            let nextra = state.nextraargs as usize;
            // 本帧函数槽（C 的 ci->func.p）
            let func = state.cur_func();
            // 上游不变式：变参区在本帧函数槽之下
            debug_assert!(func >= nextra);
            // 变参在 func - nextra .. func - 1
            let vararg_start = func - nextra;
            let is_multret = wanted < 0;
            let (touse, need_fill) = if is_multret {
                (nextra, 0) // MULTRET
            } else {
                let w = wanted as usize;
                if w < nextra {
                    (w, 0) // 全部由调用者提供，不用填充
                } else {
                    (nextra, w - nextra) // 只填充缺少的
                }
            };

            state.ensure_scratch_to(ra + touse + need_fill + 1);

            unsafe {
                let stack = state.stack.as_mut_ptr();
                let src = stack.add(vararg_start);
                let dst = stack.add(ra);

                // 0. 覆盖前释放目的槽旧值: 裸 memcpy 绕过了 write_stack 的
                //    old_slot_holds_ref → push_drop 引用计数路径, 不释放会泄漏
                //    (循环里重复调用变参函数时, 目的寄存器残留上次的 GC 值)。
                //    live 区 [ra, min(ra+touse, len)) 的旧引用值先 read+drop;
                //    pad 区 [len, end) 恒为 Nil, 无需处理。
                let old_len = state.stack.len();
                let overwrite_end = (ra + touse).min(old_len);
                for i in ra..overwrite_end {
                    let slot = stack.add(i);
                    if Self::old_slot_holds_ref(&*slot) {
                        drop(std::ptr::read(slot));
                    }
                }

                // 1. 批量位拷贝：touse 个 TValue。
                //    必须用 copy(memmove) 而非 copy_nonoverlapping —— 变参重排时
                //    源与目的区间**确实重叠**（`return 3, ...` 把 `...` 拷进结果寄存器,
                //    目标正好压在变参区之上）。C 用逐元素 setobjs2s 天然支持重叠;
                //    用 copy_nonoverlapping 是 UB 且实测吞掉重叠区的值（db.lua:451
                //    `{f(table.unpack(a,1,30))}` 丢 4 个元素）。
                std::ptr::copy(src, dst, touse);

                // 2. 只对引用类型 inc_ref；标量直接跳过
                for i in 0..touse {
                    let v = &*dst.add(i);
                    if v.is_gc() {
                        v.inc_ref_unchecked();
                    }
                }

                // 3. 裸拷贝绕过了 write_stack 的 len=max 更新 —— 目的槽
                // [len, end) 已初始化 (ensure_scratch_to 的 pad 填 Nil 或本次
                // 位拷贝), 但 Vec len 仍停在旧值。不扩展的话:
                //   multret: truncate_live(ra+touse) 因 n>len 而 no-op,
                //            state.top 停在旧 len → multret 参数丢失
                //            (小 fsize wrapper `function(...) return f(...) end`
                //            + MULTRET 必现, test_c_resume_multret_args_*);
                //   定数:    后续 read_stack(ra+i) 索引越界 panic。
                let end = ra + touse + need_fill;
                if end > state.stack.len() {
                    state.stack.set_len(end);
                }
            }
            for i in 0..need_fill {
                Self::write_stack_state(state, ra + touse + i, TValue::Nil(NilKind::Strict));
            }
            if is_multret {
                state.set_mret_end(ra + touse);
            }
        }
        Ok(Next::Continue)
    }

    /// GETVARG: 获取单个变参（对应 C 的 OP_GETVARG + luaT_getvararg）
    ///
    /// 指令格式: A B C
    /// - A: 目标寄存器
    /// - R[C]: 键（整数 n 取第 n 个变参，字符串 "n" 返回变参数量）
    ///
    /// 仅用于 PF_VAHID 模式（PF_VATAB 模式下编译器会生成 GETTABLE）
    fn op_getvarg<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let ra = Self::ra(base, inst);
        let c = Self::rc(base, inst);
        let key = Self::read_stack_state(state, c).clone();
        let nextra = state.nextraargs;

        // 对应 C 的 tointegerns: 整数直接用，浮点数尝试精确转换（如 1.0 → 1）
        let as_int = match &key {
            TValue::Integer(n) => Some(*n),
            TValue::Float(f) => crate::table::float_key_to_int(*f),
            _ => None,
        };

        let result = if let Some(n) = as_int {
            if n >= 1 && (n as usize) <= nextra as usize {
                let idx = state
                    .base
                    .saturating_sub(nextra as usize + 1)
                    .saturating_add(n as usize - 1);
                if idx < state.top {
                    Self::read_stack_state(state, idx).clone()
                } else {
                    TValue::Nil(NilKind::Strict)
                }
            } else {
                TValue::Nil(NilKind::Strict)
            }
        } else if let s @ (TValue::LongStr(_) | TValue::ShortStr(_)) = &key {
            if lua_string_as_str(s) == "n" {
                TValue::Integer(nextra as LuaInteger)
            } else {
                TValue::Nil(NilKind::Strict)
            }
        } else {
            TValue::Nil(NilKind::Strict)
        };
        Self::write_stack_state(state, ra, result);
        state.pc += 1;
        Ok(())
    }

    /// ERRNNIL: 如果 R[A] 不为 nil，报 "global already defined" 错误
    ///
    /// 指令格式: A Bx
    /// - A: 要检查的寄存器
    /// - Bx: 常量表索引+1（Bx==0 表示索引不可用，用 "?" 作为名字）
    ///
    /// 对应 C 的 OP_ERRNNIL + luaG_errnnil
    fn op_errnnil<'a>(
        base: usize,
        state: &mut LuaState<'a>,
        inst: Instruction,
    ) -> Result<(), VmError<'a>> {
        let a = Self::ra(base, inst);
        let val = Self::read_stack_state(state, a);
        if !matches!(val, TValue::Nil(_)) {
            let bx = opcodes::getarg_bx(inst) as usize;
            let globalname = if bx > 0 {
                let k_idx = bx - 1;
                if k_idx < state.cur_proto().constants.len() {
                    if let s @ (TValue::LongStr(_) | TValue::ShortStr(_)) =
                        &state.cur_proto().constants[k_idx]
                    {
                        lua_string_as_str(s).to_string()
                    } else {
                        "?".to_string()
                    }
                } else {
                    "?".to_string()
                }
            } else {
                "?".to_string()
            };
            return Err(VmError::RuntimeError(format!(
                "global '{}' already defined",
                globalname
            )));
        }
        state.pc += 1;
        Ok(())
    }

    /// VARARGPREP: 调整变参函数的栈布局（对应 C 的 luaT_adjustvarargs）
    ///
    /// 两种模式（`state.proto_flag`）:
    /// - PF_VAHID: 隐藏变参（C 的 `buildhiddenargs`）。把 func 与固定参数复制到
    ///   变参之后，再把本帧 ci 的 `func` / `top` 一起上移 `totalargs + 1`
    ///   （C 的 `ci->func.p += actual + 1; ci->top.p += actual + 1`，`state.base`
    ///   同步；`CallFrame.base` 是调用者基址快照，不参与位移）。变参留在原位，
    ///   数量记在 `state.nextraargs`。
    /// - PF_VATAB: 建表模式。把变参打包成表放到固定参数之后（本帧 ci 不动）。
    ///
    /// 入口栈布局（本帧函数槽，`state.base` = func + 1）:
    ///   [func][arg1..argNfix][extra1..extraK]
    ///   ^func     ^state.base  ^state.base+nfixparams
    ///
    /// totalargs = `state.top - func - 1`（C 的 `L->top.p - ci->func.p - 1`）
    fn op_varargprep<'a>(
        state: &mut LuaState<'a>,
        _inst: Instruction,
        pc: usize,
    ) -> Result<Next, VmError<'a>> {
        // 本帧函数槽经 cur_func 读（有 ci 记录时读 ci.func，入口帧按定义 = base - 1）
        let ci_func = state.cur_func();
        let flag = state.proto_flag;
        // 编译器只为变参函数生成 VARARGPREP（对应 C 的 luaT_adjustvarargs 只处理
        // 变参 proto），非变参帧（手写/测试字节码）直接放行。
        if flag & (PF_VAHID | PF_VATAB) == 0 {
            return Ok(Next::Continue);
        }

        let nfixparams = state.num_params as usize;
        // 对应 C: totalargs = cast_int(L->top.p - ci->func.p) - 1
        // 用 state.top 而非 stack.len(): 本栈实现里 stack.len() 恒 = capacity
        // （物理已初始化区），逻辑上界只有 state.top 知道。
        let totalargs = state.top - ci_func - 1;
        let nextra = totalargs.saturating_sub(nfixparams);

        if flag & PF_VATAB != 0 {
            // PF_VATAB: 创建 vararg 表
            // 变参在 state.base + nfixparams .. state.base + nfixparams + nextra
            let vatab_pos = state.base + nfixparams;
            let table = state.new_table_with_capacity(nextra, 1)?;
            for i in 0..nextra {
                let val = state.stack[vatab_pos + i].clone();
                state.table_set_int(&table, (i + 1) as LuaInteger, val)?;
            }
            // t.n = nextra
            let key_n = state.string_table.intern_value("n");
            state.table_set(&table, key_n, TValue::Integer(nextra as LuaInteger))?;
            state.register_table(&table)?;
            // 把表放到 vatab_pos 位置，截断后续
            // nextra=0 时 vatab_pos 可能等于 stack_len，需要先扩展栈
            while state.top <= vatab_pos {
                state.push_nil();
            }
            state.stack[vatab_pos] = TValue::Table(table);
            state.truncate_live(vatab_pos + 1);
        } else {
            // PF_VAHID: 隐藏变参 (buildhiddenargs)
            state.nextraargs = nextra as i32;
            let func_pos = ci_func;
            // 把 func 副本复制到栈顶（变参之后）
            let func_val = state.stack[func_pos].clone();
            state.push_value(func_val);
            // 把固定参数复制到栈顶，原位置设为 nil
            for i in 0..nfixparams {
                let val = std::mem::replace(
                    &mut state.stack[state.base + i],
                    TValue::Nil(NilKind::Strict),
                );
                state.push_value(val);
            }
            // 调整当前帧 ci（对应 C 的 luaT_adjustvarargs）:
            //   ci->func.p += actual + 1;  ci->top.p += actual + 1;
            // `func`/`top` 一起上移（二者之差不变）; state.base 同步 —— 本帧唯一的
            // 非帧切换 base 写点。变参留在原位（新 func 之前），数量记在 state.nextraargs。
            // （`CallFrame.base` 是**调用者**的基址快照，不受本帧位移影响，不要一起加。）
            let _top_now = state.top;
            let _stack_len = state.stack.len();
            if let Some(ci) = state.current_frame_ci_mut() {
                ci.func += (totalargs + 1) as u32;
                ci.top += (totalargs + 1) as u32;
                debug_assert!(_top_now <= ci.top as usize && (ci.top as usize) < _stack_len);
            }
            state.base += totalargs + 1;

            // 对应 C 的 `setnilvalue(s2v(ci->func.p + nfixparams + 1))`:
            // 变参表槽（新帧寄存器号 = nfixparams）必须显式置 nil。该槽在 proto.locvars
            // 里就是 "(vararg table)" 变量（`compile.rs` 的 param_names），
            // `debug.getlocal` 会按名字读到它 —— 不写就是上一条指令留下的陈旧栈值
            // （实测 db.lua「return hook 里访问局部变量」用例：读到 1 / 函数值）。
            // 对应 C 的 `setnilvalue(s2v(ci->func.p + nfixparams + 1))`（写的是
            // L->top 之上、ci->top 之内的槽）。本实现的寄存器写不变量是 idx < live top,
            // 故先把 scratch 备到该槽、把 live top 推过该槽再写 —— 随后的 `savestate`
            // 会把 live top 复位到帧上界, 净效果与 C 一致。
            let vatab_slot = state.base + nfixparams;
            state.ensure_scratch_to(vatab_slot + 1);
            if state.top < vatab_slot + 1 {
                state.top = vatab_slot + 1;
            }
            Self::write_stack_state(state, vatab_slot, TValue::Nil(NilKind::Strict));
        }

        // 扩展 L->top 到帧上界（对应 C 的 `L->top.p = ci->top.p`，ci->top = func+1+fsize）:
        // 变参帧在重排后 L->top 可能停在实参/变参表处，而后继消费者要求
        // 「帧上界之上才是空闲区」—— 调试接口（`debug.getlocal` 的 limit 取
        // 「下一帧 func 槽」，即帧内寄存器都算合法槽位）、元方法 scratch 起点
        // （[`Self::call_hook`] 在 L->top 之上压 hook 帧）都依赖它。
        // 本帧 ci 记录的 `top` 就是 ci->top（VARARGPREP 已随 func 一起上移）；
        // 入口帧没有 ci 记录，按其函数槽的 proto 现算。
        // 帧身份用 `base - 1` (见 LuaState::current_frame_ci): 变参重排已把 func/base
        // 一起上移, 故 `base - 1` 指向新的 func 副本。
        let frame_func = state.base - 1;
        let proto_frame_end = match state.stack.get(frame_func) {
            Some(TValue::LClosure(c)) => frame_func + 1 + c.proto.max_stack_size as usize,
            _ => 0,
        };
        let frame_end = match state.current_frame_ci() {
            Some(ci) => {
                debug_assert_eq!(
                    ci.top as usize, proto_frame_end,
                    "ci.top 与帧函数 proto 声明的帧上界不一致"
                );
                ci.top as usize
            }
            None => proto_frame_end,
        };
        if state.stack.len() < frame_end {
            Self::fast_resize_stack_nil(state, frame_end);
        }
        state.lua_frame_ceiling = frame_end;
        // 变参序言把参数搬到更高的寄存器位, 帧上界随之变化 (C: `ci->top.p += totalargs + 1`,
        // 随后 `Protect` 复位 L->top) —— 这里按新的帧上界复位 live top。
        state.savestate();

        // 对应 C 的 OP_VARARGPREP -> luaD_hookcall: vararg 函数在 VARARGPREP 后触发 call hook
        // luaD_hookcall 检查 CIST_TAIL 决定事件类型: 尾调用触发 "tail call", 否则 "call"
        if state.hook_mask & 1 != 0 {
            // LUA_MASKCALL
            // ftransfer=1 (参数从 func+1 开始), ntransfer=numparams
            let nfixparams = state.num_params as i32;
            let event = if state
                .call_info
                .last()
                .map(|e| e.is_tailcall())
                .unwrap_or(false)
            {
                "tail call"
            } else {
                "call"
            };
            state.pc = pc - 1; // sync (C savepc): hook/错误需要当前指令
            Self::call_hook(state, event, -1, None, 1, nfixparams)?;
        }

        // 对应 C 的 VARARGPREP: L->oldpc = 1; next opcode will be seen as a "new" line
        // 设置 oldpc = 1，这样下一条指令 (pc=1) 会触发 hook (1 <= 1)
        // 注意: 必须在 call hook 之后设置，因为 call hook 内部可能会设置 line hook mask
        if state.hook_mask & 4 != 0 {
            state.hook_old_pc = 1;
        }

        // vararg 序言可能把参数搬到更高的寄存器位 → 补齐 scratch
        state.pad_frame_scratch();
        Ok(Next::Continue)
    }

    // ========================================================================
    // 辅助: 表操作
    // ========================================================================

    pub fn table_get<'a>(
        state: &mut LuaState<'a>,
        table_val: &TValue<'a>,
        key: &TValue<'a>,
        table_source: VarSource,
    ) -> Result<TValue<'a>, VmError<'a>> {
        // dest=None: 不启用压帧路径 (stdlib 等同步调用方) — Pushed 不可能出现
        match Self::table_get_impl(state, table_val, key, table_source, false, None)? {
            GetOutcome::Value(v) => Ok(v),
            GetOutcome::Pushed => unreachable!("dest=None 时不可能压帧"),
        }
    }

    /// `__index` 慢路径入口: 热路径已对**首个**表做过原始读并确认未命中,
    /// 这里跳过重复的原始读查找（对应 C 的 `luaV_finishget` 只在 slot==NULL
    /// 时才进入元方法分支的语义）。
    pub fn table_get_missed<'a>(
        state: &mut LuaState<'a>,
        table_val: &TValue<'a>,
        key: &TValue<'a>,
        table_source: VarSource,
    ) -> Result<TValue<'a>, VmError<'a>> {
        match Self::table_get_impl(state, table_val, key, table_source, true, None)? {
            GetOutcome::Value(v) => Ok(v),
            GetOutcome::Pushed => unreachable!("dest=None 时不可能压帧"),
        }
    }

    /// 表读压帧变体 — `dest` 是结果寄存器: 命中 LClosure `__index` 时在 VM 内
    /// 直接压帧（`call_meta_push`, return_base=dest、return_pc=被中断指令+1）,
    /// 结果由标准 poscall 写入 dest; C 函数等仍走旧同步路径（结果也写 dest）。
    pub(crate) fn table_get_dest<'a>(
        state: &mut LuaState<'a>,
        table_val: &TValue<'a>,
        key: &TValue<'a>,
        table_source: VarSource,
        dest: usize,
    ) -> Result<GetOutcome<'a>, VmError<'a>> {
        Self::table_get_impl(state, table_val, key, table_source, false, Some(dest))
    }

    /// [`Self::table_get_missed`] 的压帧变体 — 见 [`Self::table_get_dest`]。
    pub(crate) fn table_get_missed_dest<'a>(
        state: &mut LuaState<'a>,
        table_val: &TValue<'a>,
        key: &TValue<'a>,
        table_source: VarSource,
        dest: usize,
    ) -> Result<GetOutcome<'a>, VmError<'a>> {
        Self::table_get_impl(state, table_val, key, table_source, true, Some(dest))
    }

    fn table_get_impl<'a>(
        state: &mut LuaState<'a>,
        table_val: &TValue<'a>,
        key: &TValue<'a>,
        table_source: VarSource,
        first_raw_missed: bool,
        dest: Option<usize>,
    ) -> Result<GetOutcome<'a>, VmError<'a>> {
        // 对应 C Lua 的 luaV_finishget — 用循环代替递归，加 MAXTAGLOOP 限制
        // 防止 __index 链无限循环（如 a.__index = a 导致栈溢出）
        const MAXTAGLOOP: usize = 2000;
        let mut skip_raw = first_raw_missed;
        // 优化：首次迭代直接借用 table_val，避免不必要的 clone。
        // 调用方已 clone 了 table_val，此处再 clone 是冗余的。
        // take() 将值移出 current（变为 None），使 curr 借用 owned 而非 current，
        // 从而可以在循环体内安全地设置 current = Some(...)。
        // perf 实验: 尝试用 scope 模式 / raw pointer 避免 take() 的 40 字节复制,
        // 但编译器会把 as_ref + 赋值优化回 take() (movapd 仍占 27%),
        // raw pointer 阻止优化反而更慢 (4.52s vs 4.39s)。保留 take() 模式。
        let mut current: Option<TValue> = None;
        for _ in 0..MAXTAGLOOP {
            let owned = current.take();
            let curr: &TValue = owned.as_ref().unwrap_or(table_val);
            let skip_one = std::mem::replace(&mut skip_raw, false);
            match curr {
                TValue::Table(t) => {
                    // 一次 borrow 内查找值 + 获取元表 — 消除 metamethod 路径的第二次 borrow
                    let mut has_mt = true;
                    if !skip_one {
                        let (val, mt_flag) = t.get_and_metatable(key);
                        if let Some(v) = val {
                            if !matches!(v, TValue::Nil(_)) {
                                return Ok(GetOutcome::Value(v));
                            }
                        }
                        has_mt = mt_flag;
                    }
                    // key 未命中: 仅在有元表时才查 __index (延迟到此处,
                    // 避免命中路径的冗余 Rc incq; all.lua table_get 占 10.67%)
                    if has_mt {
                        core::hint::cold_path();
                        // perf: 直接用「按对象查元方法」的零临时 clone 路径
                        // (借元表槽 + 元方法名直查), 免去元表 Rc clone 与
                        // make_tm_tvalue 构造 TValue 键。
                        // 进一步: 表格走专用的单次借用直取 (免外层分派 +
                        // 元表 RefCell 借用标志写入)。
                        let index_val = t.get_tm_lookup(&state.tmnames[TagMethod::Index as usize]);
                        if let Some(index_val) = index_val {
                            match &index_val {
                                TValue::Table(_) => {
                                    current = Some(index_val);
                                    continue;
                                }
                                TValue::LClosure(_)
                                | TValue::LCFn(_)
                                | TValue::CClosure(_)
                                | TValue::BuiltinFn(_)
                                | TValue::RustClosure(_)
                                | TValue::LightUserData(_) => {
                                    // perf: 链式跳转的迭代直接 move 上一跳的
                                    // index_val; 仅首个迭代 (owned=None) 需 clone。
                                    let table_owned = match owned {
                                        Some(v) => v,
                                        None => curr.clone(),
                                    };
                                    return Self::call_index_metamethod(
                                        state,
                                        index_val,
                                        table_owned,
                                        key.clone(),
                                        dest,
                                    );
                                }
                                _ => {
                                    current = Some(index_val);
                                    continue;
                                }
                            }
                        }
                    }
                    return Ok(GetOutcome::Value(TValue::Nil(NilKind::Strict)));
                }
                TValue::UserData(ud) => {
                    let mt = ud.metatable.borrow().clone();
                    let tmnames = &state.tmnames;
                    let index_val = mt.and_then(|mt| {
                        let index_key =
                            crate::tm::make_tm_tvalue(tmnames, crate::tm::TagMethod::Index);
                        mt.get(&index_key)
                    });
                    if let Some(index_val) = index_val {
                        match &index_val {
                            TValue::Table(_) => {
                                current = Some(index_val);
                                continue;
                            }
                            TValue::LClosure(_)
                            | TValue::LCFn(_)
                            | TValue::CClosure(_)
                            | TValue::BuiltinFn(_)
                            | TValue::RustClosure(_)
                            | TValue::LightUserData(_) => {
                                // perf: 同 Table 臂 — 有 owned 就 move, 免一次 clone。
                                let table_owned = match owned {
                                    Some(v) => v,
                                    None => curr.clone(),
                                };
                                return Self::call_index_metamethod(
                                    state,
                                    index_val,
                                    table_owned,
                                    key.clone(),
                                    dest,
                                );
                            }
                            _ => {
                                current = Some(index_val);
                                continue;
                            }
                        }
                    } else {
                        let type_name = state.typename(curr.ty());
                        let info = index_varinfo(state, table_source);
                        return Err(VmError::RuntimeError(format!(
                            "attempt to index a {} value{} with metatable {}",
                            type_name,
                            info,
                            crate::tm::obj_type_name(state, curr)
                        )));
                    }
                }
                TValue::LongStr(_) | TValue::ShortStr(_) => {
                    // 字符串类型: 查找字符串元表的 __index
                    if let Some(mt) = state.dmt.get(LuaType::String) {
                        let index_key =
                            crate::tm::make_tm_tvalue(&state.tmnames, crate::tm::TagMethod::Index);
                        if let Some(index_val) = mt.get(&index_key) {
                            match index_val {
                                TValue::Table(index_table) => {
                                    return Ok(GetOutcome::Value(
                                        index_table
                                            .get(key)
                                            .unwrap_or(TValue::Nil(NilKind::Strict)),
                                    ));
                                }
                                _ => return Ok(GetOutcome::Value(TValue::Nil(NilKind::Strict))),
                            }
                        }
                    }
                    return Ok(GetOutcome::Value(TValue::Nil(NilKind::Strict)));
                }
                other => {
                    core::hint::cold_path();
                    // 非表/字符串值: 查找 __index 元方法 (基本类型如 number/boolean/nil)
                    // 对应 C Lua 的 luaV_finishget: 对非表值调用 getTMbyobj
                    let index_val = crate::tm::get_tm_by_obj(
                        other,
                        crate::tm::TagMethod::Index,
                        &state.dmt,
                        &state.tmnames,
                    );
                    match index_val {
                        Some(f) => match &f {
                            TValue::LClosure(_)
                            | TValue::LCFn(_)
                            | TValue::CClosure(_)
                            | TValue::BuiltinFn(_)
                            | TValue::RustClosure(_)
                            | TValue::LightUserData(_) => {
                                // __index 是函数: 调用 __index(obj, key)
                                return Self::call_index_metamethod(
                                    state,
                                    f,
                                    curr.clone(),
                                    key.clone(),
                                    dest,
                                );
                            }
                            TValue::Table(_) => {
                                // __index 是表: 循环
                                current = Some(f);
                                continue;
                            }
                            _ => {
                                let type_name = state.typename(other.ty());
                                let info = index_varinfo(state, table_source);
                                return Err(VmError::RuntimeError(format!(
                                    "attempt to index a {} value{}",
                                    type_name, info
                                )));
                            }
                        },
                        None => {
                            let type_name = state.typename(other.ty());
                            let info = index_varinfo(state, table_source);
                            return Err(VmError::RuntimeError(format!(
                                "attempt to index a {} value{}",
                                type_name, info
                            )));
                        }
                    }
                }
            }
        }
        Err(VmError::RuntimeError(
            "'__index' chain too long; possible loop".into(),
        ))
    }

    /// 调用 __index 元方法函数: __index(table, key)
    ///
    /// `dest = Some(d)`: LClosure 被调者走 VM 内压帧（`call_meta_push`）,
    /// 结果由帧返回写入 d；C 函数等走旧同步路径（结果也写 d 后取回）。
    /// `dest = None`: 全部走旧同步路径（stdlib 等同步调用方），结果返回。
    fn call_index_metamethod<'a>(
        state: &mut LuaState<'a>,
        index_fn: TValue<'a>,
        table: TValue<'a>,
        key: TValue<'a>,
        dest: Option<usize>,
    ) -> Result<GetOutcome<'a>, VmError<'a>> {
        if let Some(d) = dest {
            // perf: 不再先 savestate —— call_meta_push 内部会抬 live top
            return match Self::call_meta_push(
                state,
                index_fn,
                table,
                key,
                d,
                crate::tm::TagMethod::Index,
            )? {
                TmCall::Pushed => Ok(GetOutcome::Pushed),
                TmCall::Done => {
                    // 旧同步路径: 结果已写 d 槽 (call_tm_res(res=d)) — 取回
                    Ok(GetOutcome::Value(std::mem::replace(
                        &mut state.stack[d],
                        TValue::Nil(NilKind::Empty),
                    )))
                }
            };
        }
        // 同步路径 (dest=None): res 设为帧上界之上 (call_tm_res 会 push func/p1/p2 在这之后)
        state.savestate();
        let res = state.top;
        // 调用 call_tm_res (支持 yield) — 三个操作数按值 move 进元方法栈槽
        crate::tm::call_tm_res(
            state,
            index_fn,
            table,
            key,
            res,
            crate::tm::TagMethod::Index,
        )?;
        // 成功: 结果在 res 位置 — 直接 move 出, 不再 clone 一次
        let result = std::mem::replace(&mut state.stack[res], TValue::Nil(NilKind::Empty));
        // 截断栈，移除临时结果
        state.truncate_live(res);
        Ok(GetOutcome::Value(result))
    }

    /// 设置表字段，支持 `__newindex` 元方法和 yield
    /// 对应 C Lua 的 luaV_finishset
    /// 成功时表已被修改 (通过 Rc<RefCell<Table>> 的内部可变性)
    pub fn table_set<'a>(
        state: &mut LuaState<'a>,
        table_val: TValue<'a>,
        key: TValue<'a>,
        val: TValue<'a>,
        table_source: VarSource,
    ) -> Result<(), VmError<'a>> {
        // 对应 C Lua 的 luaV_finishset — 用循环代替递归，加 MAXTAGLOOP 限制
        // 防止 __newindex 链无限循环（如 a.__newindex = a 导致栈溢出）
        const MAXTAGLOOP: usize = 2000;
        // 接收 owned TValue 而非 &TValue:调用方 op_seti/op_setfield 等已 clone 到局部变量,
        // 这里移动而非再 clone 一次,省去热路径上的冗余 Rc::clone (atomic inc)
        // (perf: table_set 内部的 table_val.clone() 与调用方的 clone 重复,TValue::clone 占 4.48%)
        let mut current = table_val;
        for _ in 0..MAXTAGLOOP {
            match &current {
                TValue::Table(t) => {
                    // 先检查 key 是否已在表中 (非 nil)
                    let existing = t.get(&key);
                    let key_exists = existing
                        .as_ref()
                        .map_or(false, |v| !matches!(v, TValue::Nil(_)));

                    if key_exists {
                        // key 已存在: 直接设置（漏斗：扩容失败先紧急 GC 再重试）
                        state.table_set(t, key, val)?;
                        // GC barrier
                        let tid = t.data.borrow().gc_header.id();
                        if let Some(tid) = tid {
                            unsafe {
                                state.gc_mut().obj_barrier_back(tid, tid);
                                state.gc_mut().barrier_back(tid);
                            }
                        }
                        return Ok(());
                    }

                    // key 不存在: 查找 __newindex 元方法
                    let tmnames = &state.tmnames;
                    let newindex_val = t.get_metatable().and_then(|mt| {
                        let newindex_key =
                            crate::tm::make_tm_tvalue(tmnames, crate::tm::TagMethod::NewIndex);
                        mt.get(&newindex_key)
                    });
                    if let Some(newindex_val) = newindex_val {
                        match &newindex_val {
                            TValue::LClosure(_)
                            | TValue::LCFn(_)
                            | TValue::CClosure(_)
                            | TValue::BuiltinFn(_)
                            | TValue::RustClosure(_)
                            | TValue::LightUserData(_) => {
                                // __newindex 是函数: 调用 __newindex(table, key, val) (可能 yield)
                                crate::tm::call_tm(
                                    state,
                                    newindex_val.clone(),
                                    current.clone(),
                                    key.clone(),
                                    val.clone(),
                                    crate::tm::TagMethod::NewIndex,
                                )?;
                                return Ok(());
                            }
                            TValue::Table(_) => {
                                // __newindex 是表: 循环
                                current = newindex_val.clone();
                                continue;
                            }
                            _ => {
                                // __newindex 不是函数也不是表: 当作无元方法
                            }
                        }
                    }

                    // 没有 __newindex 元方法, 即将插入新键: 对应 C 的 luaH_finishset
                    // 检查 NaN/nil 键 (NaN 永远不等于自身, 故每次都是新键)
                    match &key {
                        TValue::Nil(_) => {
                            return Err(VmError::RuntimeError("table index is nil".to_string()));
                        }
                        TValue::Float(f) if f.is_nan() => {
                            return Err(VmError::RuntimeError("table index is NaN".to_string()));
                        }
                        _ => {}
                    }

                    // 没有 __newindex 元方法: 直接设置（漏斗：扩容失败先紧急 GC 再重试）
                    state.table_set(t, key, val)?;
                    let tid = t.data.borrow().gc_header.id();
                    if let Some(tid) = tid {
                        unsafe {
                            state.gc_mut().obj_barrier_back(tid, tid);
                            state.gc_mut().barrier_back(tid);
                            // 新键插入可能增长表，更新 GC 估算大小
                            state.gc_mut().set_obj_size(tid, t.mem_size());
                        }
                    }
                    // 表可能已增长，检查是否需要 GC（对应 C 的 luaC_condGC）
                    state.maybe_collect_gc();
                    return Ok(());
                }
                _ => {
                    // 非表值: 查找 __newindex 元方法
                    let newindex_val = crate::tm::get_tm_by_obj(
                        &current,
                        crate::tm::TagMethod::NewIndex,
                        &state.dmt,
                        &state.tmnames,
                    );
                    match newindex_val {
                        Some(f) => {
                            match &f {
                                TValue::LClosure(_)
                                | TValue::LCFn(_)
                                | TValue::CClosure(_)
                                | TValue::BuiltinFn(_)
                                | TValue::RustClosure(_)
                                | TValue::LightUserData(_) => {
                                    // __newindex 是函数: 调用 (可能 yield)
                                    crate::tm::call_tm(
                                        state,
                                        f.clone(),
                                        current.clone(),
                                        key.clone(),
                                        val.clone(),
                                        crate::tm::TagMethod::NewIndex,
                                    )?;
                                    return Ok(());
                                }
                                TValue::Table(_) => {
                                    // __newindex 是表: 循环
                                    current = f;
                                    continue;
                                }
                                _ => {
                                    let type_name = state.typename(current.ty());
                                    let info = index_varinfo(state, table_source);
                                    return Err(VmError::RuntimeError(format!(
                                        "attempt to index a {} value{}",
                                        type_name, info
                                    )));
                                }
                            }
                        }
                        None => {
                            let type_name = state.typename(current.ty());
                            let info = index_varinfo(state, table_source);
                            return Err(VmError::RuntimeError(format!(
                                "attempt to index a {} value{}",
                                type_name, info
                            )));
                        }
                    }
                }
            }
        }
        Err(VmError::RuntimeError(
            "'__newindex' chain too long; possible loop".into(),
        ))
    }

    fn resolve_val<'a>(base: usize, state: &LuaState<'a>, inst: Instruction, c: i32) -> TValue<'a> {
        if opcodes::testarg_k(inst) {
            unsafe { state.cur_proto().constants.get_unchecked(c as usize) }.clone()
        } else {
            Self::read_stack_state(state, Self::rc(base, inst)).clone()
        }
    }
}

// ============================================================================
// 测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::GCObjectHeader;
    use crate::objects::NilKind;
    use crate::state::GlobalShared;
    use crate::strings::StringTable;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn format_float(f: LuaNumber) -> String {
        crate::float_utils::f64_to_string(f)
    }

    pub fn execute<'a>(
        proto: &Proto<'a>,
        base: usize,
        stack: Vec<TValue<'a>>,
    ) -> Result<VmResult<'a>, VmError<'a>> {
        let string_table = Rc::new(StringTable::new());
        // 测试 harness：状态分配器由共享块自持（`GlobalShared::new` 建立后同时
        // 交给执行态的 mem 路由），块内 GC 对象与宿主同生共死。
        let mut state = LuaState::from_proto(
            proto,
            base,
            stack,
            Rc::new(RefCell::new(GlobalShared::new(
                crate::mem::AllocOwner::new(Box::new(crate::mem::DefaultAllocator)),
            ))),
            string_table,
        )
        .expect("测试: 构建 state 失败");
        VmExecutor::execute_loop(&mut state)
    }

    fn execute_test<'a>(
        proto: &Proto<'a>,
        base: usize,
        stack: Vec<TValue<'a>>,
    ) -> Result<VmResult<'a>, VmError<'a>> {
        execute(proto, base, stack)
    }

    fn make_proto(code: Vec<Instruction>, constants: Vec<TValue>) -> Proto {
        Proto {
            num_params: 0,
            flag: 0,
            max_stack_size: 10,
            size_upvalues: 0,
            size_k: constants.len() as i32,
            size_code: code.len() as i32,
            size_line_info: 0,
            size_p: 0,
            size_loc_vars: 0,
            size_abs_line_info: 0,
            line_defined: 0,
            last_line_defined: 0,
            constants: Rc::new(constants),
            code: Rc::new(code),
            protos: Rc::new(vec![]),
            upvalues: Rc::new(vec![]),
            line_info: vec![],
            abs_line_info: vec![],
            loc_vars: vec![],
            source: None,
        }
    }

    #[allow(dead_code)]
    fn make_abck(op: OpCode, a: i32, b: i32, c: i32, k: i32) -> Instruction {
        let is_vabc = opcodes::get_opmode(op) == opcodes::OpMode::IvABC;
        let mut inst = 0u32;
        inst |= (op as u32) << opcodes::POS_OP;
        inst |= (a as u32 & 0xFF) << opcodes::POS_A;
        inst |= (k as u32 & 1) << opcodes::POS_K;
        if is_vabc {
            inst |= (b as u32 & 0x3F) << opcodes::POS_VB;
            inst |= (c as u32 & 0x3FF) << opcodes::POS_VC;
        } else {
            inst |= (b as u32 & 0xFF) << opcodes::POS_B;
            inst |= (c as u32 & 0xFF) << opcodes::POS_C;
        }
        inst
    }

    fn make_asbx(op: OpCode, a: i32, sbx: i32) -> Instruction {
        let mut inst = 0u32;
        inst |= (op as u32) << opcodes::POS_OP;
        inst |= (a as u32 & 0xFF) << opcodes::POS_A;
        let bx = (sbx + opcodes::OFFSET_SBX) as u32;
        inst |= bx << opcodes::POS_BX;
        inst
    }

    #[allow(dead_code)]
    fn make_bx(op: OpCode, a: i32, bx: i32) -> Instruction {
        let mut inst = 0u32;
        inst |= (op as u32) << opcodes::POS_OP;
        inst |= (a as u32 & 0xFF) << opcodes::POS_A;
        inst |= (bx as u32) << opcodes::POS_BX;
        inst
    }

    /// 生成 IsJ 模式跳转指令 (JMP/TEST/TESTSET 等) — 对应编译器 code_sj
    fn make_sj(op: OpCode, sj: i32, k: i32) -> Instruction {
        let mut inst = 0u32;
        inst |= (op as u32) << opcodes::POS_OP;
        inst |= (((sj + opcodes::OFFSET_sJ) as u32) & opcodes::mask1(opcodes::SIZE_sJ, 0))
            << opcodes::POS_SJ;
        inst |= ((k & 1) as u32) << opcodes::POS_K;
        inst
    }

    fn make_abc(op: OpCode, a: i32, b: i32, c: i32) -> Instruction {
        let is_vabc = opcodes::get_opmode(op) == opcodes::OpMode::IvABC;
        let mut inst = 0u32;
        inst |= (op as u32) << opcodes::POS_OP;
        inst |= (a as u32 & 0xFF) << opcodes::POS_A;
        if is_vabc {
            inst |= (b as u32 & 0x3F) << opcodes::POS_VB;
            inst |= (c as u32 & 0x3FF) << opcodes::POS_VC;
        } else {
            inst |= (b as u32 & 0xFF) << opcodes::POS_B;
            inst |= (c as u32 & 0xFF) << opcodes::POS_C;
        }
        inst
    }

    fn default_stack<'a>(size: usize) -> Vec<TValue<'a>> {
        vec![TValue::Nil(NilKind::Strict); size]
    }

    // ========================================================================
    // 基本操作码测试
    // ========================================================================

    #[test]
    fn test_execute_loadi() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(5);
        let result = execute_test(&proto, 0, stack);
        assert!(result.is_ok());
    }

    #[test]
    fn test_execute_move() {
        let code = vec![
            make_asbx(OpCode::LOADI, 1, 99),
            make_abc(OpCode::MOVE, 0, 1, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(10);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    #[test]
    fn test_execute_add() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_asbx(OpCode::LOADI, 1, 20),
            make_abc(OpCode::ADD, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(10);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    #[test]
    fn test_execute_not() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 0),
            make_abc(OpCode::NOT, 1, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(10);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    #[test]
    fn test_execute_newtable() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(10);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    #[test]
    fn test_execute_forprep() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_asbx(OpCode::LOADI, 1, 5),
            make_asbx(OpCode::LOADI, 2, 1),
            make_abc(OpCode::FORPREP, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let stack = default_stack(20);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    #[test]
    fn test_execute_concat() {
        let tb = StringTable::new();
        let mut stack = default_stack(10);
        stack[0] = tb.intern_value("hello");
        stack[1] = tb.intern_value("world");

        let code = vec![
            make_abc(OpCode::CONCAT, 0, 2, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    // ========================================================================
    // VM 错误测试
    // ========================================================================

    #[test]
    fn test_vm_error_display() {
        assert_eq!(
            format!("{}", VmError::DivisionByZero),
            "attempt to divide by zero"
        );
        assert_eq!(
            format!("{}", VmError::ModuloByZero),
            "attempt to perform 'n%0'"
        );
    }

    #[test]
    fn test_format_float() {
        assert_eq!(format_float(LuaNumber::NAN), "nan");
        assert_eq!(format_float(LuaNumber::INFINITY), "inf");
        assert_eq!(format_float(LuaNumber::NEG_INFINITY), "-inf");
    }

    #[test]
    fn test_format_float_zero() {
        assert_eq!(format_float(0.0), "0.0");
        assert_eq!(format_float(-0.0), "0.0");
    }

    #[test]
    fn test_format_float_normal() {
        assert_eq!(format_float(42.0), "42.0");
        assert_eq!(format_float(3.5), "3.5");
    }

    // ========================================================================
    // SUB / MUL / DIV / IDIV / MOD / POW 操作码测试
    // ========================================================================

    #[test]
    fn test_execute_sub() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 30),
            make_asbx(OpCode::LOADI, 1, 10),
            make_abc(OpCode::SUB, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_mul() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 6),
            make_asbx(OpCode::LOADI, 1, 7),
            make_abc(OpCode::MUL, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_div() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_asbx(OpCode::LOADI, 1, 3),
            make_abc(OpCode::DIV, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_idiv() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_asbx(OpCode::LOADI, 1, 3),
            make_abc(OpCode::IDIV, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_mod() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_asbx(OpCode::LOADI, 1, 3),
            make_abc(OpCode::MOD, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_pow() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 2),
            make_asbx(OpCode::LOADI, 1, 3),
            make_abc(OpCode::POW, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // UNM / BNOT / BAND / BOR / BXOR / SHL / SHR 操作码测试
    // ========================================================================

    #[test]
    fn test_execute_unm() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_abc(OpCode::UNM, 1, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_bnot() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 0),
            make_abc(OpCode::BNOT, 1, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_band() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 0b1100),
            make_asbx(OpCode::LOADI, 1, 0b1010),
            make_abc(OpCode::BAND, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_bor() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 0b1100),
            make_asbx(OpCode::LOADI, 1, 0b0011),
            make_abc(OpCode::BOR, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_bxor() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 0b1100),
            make_asbx(OpCode::LOADI, 1, 0b1010),
            make_abc(OpCode::BXOR, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_shl() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_asbx(OpCode::LOADI, 1, 3),
            make_abc(OpCode::SHL, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_shr() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 16),
            make_asbx(OpCode::LOADI, 1, 2),
            make_abc(OpCode::SHR, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // 常量操作码测试 (ADDK, SUBK, MULK, MODK, POWK, DIVK, IDIVK)
    // ========================================================================

    #[test]
    fn test_execute_addk() {
        let constants = vec![TValue::Integer(5)];
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 3),
            make_abck(OpCode::ADDK, 1, 0, 0, 1),
            make_abc(OpCode::MMBINK, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_subk() {
        let constants = vec![TValue::Integer(3)];
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_abck(OpCode::SUBK, 1, 0, 0, 1),
            make_abc(OpCode::MMBINK, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_mulk() {
        let constants = vec![TValue::Integer(4)];
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 3),
            make_abck(OpCode::MULK, 1, 0, 0, 0),
            make_abc(OpCode::MMBINK, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_divk() {
        let constants = vec![TValue::Integer(2)];
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_abck(OpCode::DIVK, 1, 0, 0, 0),
            make_abc(OpCode::MMBINK, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // LOADK / LOADKX / LOADF / ADDI / SHLI / SHRI 测试
    // ========================================================================

    #[test]
    fn test_execute_loadk() {
        let constants = vec![TValue::Integer(42)];
        let code = vec![
            make_bx(OpCode::LOADK, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_loadf() {
        let code = vec![
            make_asbx(OpCode::LOADF, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_addi() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 10),
            make_asbx(OpCode::ADDI, 0, 5),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // 比较操作码测试 (EQ, LT, LE, EQI, LTI, LEI, GTI, GEI)
    // ========================================================================

    #[test]
    fn test_execute_eq() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_asbx(OpCode::LOADI, 1, 42),
            make_abc(OpCode::EQ, 0, 0, 1),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_lt() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 3),
            make_asbx(OpCode::LOADI, 1, 5),
            make_abc(OpCode::LT, 0, 0, 1),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_le() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 5),
            make_asbx(OpCode::LOADI, 1, 5),
            make_abc(OpCode::LE, 0, 0, 1),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_eqi() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_asbx(OpCode::EQI, 0, 42),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_lti() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 3),
            make_asbx(OpCode::LTI, 0, 5),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_lei() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 5),
            make_asbx(OpCode::LEI, 0, 5),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_gti() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 7),
            make_asbx(OpCode::GTI, 0, 5),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_gei() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 5),
            make_asbx(OpCode::GEI, 0, 5),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // 跳转操作码测试 (JMP, TEST, TESTSET)
    // ========================================================================

    #[test]
    fn test_execute_jmp() {
        let code = vec![
            make_sj(OpCode::JMP, 1, 0),
            make_asbx(OpCode::LOADI, 0, 99),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_test() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_abc(OpCode::TEST, 0, 0, 0),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_testset() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_abc(OpCode::TESTSET, 1, 0, 0),
            make_sj(OpCode::JMP, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // 表操作测试 (NEWTABLE, GETTABLE, SETTABLE, GETI, SETI, SELF, LEN)
    // ========================================================================

    #[test]
    fn test_execute_gettable() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_asbx(OpCode::LOADI, 1, 1),
            make_abc(OpCode::GETTABLE, 2, 0, 1),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_settable() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_asbx(OpCode::LOADI, 1, 1),
            make_asbx(OpCode::LOADI, 2, 42),
            make_abck(OpCode::SETTABLE, 0, 1, 2, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_geti() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_abc(OpCode::GETI, 1, 0, 1),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_seti() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_asbx(OpCode::LOADI, 1, 42),
            make_abck(OpCode::SETI, 0, 1, 1, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_self() {
        let constants = vec![TValue::Nil(NilKind::Strict)];
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 3),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_abc(OpCode::SELF, 1, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, constants);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_len() {
        let tb = StringTable::new();
        let mut stack = default_stack(10);
        stack[0] = tb.intern_value("hello");

        let code = vec![
            make_abc(OpCode::LEN, 1, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }

    // ========================================================================
    // 返回操作码测试 (RETURN, RETURN1, RETURN0)
    // ========================================================================

    #[test]
    fn test_execute_return() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 99),
            make_abc(OpCode::RETURN, 0, 2, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_return1() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 77),
            make_abc(OpCode::RETURN1, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_return0() {
        let code = vec![make_abc(OpCode::RETURN0, 0, 0, 0)];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // CALL / TAILCALL 测试
    // ========================================================================

    #[test]
    fn test_execute_call_lua_closure() {
        let alloc = crate::mem::TestAlloc::new();
        // Create an inner proto that just returns 0
        let inner_proto = make_proto(vec![make_abc(OpCode::RETURN0, 0, 0, 0)], vec![]);
        let closure = MyRc::new_in(
            alloc.slot(),
            LClosure {
                gc_header: GCObjectHeader::new(),
                proto: Rc::new(inner_proto),
                upvals: RefCell::new(UpValVec::new()),
            },
        );

        let mut stack = default_stack(10);
        stack[0] = TValue::LClosure(closure);

        let code = vec![
            make_abck(OpCode::CALL, 0, 0, 1, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }
    #[test]
    fn test_execute_tailcall_lua_closure() {
        let alloc = crate::mem::TestAlloc::new();
        let inner_proto = make_proto(vec![make_abc(OpCode::RETURN0, 0, 0, 0)], vec![]);
        let closure = MyRc::new_in(
            alloc.slot(),
            LClosure {
                gc_header: GCObjectHeader::new(),
                proto: Rc::new(inner_proto),
                upvals: RefCell::new(UpValVec::new()),
            },
        );

        let mut stack = default_stack(10);
        stack[0] = TValue::LClosure(closure);

        let code = vec![
            make_abck(OpCode::TAILCALL, 0, 0, 1, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, stack).is_ok());
    }
    // ========================================================================
    // CLOSURE 操作码测试
    // ========================================================================

    #[test]
    fn test_execute_closure() {
        let inner_proto = make_proto(vec![make_abc(OpCode::RETURN0, 0, 0, 0)], vec![]);
        let code = vec![
            make_bx(OpCode::CLOSURE, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let mut proto = make_proto(code, vec![]);
        proto.protos = Rc::new(vec![Rc::new(inner_proto)]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // SETLIST 操作码测试
    // ========================================================================

    #[test]
    fn test_execute_setlist() {
        let code = vec![
            make_abc(OpCode::NEWTABLE, 0, 0, 0),
            make_abc(OpCode::EXTRAARG, 0, 0, 0),
            make_asbx(OpCode::LOADI, 1, 10),
            make_asbx(OpCode::LOADI, 2, 20),
            make_asbx(OpCode::LOADI, 3, 30),
            make_abc(OpCode::SETLIST, 0, 3, 1),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    // ========================================================================
    // LOADFALSE / LOADTRUE / LOADNIL 测试
    // ========================================================================

    #[test]
    fn test_execute_loadfalse() {
        let code = vec![
            make_abc(OpCode::LOADFALSE, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(5)).is_ok());
    }

    #[test]
    fn test_execute_loadtrue() {
        let code = vec![
            make_abc(OpCode::LOADTRUE, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(5)).is_ok());
    }

    #[test]
    fn test_execute_loadnil() {
        let code = vec![
            make_abck(OpCode::LOADNIL, 0, 3, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // TFOR 循环操作码测试
    // ========================================================================

    #[test]
    fn test_execute_tforprep() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_asbx(OpCode::LOADI, 1, 2),
            make_asbx(OpCode::LOADI, 2, 3),
            make_abc(OpCode::TFORPREP, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_tforcall() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_asbx(OpCode::LOADI, 1, 2),
            make_asbx(OpCode::LOADI, 2, 3),
            make_abc(OpCode::TFORCALL, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        let result = execute_test(&proto, 0, default_stack(20));
        // TFORCALL with a non-callable value (integer) should return a call error
        assert!(result.is_err(), "TFORCALL with non-callable should error");
    }

    #[test]
    fn test_execute_tforloop() {
        let code = vec![
            make_asbx(OpCode::LOADI, 3, 0),
            make_abc(OpCode::TFORLOOP, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    // ========================================================================
    // VARARG / ERRNNIL / VARARGPREP 测试
    // ========================================================================

    #[test]
    fn test_execute_vararg() {
        let code = vec![
            make_abc(OpCode::VARARG, 0, 1, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 2, default_stack(20)).is_ok());
    }

    #[test]
    fn test_execute_errnnil() {
        // R[0] = nil 时，ERRNNIL 不报错
        let code = vec![
            make_abc(OpCode::LOADNIL, 0, 0, 0),
            make_bx(OpCode::ERRNNIL, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());

        // R[0] = 42（非 nil）时，ERRNNIL 应报错
        let code2 = vec![
            make_asbx(OpCode::LOADI, 0, 42),
            make_bx(OpCode::ERRNNIL, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto2 = make_proto(code2, vec![]);
        assert!(execute_test(&proto2, 0, default_stack(10)).is_err());
    }

    #[test]
    fn test_execute_varargprep() {
        let code = vec![
            make_abc(OpCode::VARARGPREP, 0, 3, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_ok());
    }

    // ========================================================================
    // MMBIN / MMBINI / MMBINK / CLOSE / TBC 桩测试
    // ========================================================================

    #[test]
    fn test_execute_mmbin() {
        // C=255 (超出 TagMethod 范围), 使 TM 查找被跳过
        let code = vec![
            make_abc(OpCode::MMBIN, 0, 0, 255),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_mmbini() {
        let code = vec![
            make_abc(OpCode::MMBINI, 0, 0, 255),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_mmbink() {
        let code = vec![
            make_abc(OpCode::MMBINK, 0, 0, 255),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![TValue::Integer(0)]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_close() {
        let code = vec![
            make_abc(OpCode::CLOSE, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_tbc() {
        let code = vec![
            make_abc(OpCode::TBC, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // LFALSESKIP / GETVARG 测试
    // ========================================================================

    #[test]
    fn test_execute_lfalseskip() {
        let code = vec![
            make_abc(OpCode::LFALSESKIP, 0, 0, 0),
            make_asbx(OpCode::LOADI, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_getvarg() {
        let code = vec![
            make_asbx(OpCode::LOADI, 1, 0),
            make_abc(OpCode::GETVARG, 0, 0, 1),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    // ========================================================================
    // VmError 更多测试
    // ========================================================================

    #[test]
    fn test_vm_error_all_displays() {
        assert_eq!(
            format!("{}", VmError::IllegalOpcode(99)),
            "illegal opcode: 99"
        );
        assert_eq!(
            format!("{}", VmError::RuntimeError("boom".into())),
            "runtime error: boom"
        );
    }

    #[test]
    fn test_vm_error_debug() {
        let e = VmError::DivisionByZero;
        assert_eq!(format!("{:?}", e), "DivisionByZero");
    }

    // ========================================================================
    // VmResult 测试
    // ========================================================================

    #[test]
    fn test_vm_result_done() {
        let proto = make_proto(vec![make_abc(OpCode::RETURN0, 0, 0, 0)], vec![]);
        let result = execute_test(&proto, 0, default_stack(10)).unwrap();
        assert!(matches!(result, VmResult::Return { nresults: 0, .. }));
    }

    // ========================================================================
    // 整数溢出测试 (ADD wrapping)
    // ========================================================================

    #[test]
    fn test_execute_add_overflow() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, -1),
            make_asbx(OpCode::LOADI, 1, 1),
            make_abc(OpCode::ADD, 2, 0, 1),
            make_abc(OpCode::MMBIN, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(10)).is_ok());
    }

    #[test]
    fn test_execute_forprep_zero_step_error() {
        let code = vec![
            make_asbx(OpCode::LOADI, 0, 1),
            make_asbx(OpCode::LOADI, 1, 5),
            make_asbx(OpCode::LOADI, 2, 0),
            make_abc(OpCode::FORPREP, 0, 0, 0),
            make_abc(OpCode::RETURN0, 0, 0, 0),
        ];
        let proto = make_proto(code, vec![]);
        assert!(execute_test(&proto, 0, default_stack(20)).is_err());
    }
}

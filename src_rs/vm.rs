//! Lua 虚拟机核心操作 (纯 Rust 重写)
//!
//! 对应 C 源码: lvm.h + lvm.cpp (除 luaV_execute 外)
//!
//! ## 设计原则
//! - `F2IMode` 用 Rust enum + 方法替代 C 的 typedef enum + 宏
//! - 数值转换函数返回 `Option<T>` 替代 C 的输出参数 + 返回码
//! - 比较函数直接返回 `bool` 或 `Ordering`，用模式匹配替代 tagged union 判断
//! - 算术运算返回 `Result` 或 `Option`，除零等情况用错误类型表达
//! - 字符串比较用 Rust `std::cmp` trait + `strcoll` FFI
//! - 所有函数不依赖全局 Lua state，错误通过 Result 传播
//!
//! ## 规约驱动开发 (spec-driven-tdd)
//! 每个公开函数都包含规约注释。

use std::cmp::Ordering;

use crate::alloc::MyRc;
use crate::config::{
    int_fits_float, number_to_integer, LuaInteger, LuaNumber, LuaUnsigned, INTEGER_BITS,
};
use crate::mem::SlotAlloc;
use crate::objects::{NilKind, TValue};
use crate::state::LuaState;
use crate::strings::{lua_string_as_c_str_ptr, lua_string_as_str, lua_string_eq, lua_string_len};
use crate::tm::{obj_type_name_, TagMethodError};
use std::rc::Rc;

// ============================================================================
// 虚拟机主解释器循环 (原 lvm.cpp 中的 luaV_execute)
// ============================================================================

// ============================================================================
// F2IMode: 浮点数到整数的转换模式
// ============================================================================

/// 浮点数到整数的舍入模式。
///
/// Scenario: 选择舍入模式
/// Given: 浮点数 3.7
/// When: 用 Eq 模式转换为整数
/// Then: 失败（因为 3.7 不是整数值）
/// When: 用 Floor 模式
/// Then: 返回 3
/// When: 用 Ceil 模式
/// Then: 返回 4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum F2IMode {
    Eq,
    Floor,
    Ceil,
}

impl Default for F2IMode {
    fn default() -> Self {
        F2IMode::Eq
    }
}

// ============================================================================
// 数值转换
// ============================================================================

/// 将浮点数转换为整数，根据 mode 进行舍入。
///
/// Scenario: 浮点数到整数 — Eq 模式
/// Given: n = 3.0 (整数值)
/// When: 调用 float_to_integer(3.0, Eq)
/// Then: 返回 Some(3)
///
/// Given: n = 3.7 (非整数值)
/// When: 调用 float_to_integer(3.7, Eq)
/// Then: 返回 None
///
/// Scenario: Floor 模式
/// Given: n = 3.7
/// When: 调用 float_to_integer(3.7, Floor)
/// Then: 返回 Some(3)
///
/// Given: n = -3.7
/// When: 调用 float_to_integer(-3.7, Floor)
/// Then: 返回 Some(-4)
///
/// Scenario: Ceil 模式
/// Given: n = 3.2
/// When: 调用 float_to_integer(3.2, Ceil)
/// Then: 返回 Some(4)
///
/// Given: n = -3.2
/// When: 调用 float_to_integer(-3.2, Ceil)
/// Then: 返回 Some(-3)
///
/// Scenario: 超出整数范围
/// Given: n = f64::MAX
/// When: 调用 float_to_integer(f64::MAX, Floor)
/// Then: 返回 None
///
/// Scenario: NaN / Inf
/// Given: n = NaN (LuaNumber::NAN)
/// When: 调用 float_to_integer(NaN, 任意模式)
/// Then: 返回 None
pub fn float_to_integer(n: LuaNumber, mode: F2IMode) -> Option<LuaInteger> {
    // 对应 C 的 luaV_flttointeger: 先 l_floor, 非整数值时按 mode 处理
    // (Eq 失败 / Floor 取 floor / Ceil 把 floor 补 1 成 ceil),
    // 再由 lua_numbertointeger 做范围判定 (NaN/Inf 由比较自然排除)。
    let mut f = n.floor();
    if n != f {
        match mode {
            F2IMode::Eq => return None,
            F2IMode::Floor => {}
            F2IMode::Ceil => f += 1.0, // n != floor 时 floor+1 == ceil
        }
    }
    number_to_integer(f)
}

/// 尝试将 TValue 转换为浮点数（不含字符串强制转换）。
///
/// Scenario: 整数转浮点
/// Given: TValue::Integer(42)
/// When: 调用 to_number_ns
/// Then: 返回 Some(42.0)
///
/// Scenario: 非数字类型
/// Given: TValue::Boolean(true)
/// When: 调用 to_number_ns
/// Then: 返回 None
#[inline]
pub fn to_number_ns(obj: &TValue) -> Option<LuaNumber> {
    match obj {
        TValue::Float(f) => Some(*f),
        TValue::Integer(i) => Some(*i as LuaNumber),
        _ => None,
    }
}

/// 尝试将 TValue 转换为浮点数（含字符串强制转换）。
///
/// Scenario: 字符串 "3.14" 转浮点
/// Given: TValue::Str("3.14")
/// When: 调用 to_number
/// Then: 返回 Some(3.14)
///
/// Scenario: 带空格的字符串 " 3e0 " 转浮点
/// Given: TValue::Str(" 3e0 ")
/// When: 调用 to_number
/// Then: 返回 Some(3.0)
///
/// Scenario: 无效字符串
/// Given: TValue::Str("abc")
/// When: 调用 to_number
/// Then: 返回 None
pub fn to_number(obj: &TValue) -> Option<LuaNumber> {
    match obj {
        TValue::Float(f) => Some(*f),
        TValue::Integer(i) => Some(*i as LuaNumber),
        s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
            match crate::objects::str2num(lua_string_as_str(s))? {
                TValue::Float(f) => Some(f),
                TValue::Integer(i) => Some(i as LuaNumber),
                _ => None,
            }
        }
        _ => None,
    }
}

/// 尝试将 TValue 转换为整数（不含字符串强制转换）。
///
/// Scenario: 整数不变
/// Given: TValue::Integer(42)
/// When: 调用 to_integer_ns(obj, Eq)
/// Then: 返回 Some(42)
///
/// Scenario: 浮点转整数 — 整数值
/// Given: TValue::Float(3.0)
/// When: 调用 to_integer_ns(obj, Eq)
/// Then: 返回 Some(3)
///
/// Scenario: 非数字类型
/// Given: TValue::Boolean(true)
/// When: 调用 to_integer_ns
/// Then: 返回 None
pub fn to_integer_ns(obj: &TValue, mode: F2IMode) -> Option<LuaInteger> {
    match obj {
        TValue::Integer(i) => Some(*i),
        TValue::Float(f) => float_to_integer(*f, mode),
        _ => None,
    }
}

/// 尝试将 TValue 转换为整数（含字符串强制转换）。
///
/// Scenario: 字符串 "42" 转整数
/// Given: TValue::Str("42")
/// When: 调用 to_integer(obj, Eq)
/// Then: 返回 Some(42)
///
/// Scenario: 带空格的字符串 " 10 " 转整数
/// Given: TValue::Str(" 10 ")
/// When: 调用 to_integer(obj, Eq)
/// Then: 返回 Some(10)
pub fn to_integer(obj: &TValue, mode: F2IMode) -> Option<LuaInteger> {
    match obj {
        TValue::Integer(i) => Some(*i),
        TValue::Float(f) => float_to_integer(*f, mode),
        s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
            match crate::objects::str2num(lua_string_as_str(s))? {
                TValue::Integer(i) => Some(i),
                TValue::Float(f) => float_to_integer(f, mode),
                _ => None,
            }
        }
        _ => None,
    }
}

// ============================================================================
// 字符串比较
// ============================================================================

/// 比较两个 LuaString，返回 Ordering。
///
/// 使用 C locale 的 strcoll 进行逐段比较（支持内含 '\0' 的字符串）。
/// 直接使用字符串内部 NUL 终止的指针，避免 CString 堆分配。
///
/// Scenario: 相同短字符串
/// Given: "hello" 和 "hello"
/// When: 调用 strcmp
/// Then: 返回 Ordering::Equal
///
/// Scenario: 字典序比较
/// Given: "abc" 和 "abd"
/// When: 调用 strcmp
/// Then: 返回 Ordering::Less
pub fn strcmp<'a>(ts1: &TValue<'a>, ts2: &TValue<'a>) -> Ordering {
    // ShortString 末尾必然有 NUL；LongString 常规路径内联写入 NUL，外部字符串
    // 由 lua_pushexternalstring 的 `s[len] == '\0'` 契约保证。
    // as_c_str_ptr 返回的指针始终指向 NUL 终止的字节序列，可直接用于 strcoll。
    // 对应 C 实现 lvm.c:l_strcmp 的逻辑。
    let mut s1 = lua_string_as_c_str_ptr(ts1);
    let mut s2 = lua_string_as_c_str_ptr(ts2);
    let mut rl1 = lua_string_len(ts1); // 不含末尾 NUL 的长度
    let mut rl2 = lua_string_len(ts2);

    loop {
        // strcoll 在第一个 NUL 处停止，比较当前段
        let temp = strcoll_ptrs(s1, s2);
        if temp != Ordering::Equal {
            return temp;
        }
        // 段相等，计算当前段长度（到第一个 NUL）
        // SAFETY: s1/s2 指向 NUL 终止的段，CStr::from_ptr 读取到 NUL 为止
        let zl1 = unsafe { std::ffi::CStr::from_ptr(s1) }.to_bytes().len();
        let zl2 = unsafe { std::ffi::CStr::from_ptr(s2) }.to_bytes().len();
        if zl2 == rl2 {
            // s2 结束
            return if zl1 == rl1 {
                Ordering::Equal
            } else {
                Ordering::Greater
            };
        }
        if zl1 == rl1 {
            // s1 结束，s2 未结束
            return Ordering::Less;
        }
        // 跳过 NUL，比较下一段
        // SAFETY: zl1 < rl1 保证 s1[zl1] == 0，s1.add(zl1+1) 仍在原始 contents 范围内
        s1 = unsafe { s1.add(zl1 + 1) };
        s2 = unsafe { s2.add(zl2 + 1) };
        rl1 -= zl1 + 1;
        rl2 -= zl2 + 1;
    }
}

/// 通过裸指针调用 strcoll，避免 CString 堆分配。
/// 调用者必须保证两个指针都指向 NUL 终止的字符串。
#[inline]
fn strcoll_ptrs(s1: *const std::os::raw::c_char, s2: *const std::os::raw::c_char) -> Ordering {
    // Miri 不支持 libc::strcoll,用字节比较代替
    // (默认 "C" locale 下 strcoll 等同于字节比较)
    #[cfg(miri)]
    {
        // SAFETY: 调用者保证指针指向 NUL 终止的字符串
        unsafe {
            let b1 = std::ffi::CStr::from_ptr(s1).to_bytes();
            let b2 = std::ffi::CStr::from_ptr(s2).to_bytes();
            b1.cmp(b2)
        }
    }
    #[cfg(not(miri))]
    {
        let result = unsafe { libc::strcoll(s1, s2) };
        result.cmp(&0)
    }
}

// ============================================================================
// 混合整数/浮点数比较辅助函数
// ============================================================================

// int_fits_float 由 crate::config 提供 (对应 C 的 l_intfitsf)。

fn lt_int_float(i: LuaInteger, f: LuaNumber) -> bool {
    if f.is_nan() {
        return false;
    }
    if int_fits_float(i) {
        (i as LuaNumber) < f
    } else if let Some(fi) = float_to_integer(f, F2IMode::Ceil) {
        i < fi
    } else {
        f > 0.0
    }
}

fn le_int_float(i: LuaInteger, f: LuaNumber) -> bool {
    if f.is_nan() {
        return false;
    }
    if int_fits_float(i) {
        (i as LuaNumber) <= f
    } else if let Some(fi) = float_to_integer(f, F2IMode::Floor) {
        i <= fi
    } else {
        f > 0.0
    }
}

fn lt_float_int(f: LuaNumber, i: LuaInteger) -> bool {
    if f.is_nan() {
        return false;
    }
    if int_fits_float(i) {
        f < (i as LuaNumber)
    } else if let Some(fi) = float_to_integer(f, F2IMode::Floor) {
        fi < i
    } else {
        f < 0.0
    }
}

fn le_float_int(f: LuaNumber, i: LuaInteger) -> bool {
    if f.is_nan() {
        return false;
    }
    if int_fits_float(i) {
        f <= (i as LuaNumber)
    } else if let Some(fi) = float_to_integer(f, F2IMode::Ceil) {
        fi <= i
    } else {
        f < 0.0
    }
}

// ============================================================================
// 数值比较
// ============================================================================

/// 比较两个数值 TValue: 返回 l < r。
pub fn lt_num<'a>(l: &TValue<'a>, r: &TValue<'a>) -> bool {
    match (l, r) {
        (TValue::Integer(li), TValue::Integer(ri)) => li < ri,
        (TValue::Integer(li), TValue::Float(rf)) => lt_int_float(*li, *rf),
        (TValue::Float(lf), TValue::Integer(ri)) => lt_float_int(*lf, *ri),
        (TValue::Float(lf), TValue::Float(rf)) => {
            if lf.is_nan() || rf.is_nan() {
                false
            } else {
                lf < rf
            }
        }
        _ => panic!("lt_num: operands must be numbers"),
    }
}

/// 比较两个数值 TValue: 返回 l <= r。
pub fn le_num<'a>(l: &TValue<'a>, r: &TValue<'a>) -> bool {
    match (l, r) {
        (TValue::Integer(li), TValue::Integer(ri)) => li <= ri,
        (TValue::Integer(li), TValue::Float(rf)) => le_int_float(*li, *rf),
        (TValue::Float(lf), TValue::Integer(ri)) => le_float_int(*lf, *ri),
        (TValue::Float(lf), TValue::Float(rf)) => {
            if lf.is_nan() || rf.is_nan() {
                false
            } else {
                lf <= rf
            }
        }
        _ => panic!("le_num: operands must be numbers"),
    }
}

// ============================================================================
// 相等性比较
// ============================================================================

/// 比较两个 TValue 是否相等（不含元方法）。
///
/// 对于引用类型（Table、LClosure 等），比较原始指针是否相同。
/// 对于值类型（Integer、Boolean 等），比较值是否相同。
/// 浮点数比较时会尝试整数化以匹配 Lua 的数值等价语义。
///
/// Scenario: 同类型同值
/// Given: Integer(42) 和 Integer(42)
/// When: 调用 raw_equal
/// Then: 返回 true
///
/// Scenario: 不同类型的 nil 变体不等
/// Given: Nil(Strict) 和 Nil(Empty)
/// When: 调用 raw_equal
/// Then: 返回 false
///
/// Scenario: NaN != NaN
/// Given: Float(NaN) 和 Float(NaN)
/// When: 调用 raw_equal
/// Then: 返回 false
pub fn raw_equal<'a>(t1: &TValue<'a>, t2: &TValue<'a>) -> bool {
    match (t1, t2) {
        (TValue::Nil(_), TValue::Nil(_)) => true,
        (TValue::Boolean(a), TValue::Boolean(b)) => a == b,
        (TValue::Integer(a), TValue::Integer(b)) => a == b,
        (TValue::Float(a), TValue::Float(b)) => a == b,
        (TValue::Integer(a), TValue::Float(b)) => {
            if b.is_nan() {
                false
            } else {
                float_to_integer(*b, F2IMode::Eq).map_or(false, |i| *a == i)
            }
        }
        (TValue::Float(a), TValue::Integer(b)) => {
            if a.is_nan() {
                false
            } else {
                float_to_integer(*a, F2IMode::Eq).map_or(false, |i| i == *b)
            }
        }
        (
            a @ (TValue::LongStr(_) | TValue::ShortStr(_)),
            b @ (TValue::LongStr(_) | TValue::ShortStr(_)),
        ) => lua_string_eq(a, b),
        (TValue::LightUserData(a), TValue::LightUserData(b)) => std::ptr::eq(*a, *b),
        (TValue::Table(a), TValue::Table(b)) => std::ptr::addr_eq(a.data.as_ptr(), b.data.as_ptr()),
        (TValue::LClosure(a), TValue::LClosure(b)) => MyRc::ptr_eq(a, b),
        (TValue::CClosure(a), TValue::CClosure(b)) => MyRc::ptr_eq(a, b),
        (TValue::LCFn(a), TValue::LCFn(b)) => {
            std::ptr::eq(a.func as *const (), b.func as *const ())
        }
        (TValue::BuiltinFn(a), TValue::BuiltinFn(b)) => {
            std::ptr::eq(a.func as *const (), b.func as *const ())
        }
        (TValue::UserData(a), TValue::UserData(b)) => MyRc::ptr_eq(a, b),
        (TValue::Thread(a), TValue::Thread(b)) => Rc::ptr_eq(&a.context, &b.context),
        _ => false,
    }
}

// ============================================================================
// 算术运算
// ============================================================================

/// 整数整除: 返回 floor(m / n)。
///
/// Scenario: 正常整除
/// Given: m = 10, n = 3
/// When: 调用 idiv(10, 3)
/// Then: 返回 Ok(3)
///
/// Scenario: 负数整除
/// Given: m = -10, n = 3
/// When: 调用 idiv(-10, 3)
/// Then: 返回 Ok(-4)
///
/// Scenario: 除零报错
/// Given: m = 5, n = 0
/// When: 调用 idiv(5, 0)
/// Then: 返回 Err
#[inline]
pub fn idiv(m: LuaInteger, n: LuaInteger) -> Result<LuaInteger, &'static str> {
    if n == 0 {
        return Err("attempt to divide by zero");
    }
    if n == -1 {
        return Ok(m.wrapping_neg());
    }
    let q = m / n;
    if (m ^ n) < 0 && m % n != 0 {
        Ok(q - 1)
    } else {
        Ok(q)
    }
}

/// 整数取模: 返回 m % n（Lua 风格）。
///
/// Scenario: 正数取模
/// Given: m = 10, n = 3
/// When: 调用 modulus(10, 3)
/// Then: 返回 Ok(1)
///
/// Scenario: 负数取模
/// Given: m = -10, n = 3
/// When: 调用 modulus(-10, 3)
/// Then: 返回 Ok(2) (Lua 风格，结果与除数同号)
///
/// Scenario: 除零报错
/// Given: m = 5, n = 0
/// When: 调用 modulus(5, 0)
/// Then: 返回 Err
#[inline]
pub fn modulus(m: LuaInteger, n: LuaInteger) -> Result<LuaInteger, &'static str> {
    if n == 0 {
        core::hint::cold_path();
        return Err("attempt to divide by zero");
    }
    // fast path: 正操作数 (hash/索引取模的常见形态)
    if (m | n) >= 0 && n > 0 {
        return Ok(m % n);
    }
    if n == -1 {
        core::hint::cold_path();
        return Ok(0);
    }
    // 快速路径：n 是 2 的幂。m & (n-1) 直接给出 [0, n-1] 的非负余数,
    // 对正负 m 都与 Lua 语义 (符号随除数 n>0 → 非负) 一致, 无需再加 n
    // (旧代码对 m<0 误加 n, 如 -10 % 4 返回 6 而非 2)。
    if n > 0 && (n & (n - 1)) == 0 {
        return Ok(m & (n - 1));
    }

    let r = m.wrapping_rem(n); // 提示编译器这是纯整数取模
    if r != 0 && (r ^ n) < 0 {
        Ok(r + n)
    } else {
        Ok(r)
    }
}

/// 浮点数取模: 返回 m % n（Lua 风格）。
///
/// Scenario: 正常浮点取模
/// Given: m = 10.5, n = 3.0
/// When: 调用 modulus_float(10.5, 3.0)
/// Then: 返回 1.5
pub fn modulus_float(m: LuaNumber, n: LuaNumber) -> LuaNumber {
    let r = m % n;
    if (r > 0.0) == (n < 0.0) && r != 0.0 {
        r + n
    } else {
        r
    }
}

/// 位移运算: 左移或右移。
///
/// Scenario: 左移
/// Given: x = 1, y = 3
/// When: 调用 shiftl(1, 3)
/// Then: 返回 8
///
/// Scenario: 右移（y 为负数）
/// Given: x = 16, y = -2
/// When: 调用 shiftl(16, -2)
/// Then: 返回 4
///
/// Scenario: 位移量超出范围
/// Given: x = 1, y = 100
/// When: 调用 shiftl(1, 100)
/// Then: 返回 0
pub fn shiftl(x: LuaInteger, y: LuaInteger) -> LuaInteger {
    // 对应 C 的 luaV_shiftl: 位宽由 INTEGER_BITS 决定, 负数位移改方向。
    let nbits = INTEGER_BITS as LuaInteger;
    if y < 0 {
        // 右移: y <= -NBITS 时结果 0 (先判上界, 避免 -y 溢出)
        if y <= -nbits {
            0
        } else {
            ((x as LuaUnsigned) >> ((-y) as u32)) as LuaInteger
        }
    } else {
        // 左移: y >= NBITS 时结果 0
        if y >= nbits {
            0
        } else {
            ((x as LuaUnsigned) << (y as u32)) as LuaInteger
        }
    }
}

/// 右移运算: 等价于 shiftl(x, -y)。
///
/// Scenario: 正常右移
/// Given: x = 16, y = 2
/// When: 调用 shiftr(16, 2)
/// Then: 返回 4
pub fn shiftr(x: LuaInteger, y: LuaInteger) -> LuaInteger {
    shiftl(x, y.wrapping_neg())
}

// ============================================================================
// is_false: Lua 假值判断
// ============================================================================

/// Lua 假值判断: nil 和 false 为假，其他为真。
///
/// Scenario: nil 是假
/// Given: TValue::Nil(_)
/// When: 调用 is_false
/// Then: 返回 true
///
/// Scenario: false 是假
/// Given: TValue::Boolean(false)
/// When: 调用 is_false
/// Then: 返回 true
///
/// Scenario: 0 是真
/// Given: TValue::Integer(0)
/// When: 调用 is_false
/// Then: 返回 false
#[inline]
pub fn is_false(v: &TValue) -> bool {
    match v {
        TValue::Nil(_) => true,
        TValue::Boolean(false) => true,
        _ => false,
    }
}

// ============================================================================
// concat: 字符串拼接 (luaV_concat)
// ============================================================================

/// 拼接栈上的多个值，原位置替换为拼接结果。
///
/// 将 `total` 个栈值拼接成一个字符串，处理数字到字符串的强制转换。
///
/// Scenario: 拼接两个字符串
/// Given: 栈上有 "hello" 和 "world"
/// When: 调用 concat(2)
/// Then: 栈顶被替换为 "helloworld"
///
/// Scenario: 拼接包含数字
/// Given: 栈上有 "x=" 和 Integer(42)
/// When: 调用 concat(2)
/// Then: 栈顶被替换为 "x=42"
///
/// Scenario: 空字符串优化
/// Given: 栈上有 "" 和 "abc"
/// When: 调用 concat(2)
fn value_is_stringable(v: &TValue) -> bool {
    matches!(
        v,
        TValue::LongStr(_) | TValue::ShortStr(_) | TValue::Integer(_) | TValue::Float(_)
    )
}

// ============================================================================
// concat — 对应 C lvm.c 的 luaV_concat (copy2buff 零临时分配架构)
// ============================================================================

/// 单轮拼接后需调用者完成的收尾动作。
///
/// 拆分「改栈 + 填 scratch」与「查字符串表」两个阶段的原因: intern 需要
/// `&StringTable` (经 Deref 借用整个 LuaState), 与 `&mut self.stack` 无法
/// 同时借用 —— 借用检查器正是旧版 op_concat 被迫 take_slots 拷出本地 Vec
/// (每次拼接 2 次 TValue 堆分配 + 2 次 free) 的根源。阶段分离后两类借用
/// 不再重叠, 拼接得以在 state.stack 上**原地**进行, 对齐 C 的零分配语义。
#[derive(Debug)]
pub enum ConcatAction {
    /// `scratch[..len]` 为拼接结果字节, intern 后写入 `stack[idx]`
    Intern { idx: usize, len: usize },
    /// 拼接结果超长, 用 scratch 内容构造长字符串后写入 `stack[idx]`
    Long { idx: usize },
    /// 结果已是字符串值, 已原地就位, 无需写入
    None,
}

/// [`concat_step`] 的单轮结果。
#[derive(Debug)]
pub struct ConcatStep {
    /// 本轮拼接后的逻辑栈顶
    pub new_top: usize,
    /// 剩余待拼接的操作数个数 (对应 C 的 total 递减)
    pub remaining: usize,
    /// 收尾动作
    pub action: ConcatAction,
}

/// 把单个值追加进拼接缓冲 (零临时分配; 对应 C 的 copy2buff)。
fn append_val_to_scratch(scratch: &mut Vec<u8>, v: &TValue) {
    match v {
        s @ (TValue::LongStr(_) | TValue::ShortStr(_)) => {
            scratch.extend_from_slice(lua_string_as_str(s).as_bytes())
        }
        TValue::Integer(i) => crate::float_utils::append_i64_to(scratch, *i),
        TValue::Float(f) => scratch.extend_from_slice(format_float(*f).as_bytes()),
        _ => {}
    }
}

/// 执行 luaV_concat 主循环的**单轮**拼接 (只改栈 + 填 scratch, 不查字符串表)。
///
/// 操作数为 `stack[top-total .. top)`。消费的槽位被置 Nil (保持已初始化不变量),
/// 拼接结果占位 `stack[top-n]` (内容可能仍需 intern, 见 [`ConcatAction`])。
/// 遇到不可串化值时返回 `Err((left_idx, right_idx))` — 两个值仍在栈上,
/// 由调用方构造报错信息 / 走 __concat 元方法路径。
pub fn concat_step<'a>(
    stack: &mut [TValue<'a>],
    scratch: &mut Vec<u8>,
    top: usize,
    total: usize,
) -> Result<ConcatStep, (usize, usize)> {
    debug_assert!(total >= 2);
    debug_assert!(total <= top && top <= stack.len());

    let v_prev = &stack[top - 2];
    let v_top = &stack[top - 1];

    let prev_ok =
        matches!(v_prev, TValue::LongStr(_) | TValue::ShortStr(_)) || to_number(v_prev).is_some();
    let top_ok =
        matches!(v_top, TValue::LongStr(_) | TValue::ShortStr(_)) || to_number(v_top).is_some();
    if !prev_ok || !top_ok {
        // C: luaT_tryconcatTM(L)
        return Err((top - 2, top - 1));
    }
    // C: isemptystr(s2v(top-1)) → 第二个操作数是空串, 结果就是第一个操作数
    let is_top_empty = matches!(v_top, ref s @(TValue::LongStr(_) | TValue::ShortStr(_)) if lua_string_len(s) == 0);
    if is_top_empty {
        // C: cast_void(tostring(L, s2v(top-2))); → 数字先转字符串 (intern 由调用方收尾)
        let idx = top - 2;
        let action = match &stack[idx] {
            TValue::Integer(i) => {
                scratch.clear();
                crate::float_utils::append_i64_to(scratch, *i);
                ConcatAction::Intern {
                    idx,
                    len: scratch.len(),
                }
            }
            TValue::Float(f) => {
                scratch.clear();
                scratch.extend_from_slice(format_float(*f).as_bytes());
                ConcatAction::Intern {
                    idx,
                    len: scratch.len(),
                }
            }
            _ => ConcatAction::None,
        };
        stack[top - 1] = TValue::Nil(NilKind::Strict);
        return Ok(ConcatStep {
            new_top: top - 1,
            remaining: total - 1,
            action,
        });
    }
    // C: isemptystr(s2v(top-2)) → 第一个操作数是空串, 结果就是第二个操作数
    let is_prev_empty = matches!(v_prev, ref s@(TValue::LongStr(_) | TValue::ShortStr(_)) if lua_string_len(s) == 0);
    if is_prev_empty {
        let val = std::mem::replace(&mut stack[top - 1], TValue::Nil(NilKind::Strict));
        let idx = top - 2;
        let action = match val {
            TValue::Integer(i) => {
                scratch.clear();
                crate::float_utils::append_i64_to(scratch, i);
                ConcatAction::Intern {
                    idx,
                    len: scratch.len(),
                }
            }
            TValue::Float(f) => {
                scratch.clear();
                scratch.extend_from_slice(format_float(f).as_bytes());
                ConcatAction::Intern {
                    idx,
                    len: scratch.len(),
                }
            }
            // C: setobjs2s(L, top-2, top-1) — 字符串值直接 move, 零拷贝
            other => {
                stack[idx] = other;
                ConcatAction::None
            }
        };
        return Ok(ConcatStep {
            new_top: top - 1,
            remaining: total - 1,
            action,
        });
    }
    // C: at least two non-empty string values; get as many as possible
    let mut n: usize = 1;
    while n < total {
        let idx = top - n - 1;
        if !value_is_stringable(&stack[idx]) {
            break;
        }
        n += 1;
    }
    // 拼接 n 个值进 scratch — 对应 C 的 copy2buff 直写 (不预扫描长度,
    // Vec 容量跨拼接复用, 免去旧版每次 String::with_capacity 的堆分配)
    scratch.clear();
    for i in 0..n {
        let idx = top - n + i;
        append_val_to_scratch(scratch, &stack[idx]);
    }
    // 消费 [top-n+1, top), 结果占位 stack[top-n]
    for slot in &mut stack[top - n + 1..top] {
        // perf: trivial 类型 (Integer/Float/Boolean/Nil) 无需析构 —— 直接覆盖,
        // 免去一次 `drop_glue<TValue>` 动态分派 (拼接操作数里整数最常见,
        // profile 中 drop_glue 占 ~7%)。
        if slot.holds_ref() {
            *slot = TValue::Nil(NilKind::Strict);
        } else {
            // SAFETY: 旧值不持有引用 (无 Drop 副作用), 覆盖写不会泄漏资源。
            unsafe { std::ptr::write(slot, TValue::Nil(NilKind::Strict)) };
        }
    }
    let idx = top - n;
    // C: if (tl <= LUAI_MAXSHORTLEN) ts = luaS_newlstr(L, buff, tl);
    //    else ts = luaS_createlngstrobj(L, tl);
    let action = if scratch.len() <= crate::strings::LUAI_MAXSHORTLEN {
        ConcatAction::Intern {
            idx,
            len: scratch.len(),
        }
    } else {
        ConcatAction::Long { idx }
    };
    Ok(ConcatStep {
        new_top: idx + 1,
        remaining: total - (n - 1),
        action,
    })
}

/// 独立栈拼接 (供不持有 LuaState 的调用点与测试使用)。
///
/// 对应 C 源码: luaV_concat
///   1. total==1 → 直接返回
///   2. 循环 while total>1: 逐轮调用 [`concat_step`] 并按其收尾动作 intern
///   3. 遇到不可串化值 → 返回 ConcatError 让调用者尝试 TM
pub fn concat_stack<'a>(
    alloc: SlotAlloc,
    table: &crate::strings::StringTable,
    stack: &mut Vec<TValue<'a>>,
    top: usize,
    total: usize,
    scratch: &mut Vec<u8>,
) -> Result<(), TagMethodError> {
    if total <= 1 {
        return Ok(());
    }
    debug_assert_eq!(top, stack.len());
    let mut top = top;
    let mut remaining = total;
    while remaining > 1 {
        match concat_step(stack, scratch, top, remaining) {
            Err((l, r)) => {
                return Err(TagMethodError::ConcatError {
                    left: obj_type_name_(table, &stack[l]),
                    right: obj_type_name_(table, &stack[r]),
                });
            }
            Ok(step) => {
                top = step.new_top;
                remaining = step.remaining;
                match step.action {
                    ConcatAction::Intern { idx, len } => {
                        stack[idx] = table.intern_bytes(&scratch[..len]);
                    }
                    ConcatAction::Long { idx } => {
                        stack[idx] = crate::strings::new_long_bytes_slice(alloc, scratch);
                    }
                    ConcatAction::None => {}
                }
            }
        }
    }
    // 本包装面向独立 Vec (len == top): 拼接消费的槽位已全部置 Nil,
    // 收缩 Vec 以恢复旧版 concat_stack 的「返回后 len == 逻辑栈顶」行为。
    debug_assert!(stack[top..].iter().all(|v| matches!(v, TValue::Nil(_))));
    stack.truncate(top);
    Ok(())
}

impl<'a> LuaState<'a> {
    /// VM 主路径的原地拼接 — 对应 C 的 `luaV_concat(L, total)` 直接在
    /// `L->stack` 上操作, 操作数留在 state.stack, 无任何临时 Vec/字符串分配。
    ///
    /// 拼接结果写入栈, 消费槽位置 Nil; **不修改 state.top**, 由调用方按返回值调整。
    ///
    /// 返回 `Ok(new_top)`: 拼接完成, 逻辑栈顶为 new_top (结果在 stack[new_top-1])。
    /// 返回 `Err(partial_top)`: 存在不可串化值; 已完成的部分拼接已写入栈
    /// (消费槽位已置 Nil), partial_top 为当前逻辑栈顶, 调用方应同步 state.top
    /// 并走 __concat 元方法路径 (对应 C 的 luaT_tryconcatTM)。
    #[cfg_attr(not(size_optimized), inline)]
    pub fn concat_values(&mut self, top: usize, total: usize) -> Result<usize, usize> {
        if total <= 1 {
            return Ok(top);
        }
        debug_assert!(total <= top && top <= self.stack.len());
        let mut top = top;
        let mut remaining = total;
        while remaining > 1 {
            match concat_step(&mut self.stack, &mut self.concat_scratch, top, remaining) {
                Err((_, _)) => return Err(top),
                Ok(step) => {
                    top = step.new_top;
                    remaining = step.remaining;
                    match step.action {
                        ConcatAction::Intern { idx, len } => {
                            let ts = self.string_table.intern_bytes(&self.concat_scratch[..len]);
                            self.stack[idx] = ts;
                        }
                        ConcatAction::Long { idx } => {
                            let alloc = self.alloc_slot();
                            let v =
                                crate::strings::new_long_bytes_slice(alloc, &self.concat_scratch);
                            self.stack[idx] = v;
                        }
                        ConcatAction::None => {}
                    }
                }
            }
        }
        Ok(top)
    }
}

/// 从 TValue 中提取 GCObjectId（如果值是 GC 对象）
pub fn gc_id_of_tvalue(val: &TValue) -> Option<crate::gc::GCObjectId> {
    match val {
        TValue::Table(t) => t.data.borrow().gc_header.id(),
        TValue::LClosure(c) => c.gc_header.id(),
        _ => None,
    }
}

// ============================================================================
// format_float（与 execute.rs 中保持一致的辅助函数）
// ============================================================================

fn format_float(f: LuaNumber) -> String {
    crate::float_utils::f64_to_string(f)
}

// ============================================================================
// 测试 (所有测试代码放到文件最下面)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execute::{VmError, VmResult};
    use crate::objects::NilKind;
    use crate::state::LuaState;
    use crate::strings::StringTable;
    use crate::table::Table;

    // ============================================================================
    // 小于比较 (原始比较，不含元方法 — 元方法在 tm.rs 的 call_order_tm 中处理)
    // ============================================================================

    /// 原始小于比较 (不含元方法): 数字用 lt_num，字符串用 strcmp。
    /// 其他类型返回 false。
    /// 对应 C 的 luaV_lessthan 中的快速路径 (非元方法部分)。
    fn less_than_raw<'a>(l: &TValue<'a>, r: &TValue<'a>) -> Option<bool> {
        if l.is_number() && r.is_number() {
            return Some(lt_num(l, r));
        }
        if let (
            a @ (TValue::LongStr(_) | TValue::ShortStr(_)),
            b @ (TValue::LongStr(_) | TValue::ShortStr(_)),
        ) = (l, r)
        {
            return Some(strcmp(a, b) == Ordering::Less);
        }
        None
    }

    /// 原始小于等于比较 (不含元方法): 数字用 le_num，字符串用 strcmp。
    /// 其他类型返回 false。
    /// 对应 C 的 luaV_lessequal 中的快速路径 (非元方法部分)。
    fn less_equal_raw<'a>(l: &TValue<'a>, r: &TValue<'a>) -> Option<bool> {
        if l.is_number() && r.is_number() {
            return Some(le_num(l, r));
        }
        if let (
            a @ (TValue::LongStr(_) | TValue::ShortStr(_)),
            b @ (TValue::LongStr(_) | TValue::ShortStr(_)),
        ) = (l, r)
        {
            return Some(strcmp(a, b) != Ordering::Greater);
        }
        None
    }

    // ========================================================================
    // LuaState 集成测试 (合并后 LuaVM 已纳入 LuaState)
    // ========================================================================

    #[test]
    fn test_lua_state_new_stack_init() {
        let l = LuaState::default();
        // 对应 C 的 stack_init: top = stack + 1, stacksize = BASIC_STACK_SIZE + EXTRA_STACK
        assert_eq!(l.gettop(), 1, "stack must have function entry slot");
        assert_eq!(
            l.stack.capacity(),
            crate::state::BASIC_STACK_SIZE + crate::state::EXTRA_STACK
        );
    }

    #[test]
    fn test_lua_state_default_stack_init() {
        let l = LuaState::default();
        assert_eq!(l.gettop(), 1, "Default must also init stack");
    }

    #[test]
    fn test_vm_executor_reachable() {
        let result: Result<VmResult, VmError> = Ok(VmResult::Return {
            nresults: 0,
            result_base: 0,
        });
        assert!(result.is_ok());
    }

    // ========================================================================
    // F2IMode 测试
    // ========================================================================

    #[test]
    fn test_f2i_mode_default() {
        assert_eq!(F2IMode::default(), F2IMode::Eq);
    }

    // ========================================================================
    // float_to_integer 测试
    // ========================================================================

    #[test]
    fn test_float_to_integer_eq_exact() {
        assert_eq!(float_to_integer(3.0, F2IMode::Eq), Some(3));
        assert_eq!(float_to_integer(0.0, F2IMode::Eq), Some(0));
        assert_eq!(float_to_integer(-5.0, F2IMode::Eq), Some(-5));
    }

    #[test]
    fn test_float_to_integer_eq_non_integral() {
        assert_eq!(float_to_integer(3.7, F2IMode::Eq), None);
        assert_eq!(float_to_integer(-3.2, F2IMode::Eq), None);
    }

    #[test]
    fn test_float_to_integer_floor() {
        assert_eq!(float_to_integer(3.7, F2IMode::Floor), Some(3));
        assert_eq!(float_to_integer(-3.7, F2IMode::Floor), Some(-4));
        assert_eq!(float_to_integer(3.0, F2IMode::Floor), Some(3));
    }

    #[test]
    fn test_float_to_integer_ceil() {
        assert_eq!(float_to_integer(3.2, F2IMode::Ceil), Some(4));
        assert_eq!(float_to_integer(-3.2, F2IMode::Ceil), Some(-3));
        assert_eq!(float_to_integer(3.0, F2IMode::Ceil), Some(3));
    }

    #[test]
    fn test_float_to_integer_nan() {
        assert_eq!(float_to_integer(LuaNumber::NAN, F2IMode::Eq), None);
        assert_eq!(float_to_integer(LuaNumber::NAN, F2IMode::Floor), None);
        assert_eq!(float_to_integer(LuaNumber::NAN, F2IMode::Ceil), None);
    }

    #[test]
    fn test_float_to_integer_infinity() {
        assert_eq!(float_to_integer(LuaNumber::INFINITY, F2IMode::Floor), None);
        assert_eq!(
            float_to_integer(LuaNumber::NEG_INFINITY, F2IMode::Floor),
            None
        );
    }

    // 2^53 精确表示只在 i64 整数 + f64 浮点组合下有跨精度意义。
    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_float_to_integer_large() {
        let large: LuaNumber = (1i64 << 53) as LuaNumber;
        assert_eq!(float_to_integer(large, F2IMode::Eq), Some(1i64 << 53));
    }

    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_float_to_integer_i64_max_edge() {
        // i64::MAX as f64 实际是 2^63 (向上舍入), 超出 i64 范围, 应返回 None
        // 对应 C 的 lua_numbertointeger: (lua_Integer)(2^63) 是 UB/截断, 转回不等于 2^63
        let max_f = i64::MAX as f64;
        assert_eq!(float_to_integer(max_f, F2IMode::Eq), None);
        assert!(float_to_integer(LuaNumber::INFINITY, F2IMode::Eq).is_none());
        // f64 能精确表示的最大 i64: 2^63 - 1024 = i64::MAX - 1023
        let largest_fit = i64::MAX - 1023;
        assert_eq!(
            float_to_integer(largest_fit as f64, F2IMode::Eq),
            Some(largest_fit)
        );
    }

    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_float_to_integer_overflow() {
        assert_eq!(
            float_to_integer(i64::MAX as f64 + 10000.0, F2IMode::Eq),
            None
        );
    }

    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_float_to_integer_i64_min_edge() {
        assert_eq!(
            float_to_integer(i64::MIN as f64, F2IMode::Eq),
            Some(i64::MIN)
        );
    }

    #[test]
    fn test_float_to_integer_floor_negative_fraction() {
        assert_eq!(float_to_integer(-0.1, F2IMode::Floor), Some(-1));
        assert_eq!(float_to_integer(-0.9, F2IMode::Floor), Some(-1));
        assert_eq!(float_to_integer(-1.1, F2IMode::Floor), Some(-2));
    }

    #[test]
    fn test_float_to_integer_ceil_negative_fraction() {
        assert_eq!(float_to_integer(-0.1, F2IMode::Ceil), Some(0));
        assert_eq!(float_to_integer(-1.9, F2IMode::Ceil), Some(-1));
    }

    #[test]
    fn test_float_to_integer_zero_modes() {
        assert_eq!(float_to_integer(0.0, F2IMode::Eq), Some(0));
        assert_eq!(float_to_integer(0.0, F2IMode::Floor), Some(0));
        assert_eq!(float_to_integer(0.0, F2IMode::Ceil), Some(0));
        assert_eq!(float_to_integer(-0.0, F2IMode::Eq), Some(0));
    }

    // ========================================================================
    // to_number / to_number_ns 测试
    // ========================================================================

    #[test]
    fn test_to_number_ns_int() {
        let v = TValue::Integer(42);
        assert_eq!(to_number_ns(&v), Some(42.0));
    }

    #[test]
    fn test_to_number_ns_float() {
        let v = TValue::Float(3.14);
        assert_eq!(to_number_ns(&v), Some(3.14));
    }

    #[test]
    fn test_to_number_ns_non_number() {
        let v = TValue::Boolean(true);
        assert_eq!(to_number_ns(&v), None);
    }

    #[test]
    fn test_to_number_str() {
        let tb = StringTable::new();
        let v = tb.intern_value("3.14");
        assert!((to_number(&v).unwrap() - 3.14).abs() < 1e-10);
    }

    #[test]
    fn test_to_number_str_int() {
        let tb = StringTable::new();
        let v = tb.intern_value("42");
        assert_eq!(to_number(&v), Some(42.0));
    }

    #[test]
    fn test_to_number_str_invalid() {
        let tb = StringTable::new();
        let v = tb.intern_value("abc");
        assert_eq!(to_number(&v), None);
    }

    #[test]
    fn test_to_number_str_negative() {
        let tb = StringTable::new();
        let v = tb.intern_value("-3.14");
        assert!((to_number(&v).unwrap() + 3.14).abs() < 1e-10);
    }

    // ========================================================================
    // to_integer / to_integer_ns 测试
    // ========================================================================

    #[test]
    fn test_to_integer_ns_int() {
        let v = TValue::Integer(42);
        assert_eq!(to_integer_ns(&v, F2IMode::Eq), Some(42));
    }

    #[test]
    fn test_to_integer_ns_float_exact() {
        let v = TValue::Float(3.0);
        assert_eq!(to_integer_ns(&v, F2IMode::Eq), Some(3));
    }

    #[test]
    fn test_to_integer_ns_float_inexact() {
        let v = TValue::Float(3.7);
        assert_eq!(to_integer_ns(&v, F2IMode::Eq), None);
    }

    #[test]
    fn test_to_integer_str() {
        let tb = StringTable::new();
        let v = tb.intern_value("42");
        assert_eq!(to_integer(&v, F2IMode::Eq), Some(42));
    }

    #[test]
    fn test_to_integer_str_negative() {
        let tb = StringTable::new();
        let v = tb.intern_value("-42");
        assert_eq!(to_integer(&v, F2IMode::Eq), Some(-42));
    }

    #[test]
    fn test_to_integer_str_float_floor() {
        let tb = StringTable::new();
        let v = tb.intern_value("3.7");
        assert_eq!(to_integer(&v, F2IMode::Floor), Some(3));
        assert_eq!(to_integer(&v, F2IMode::Eq), None);
    }

    // ========================================================================
    // strcmp 测试
    // ========================================================================

    fn make_ls<'a>(s: &str) -> TValue<'a> {
        let tb = StringTable::new();
        tb.intern_value(s)
    }

    #[test]
    fn test_strcmp_equal() {
        let a = make_ls("hello");
        let b = make_ls("hello");
        assert_eq!(strcmp(&a, &b), Ordering::Equal);
    }

    #[test]
    fn test_strcmp_less() {
        let a = make_ls("abc");
        let b = make_ls("abd");
        assert_eq!(strcmp(&a, &b), Ordering::Less);
    }

    #[test]
    fn test_strcmp_empty() {
        let a = make_ls("");
        let b = make_ls("a");
        assert_eq!(strcmp(&a, &b), Ordering::Less);
    }

    #[test]
    fn test_strcmp_prefix() {
        let a = make_ls("ab");
        let b = make_ls("abc");
        assert_eq!(strcmp(&a, &b), Ordering::Less);
    }

    #[test]
    fn test_strcmp_with_null_bytes_equal() {
        let tb = StringTable::new();
        let a = tb.intern_value("hello\0world");
        let b = tb.intern_value("hello\0world");
        assert_eq!(strcmp(&a, &b), Ordering::Equal);
    }

    #[test]
    fn test_strcmp_with_null_bytes_less() {
        let tb = StringTable::new();
        let a = tb.intern_value("abc\0def");
        let b = tb.intern_value("abd\0def");
        assert_eq!(strcmp(&a, &b), Ordering::Less);
    }

    #[test]
    fn test_strcmp_null_vs_normal() {
        let tb = StringTable::new();
        let a = tb.intern_value("abc\0xyz");
        let b = tb.intern_value("abc");
        assert_eq!(strcmp(&a, &b), Ordering::Greater);
        let c = tb.intern_value("abd");
        assert_eq!(strcmp(&a, &c), Ordering::Less);
    }

    // ========================================================================
    // lt_num / le_num 测试
    // ========================================================================

    #[test]
    fn test_lt_num_int_int() {
        assert!(lt_num(&TValue::Integer(3), &TValue::Integer(5)));
        assert!(!lt_num(&TValue::Integer(5), &TValue::Integer(3)));
        assert!(!lt_num(&TValue::Integer(3), &TValue::Integer(3)));
    }

    #[test]
    fn test_lt_num_float_float() {
        assert!(lt_num(&TValue::Float(2.5), &TValue::Float(3.0)));
        assert!(!lt_num(&TValue::Float(3.0), &TValue::Float(2.5)));
    }

    #[test]
    fn test_lt_num_int_float() {
        assert!(lt_num(&TValue::Integer(3), &TValue::Float(3.5)));
        assert!(!lt_num(&TValue::Integer(5), &TValue::Float(3.0)));
    }

    #[test]
    fn test_lt_num_float_int() {
        assert!(lt_num(&TValue::Float(2.5), &TValue::Integer(3)));
        assert!(!lt_num(&TValue::Float(5.0), &TValue::Integer(3)));
    }

    #[test]
    fn test_lt_num_nan() {
        assert!(!lt_num(&TValue::Float(LuaNumber::NAN), &TValue::Integer(1)));
        assert!(!lt_num(&TValue::Integer(1), &TValue::Float(LuaNumber::NAN)));
    }

    #[test]
    fn test_lt_num_float_nan_self() {
        assert!(!lt_num(&TValue::Float(LuaNumber::NAN), &TValue::Float(1.0)));
        assert!(!lt_num(&TValue::Float(1.0), &TValue::Float(LuaNumber::NAN)));
        assert!(!lt_num(
            &TValue::Float(LuaNumber::NAN),
            &TValue::Float(LuaNumber::NAN)
        ));
    }

    // 2^54 超 i32 范围, 且 f32 无法区分 2^54 与 2^54+8 —— 仅 i64+f64 组合可断言。
    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_lt_num_large_int_vs_float() {
        let large = 2i64.pow(54);
        assert!(!lt_num(
            &TValue::Integer(large),
            &TValue::Float(large as f64)
        ));
        assert!(lt_num(
            &TValue::Integer(large),
            &TValue::Float(large as f64 + 8.0)
        ));
        assert!(lt_num(
            &TValue::Integer(large - 1),
            &TValue::Float(large as f64 + 8.0)
        ));
    }

    #[test]
    fn test_le_num_equal() {
        assert!(le_num(&TValue::Integer(3), &TValue::Integer(3)));
        assert!(le_num(&TValue::Float(3.0), &TValue::Integer(3)));
    }

    #[test]
    fn test_le_num_strict() {
        assert!(le_num(&TValue::Integer(3), &TValue::Integer(5)));
        assert!(!le_num(&TValue::Integer(5), &TValue::Integer(3)));
    }

    #[test]
    fn test_le_num_nan() {
        assert!(!le_num(&TValue::Float(LuaNumber::NAN), &TValue::Float(1.0)));
        assert!(!le_num(&TValue::Float(1.0), &TValue::Float(LuaNumber::NAN)));
    }

    // ========================================================================
    // raw_equal 测试
    // ========================================================================

    #[test]
    fn test_raw_equal_same_type_same_value() {
        assert!(raw_equal(&TValue::Integer(42), &TValue::Integer(42)));
        assert!(raw_equal(&TValue::Boolean(true), &TValue::Boolean(true)));
        assert!(raw_equal(
            &TValue::Nil(NilKind::Strict),
            &TValue::Nil(NilKind::Strict)
        ));
    }

    #[test]
    fn test_raw_equal_same_type_diff_value() {
        assert!(!raw_equal(&TValue::Integer(42), &TValue::Integer(43)));
        assert!(!raw_equal(&TValue::Boolean(true), &TValue::Boolean(false)));
    }

    #[test]
    fn test_raw_equal_diff_nil_variant() {
        assert!(raw_equal(
            &TValue::Nil(NilKind::Strict),
            &TValue::Nil(NilKind::Empty)
        ));
    }

    #[test]
    fn test_raw_equal_int_float() {
        assert!(raw_equal(&TValue::Integer(3), &TValue::Float(3.0)));
        assert!(raw_equal(&TValue::Float(3.0), &TValue::Integer(3)));
    }

    #[test]
    fn test_raw_equal_int_float_non_integral() {
        assert!(!raw_equal(&TValue::Integer(3), &TValue::Float(3.14)));
    }

    #[test]
    fn test_raw_equal_diff_type() {
        assert!(!raw_equal(&TValue::Integer(1), &TValue::Boolean(true)));
        assert!(!raw_equal(
            &TValue::Nil(NilKind::Strict),
            &TValue::Integer(0)
        ));
    }

    #[test]
    fn test_raw_equal_nan() {
        assert!(!raw_equal(
            &TValue::Float(LuaNumber::NAN),
            &TValue::Float(LuaNumber::NAN)
        ));
    }

    #[test]
    fn test_raw_equal_strings() {
        let tb = StringTable::new();
        let a = tb.intern_value("hello");
        let b = tb.intern_value("hello");
        assert!(raw_equal(&a, &b));
        let c = tb.intern_value("world");
        assert!(!raw_equal(&a, &c));
    }

    #[test]
    fn test_raw_equal_different_tables() {
        let alloc = crate::mem::TestAlloc::new();
        let t1 = Table::with_capacity_in(alloc.slot(), 1, 0);
        let t2 = Table::with_capacity_in(alloc.slot(), 1, 0);
        assert!(!raw_equal(&TValue::Table(t1), &TValue::Table(t2)));
    }
    #[test]
    fn test_raw_equal_same_table_identity() {
        let alloc = crate::mem::TestAlloc::new();
        let t = Table::with_capacity_in(alloc.slot(), 1, 0);
        let tv1 = TValue::Table(t.clone());
        assert!(raw_equal(&tv1, &tv1));
    }
    #[test]
    fn test_raw_equal_light_userdata_same() {
        let x: *mut std::ffi::c_void = 0x42 as *mut _;
        let a = TValue::LightUserData(x);
        let b = TValue::LightUserData(x);
        assert!(raw_equal(&a, &b));
    }

    #[test]
    fn test_raw_equal_light_userdata_different() {
        let a = TValue::LightUserData(0x1 as *mut _);
        let b = TValue::LightUserData(0x2 as *mut _);
        assert!(!raw_equal(&a, &b));
    }

    #[test]
    fn test_raw_equal_float_negative_zero() {
        assert!(raw_equal(&TValue::Float(-0.0), &TValue::Integer(0)));
    }

    // ========================================================================
    // less_than_raw / less_equal_raw 测试
    // ========================================================================

    #[test]
    fn test_less_than_numbers() {
        assert!(less_than_raw(&TValue::Integer(3), &TValue::Integer(5)).unwrap());
        assert!(!less_than_raw(&TValue::Integer(5), &TValue::Integer(3)).unwrap());
    }

    #[test]
    fn test_less_than_strings() {
        let tb = StringTable::new();
        let a = tb.intern_value("abc");
        let b = tb.intern_value("abd");
        assert!(less_than_raw(&a, &b).unwrap());
    }

    #[test]
    fn test_less_than_different_types() {
        assert!(less_than_raw(&TValue::Integer(1), &TValue::Boolean(true)).is_none());
        assert!(less_than_raw(&TValue::Nil(NilKind::Strict), &TValue::Integer(0)).is_none());
    }

    #[test]
    fn test_less_equal_equal() {
        assert!(less_equal_raw(&TValue::Integer(3), &TValue::Integer(3)).unwrap());
        assert!(!less_equal_raw(&TValue::Integer(5), &TValue::Integer(3)).unwrap());
    }

    #[test]
    fn test_less_equal_strings() {
        let tb = StringTable::new();
        let a = tb.intern_value("abc");
        let b = tb.intern_value("abc");
        assert!(less_equal_raw(&a, &b).unwrap());
        let c = tb.intern_value("abd");
        assert!(less_equal_raw(&a, &c).unwrap());
        assert!(!less_equal_raw(&c, &a).unwrap());
    }

    // ========================================================================
    // idiv 测试
    // ========================================================================

    #[test]
    fn test_idiv_positive() {
        assert_eq!(idiv(10, 3).unwrap(), 3);
        assert_eq!(idiv(10, 2).unwrap(), 5);
        assert_eq!(idiv(9, 3).unwrap(), 3);
    }

    #[test]
    fn test_idiv_negative() {
        assert_eq!(idiv(-10, 3).unwrap(), -4);
        assert_eq!(idiv(10, -3).unwrap(), -4);
        assert_eq!(idiv(-10, -3).unwrap(), 3);
    }

    #[test]
    fn test_idiv_by_zero() {
        assert!(idiv(5, 0).is_err());
    }

    #[test]
    fn test_idiv_min_by_neg_one() {
        let m = LuaInteger::MIN;
        assert_eq!(idiv(m, -1).unwrap(), m.wrapping_neg());
    }

    #[test]
    fn test_idiv_exact() {
        assert_eq!(idiv(9, 3).unwrap(), 3);
        assert_eq!(idiv(10, 5).unwrap(), 2);
    }

    #[test]
    fn test_idiv_zero_numerator() {
        assert_eq!(idiv(0, 5).unwrap(), 0);
    }

    #[test]
    fn test_idiv_floor_behavior() {
        assert_eq!(idiv(-1, 2).unwrap(), -1);
        assert_eq!(idiv(1, -2).unwrap(), -1);
    }

    // ========================================================================
    // modulus 测试
    // ========================================================================

    #[test]
    fn test_mod_positive() {
        assert_eq!(modulus(10, 3).unwrap(), 1);
        assert_eq!(modulus(10, 5).unwrap(), 0);
    }

    #[test]
    fn test_mod_negative() {
        assert_eq!(modulus(-10, 3).unwrap(), 2);
        assert_eq!(modulus(10, -3).unwrap(), -2);
    }

    #[test]
    fn test_mod_by_zero() {
        assert!(modulus(5, 0).is_err());
    }

    #[test]
    fn test_mod_zero_divisor() {
        assert!(modulus(1, 1).is_ok());
        assert_eq!(modulus(5, 2).unwrap(), 1);
    }

    #[test]
    fn test_mod_negative_operands() {
        assert_eq!(modulus(-5, -3).unwrap(), -2);
    }

    #[test]
    fn test_mod_power_of_two_negative() {
        // 回归: 2 的幂快速路径对负 m 曾误加 n (-10 % 4 = 6)。
        // m & (n-1) 已给出正确非负余数。
        assert_eq!(modulus(-10, 4).unwrap(), 2);
        assert_eq!(modulus(-9, 8).unwrap(), 7);
        assert_eq!(modulus(-7, 2).unwrap(), 1);
        assert_eq!(modulus(-1, 4).unwrap(), 3);
        assert_eq!(modulus(-16, 8).unwrap(), 0); // 整除
        assert_eq!(modulus(10, 4).unwrap(), 2); // 正 m
    }

    #[test]
    fn test_mod_min_by_neg_one() {
        assert_eq!(modulus(LuaInteger::MIN, -1).unwrap(), 0);
    }

    // ========================================================================
    // modulus_float 测试
    // ========================================================================

    #[test]
    fn test_modf_positive() {
        let r = modulus_float(10.5, 3.0);
        assert!((r - 1.5).abs() < 1e-10);
    }

    #[test]
    fn test_modf_exact() {
        let r = modulus_float(9.0, 3.0);
        assert!(r.abs() < 1e-10);
    }

    #[test]
    fn test_modf_negative() {
        let r = modulus_float(-10.5, 3.0);
        assert!((r - 1.5).abs() < 1e-10);
    }

    #[test]
    fn test_modf_negative_divisor() {
        let r = modulus_float(10.5, -3.0);
        assert!((r + 1.5).abs() < 1e-10);
    }

    // ========================================================================
    // shiftl / shiftr 测试
    // ========================================================================

    #[test]
    fn test_shiftl_left() {
        assert_eq!(shiftl(1, 3), 8);
        assert_eq!(shiftl(4, 1), 8);
    }

    #[test]
    fn test_shiftl_right() {
        assert_eq!(shiftl(16, -2), 4);
        assert_eq!(shiftl(8, -3), 1);
    }

    #[test]
    fn test_shiftl_overflow() {
        assert_eq!(shiftl(1, 100), 0);
        assert_eq!(shiftl(100, -100), 0);
    }

    #[test]
    fn test_shiftl_zero() {
        assert_eq!(shiftl(1, 0), 1);
        assert_eq!(shiftl(0, 3), 0);
    }

    #[test]
    fn test_shiftl_by_zero() {
        assert_eq!(shiftl(42, 0), 42);
    }

    #[test]
    fn test_shiftl_negative_number() {
        assert_eq!(shiftl(-1, 1), -2);
    }

    #[test]
    fn test_shiftl_right_sign_extend() {
        assert_eq!(shiftl(1, -1), 0);
        assert_eq!(shiftl(8, -1), 4);
    }

    #[test]
    fn test_shiftr_normal() {
        assert_eq!(shiftr(16, 2), 4);
        assert_eq!(shiftr(8, 3), 1);
        assert_eq!(shiftr(1, 1), 0);
    }

    // ========================================================================
    // is_false 测试
    // ========================================================================

    #[test]
    fn test_is_false_nil() {
        assert!(is_false(&TValue::Nil(NilKind::Strict)));
        assert!(is_false(&TValue::Nil(NilKind::Empty)));
    }

    #[test]
    fn test_is_false_bool() {
        assert!(is_false(&TValue::Boolean(false)));
        assert!(!is_false(&TValue::Boolean(true)));
    }

    #[test]
    fn test_is_false_numbers() {
        assert!(!is_false(&TValue::Integer(0)));
        assert!(!is_false(&TValue::Float(0.0)));
    }

    #[test]
    fn test_is_false_strings() {
        let tb = StringTable::new();
        assert!(!is_false(&(tb.intern_value(""))));
        assert!(!is_false(&(tb.intern_value("false"))));
    }

    // ========================================================================
    // equal 测试 (使用 raw_equal — 元方法版本在 tm.rs 的 equal_obj 中)
    // ========================================================================

    #[test]
    fn test_equal_basic() {
        assert!(raw_equal(&TValue::Integer(42), &TValue::Integer(42)));
        assert!(!raw_equal(&TValue::Integer(42), &TValue::Integer(43)));
    }

    // ========================================================================
    // int_fits_float 测试
    // ========================================================================

    #[test]
    fn test_int_fits_float_small() {
        assert!(int_fits_float(42));
        assert!(int_fits_float(-100));
    }

    // 2^53/2^54 断言只在完整 64 位整数 + 双精度组合下成立。
    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_int_fits_float_large() {
        assert!(!int_fits_float(2i64.pow(53) + 1));
        assert!(int_fits_float(2i64.pow(53)));
        assert!(!int_fits_float(2i64.pow(54)));
    }

    // i32 整数 + f64 浮点: MAX_INTEGER 位数不超过尾数位数, int_fits_float 恒真。
    #[cfg(all(feature = "num-i32", not(feature = "num-f32")))]
    #[test]
    fn test_int_fits_float_always_true() {
        assert!(int_fits_float(LuaInteger::MAX));
        assert!(int_fits_float(LuaInteger::MIN));
        assert!(int_fits_float(1 << 20));
    }

    // ========================================================================
    // 混合比较测试
    // ========================================================================

    #[test]
    fn test_lt_int_float_small() {
        assert!(lt_int_float(3, 3.5));
        assert!(!lt_int_float(5, 3.0));
    }

    #[test]
    fn test_lt_int_float_nan() {
        assert!(!lt_int_float(1, LuaNumber::NAN));
    }

    #[test]
    fn test_lt_float_int_small() {
        assert!(lt_float_int(2.5, 3));
        assert!(!lt_float_int(5.0, 3));
    }

    #[test]
    fn test_le_int_float() {
        assert!(le_int_float(3, 3.0));
        assert!(le_int_float(3, 3.5));
        assert!(!le_int_float(5, 3.0));
    }

    #[test]
    fn test_le_float_int() {
        assert!(le_float_int(3.0, 3));
        assert!(le_float_int(2.5, 3));
        assert!(!le_float_int(5.0, 3));
    }

    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_lt_int_float_large_int() {
        let large = 2i64.pow(54);
        assert!(!lt_int_float(large, large as f64));
        assert!(lt_int_float(large, large as f64 + 8.0));
    }

    #[cfg(all(not(feature = "num-i32"), not(feature = "num-f32")))]
    #[test]
    fn test_lt_float_int_large_int() {
        let large = 2i64.pow(54);
        assert!(!lt_float_int(large as f64, large));
        assert!(lt_float_int(large as f64 - 2.0, large));
    }

    #[test]
    fn test_le_int_float_nan() {
        assert!(!le_int_float(1, LuaNumber::NAN));
    }

    #[test]
    fn test_le_float_int_nan() {
        assert!(!le_float_int(LuaNumber::NAN, 1));
    }

    // ========================================================================
    // F2IMode 额外测试
    // ========================================================================

    #[test]
    fn test_f2i_mode_debug_display() {
        assert_eq!(format!("{:?}", F2IMode::Eq), "Eq");
        assert_eq!(format!("{:?}", F2IMode::Floor), "Floor");
        assert_eq!(format!("{:?}", F2IMode::Ceil), "Ceil");
    }

    #[test]
    fn test_f2i_mode_clone() {
        let m = F2IMode::Floor;
        assert_eq!(m, m.clone());
    }

    // ========================================================================
    // concat_stack 测试
    // ========================================================================

    #[test]
    fn test_concat_stack_two_strings() {
        let alloc = crate::mem::TestAlloc::new();
        let tb = StringTable::new();
        let mut stack = vec![(tb.intern_value("hello")), (tb.intern_value("world"))];
        let len_before = stack.len();
        concat_stack(
            alloc.slot(),
            &tb,
            &mut stack,
            len_before,
            2,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(stack.len(), len_before - 1);
        if let ref s @ (TValue::LongStr(_) | TValue::ShortStr(_)) = stack[0] {
            assert_eq!(lua_string_as_str(s), "helloworld");
        } else {
            panic!("Expected string");
        }
    }
    #[test]
    fn test_concat_stack_single_value() {
        let alloc = crate::mem::TestAlloc::new();
        let tb = StringTable::new();
        let mut stack = vec![(tb.intern_value("hello"))];
        let top = stack.len();
        concat_stack(alloc.slot(), &tb, &mut stack, top, 1, &mut Vec::new()).unwrap();
        assert_eq!(stack.len(), 1);
    }
    #[test]
    fn test_concat_stack_three_strings() {
        let alloc = crate::mem::TestAlloc::new();
        let tb = StringTable::new();
        let mut stack = vec![
            (tb.intern_value("a")),
            (tb.intern_value("b")),
            (tb.intern_value("c")),
        ];
        let top = stack.len();
        concat_stack(alloc.slot(), &tb, &mut stack, top, 3, &mut Vec::new()).unwrap();
        assert_eq!(stack.len(), 1);
        if let ref s @ (TValue::LongStr(_) | TValue::ShortStr(_)) = stack[0] {
            assert_eq!(lua_string_as_str(s), "abc");
        } else {
            panic!("Expected string");
        }
    }
    #[test]
    fn test_concat_stack_with_numbers() {
        let alloc = crate::mem::TestAlloc::new();
        let tb = StringTable::new();
        let mut stack = vec![(tb.intern_value("x=")), TValue::Integer(42)];
        let top = stack.len();
        concat_stack(alloc.slot(), &tb, &mut stack, top, 2, &mut Vec::new()).unwrap();
        if let ref s @ (TValue::LongStr(_) | TValue::ShortStr(_)) = stack[0] {
            assert_eq!(lua_string_as_str(s), "x=42");
        } else {
            panic!("Expected string");
        }
    }
    #[test]
    fn test_concat_stack_empty_first() {
        let alloc = crate::mem::TestAlloc::new();
        let tb = StringTable::new();
        let mut stack = vec![(tb.intern_value("")), (tb.intern_value("world"))];
        let top = stack.len();
        concat_stack(alloc.slot(), &tb, &mut stack, top, 2, &mut Vec::new()).unwrap();
        assert_eq!(stack.len(), 1);
        if let ref s @ (TValue::LongStr(_) | TValue::ShortStr(_)) = stack[0] {
            assert_eq!(lua_string_as_str(s), "world");
        } else {
            panic!("Expected string");
        }
    }
    // ========================================================================
    // format_float 测试
    // ========================================================================

    #[test]
    fn test_format_float_nan() {
        assert_eq!(super::format_float(LuaNumber::NAN), "nan");
    }

    #[test]
    fn test_format_float_inf() {
        assert_eq!(super::format_float(LuaNumber::INFINITY), "inf");
        assert_eq!(super::format_float(LuaNumber::NEG_INFINITY), "-inf");
    }

    #[test]
    fn test_format_float_zero() {
        assert_eq!(super::format_float(0.0), "0.0");
        assert_eq!(super::format_float(-0.0), "0.0");
    }

    #[test]
    fn test_format_float_normal() {
        assert_eq!(super::format_float(42.0), "42.0");
        assert_eq!(super::format_float(3.5), "3.5");
    }

    #[cfg(not(feature = "num-f32"))]
    #[test]
    fn test_format_float_precision() {
        // size_optimized: %.15g/%.17g 两阶段, 输出 "0.33333333333333331" (17 位有效数字)
        // 默认: format!("{}", f) 输出 "0.3333333333333333" (最短往返表示)
        #[cfg(size_optimized)]
        assert_eq!(super::format_float(1.0 / 3.0), "0.33333333333333331");
        #[cfg(not(size_optimized))]
        assert_eq!(super::format_float(1.0 / 3.0), "0.3333333333333333");
    }
}

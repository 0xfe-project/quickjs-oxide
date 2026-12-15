//! Internal `tachyon_abi_v1` C ABI for AOT-compiled JavaScript functions.
//!
//! Unlike `tachyon-ffi` (the external C embedder API with slot tables and
//! handle release), `tachyon-abi` operates directly on `oxide_core::AotCx` and
//! raw 64-bit NaN-boxed `oxide_core::Value` bit patterns.

#![allow(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::ffi::c_void;
use core::slice;

use oxide_core::{AotCx, AotStatus, CmpOp, RootMark, Value};
use safer_ffi::prelude::*;

/// Status returned by `tachyon_abi_v1` runtime helpers and AOT entry points.
#[derive_ReprC]
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TachyonAbiStatus {
    /// Call succeeded; any output value was written to `out_val`.
    Ok = 0,
    /// A JavaScript exception is pending on `AotCx`.
    Threw = 1,
    /// AOT entry requests fallback to the bytecode interpreter.
    Fallback = 2,
}

impl From<AotStatus> for TachyonAbiStatus {
    #[inline]
    fn from(status: AotStatus) -> Self {
        match status {
            AotStatus::Ok => TachyonAbiStatus::Ok,
            AotStatus::Threw => TachyonAbiStatus::Threw,
            AotStatus::Fallback => TachyonAbiStatus::Fallback,
        }
    }
}

impl From<TachyonAbiStatus> for AotStatus {
    #[inline]
    fn from(status: TachyonAbiStatus) -> Self {
        match status {
            TachyonAbiStatus::Ok => AotStatus::Ok,
            TachyonAbiStatus::Threw => AotStatus::Threw,
            TachyonAbiStatus::Fallback => AotStatus::Fallback,
        }
    }
}

/// Relational comparison operator for `tachyon_cmp`.
#[derive_ReprC]
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TachyonAbiCmpOp {
    Lt = 0,
    Lte = 1,
    Gt = 2,
    Gte = 3,
}

impl From<TachyonAbiCmpOp> for CmpOp {
    #[inline]
    fn from(op: TachyonAbiCmpOp) -> Self {
        match op {
            TachyonAbiCmpOp::Lt => CmpOp::Lt,
            TachyonAbiCmpOp::Lte => CmpOp::Lte,
            TachyonAbiCmpOp::Gt => CmpOp::Gt,
            TachyonAbiCmpOp::Gte => CmpOp::Gte,
        }
    }
}

/// Borrowed UTF-8 byte slice passed from C.
#[derive_ReprC]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TachyonAbiStr {
    pub ptr: *const u8,
    pub len: usize,
}

impl TachyonAbiStr {
    #[inline]
    unsafe fn as_str<'a>(self) -> &'a str {
        if self.len == 0 || self.ptr.is_null() {
            return "";
        }
        let bytes = unsafe { slice::from_raw_parts(self.ptr, self.len) };
        core::str::from_utf8(bytes).unwrap_or("")
    }
}

#[inline]
unsafe fn cx_mut<'a>(cx: *mut c_void) -> &'a mut AotCx<'a> {
    debug_assert!(!cx.is_null(), "null AotCx pointer");
    unsafe { &mut *(cx as *mut AotCx<'a>) }
}

#[inline]
unsafe fn cx_ref<'a>(cx: *const c_void) -> &'a AotCx<'a> {
    debug_assert!(!cx.is_null(), "null AotCx pointer");
    unsafe { &*(cx as *const AotCx<'a>) }
}

// ---- GC RootStack ----

/// Returns the current `RootStack` depth mark.
#[ffi_export]
pub extern "C" fn tachyon_root_mark(cx: *mut c_void) -> usize {
    let cx = unsafe { cx_mut(cx) };
    cx.root_mark().as_usize()
}

/// Pushes a raw 64-bit `Value` onto the heap's `RootStack`.
#[ffi_export]
pub extern "C" fn tachyon_root_push(cx: *mut c_void, value: u64) {
    let cx = unsafe { cx_mut(cx) };
    cx.root_push(Value::from_bits(value));
}

/// Restores the `RootStack` to `mark`.
#[ffi_export]
pub extern "C" fn tachyon_root_truncate(cx: *mut c_void, mark: usize) {
    let cx = unsafe { cx_mut(cx) };
    cx.root_truncate(RootMark::from_usize(mark));
}

/// Triggers an explicit full GC collection (primarily for testing and GC stress).
#[ffi_export]
pub extern "C" fn tachyon_gc_collect(cx: *mut c_void) {
    let cx = unsafe { cx_mut(cx) };
    cx.native_mut().run_gc();
}

// ---- Exceptions ----

/// Records `value` as the pending exception on `AotCx` and returns `Threw`.
#[ffi_export]
pub extern "C" fn tachyon_throw(cx: *mut c_void, value: u64) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    cx.set_exception(Value::from_bits(value));
    TachyonAbiStatus::Threw
}

/// Returns whether `AotCx` currently holds a pending exception.
#[ffi_export]
pub extern "C" fn tachyon_has_exception(cx: *const c_void) -> bool {
    let cx = unsafe { cx_ref(cx) };
    cx.has_exception()
}

/// Clears and returns the pending exception bits, or `Value::UNDEFINED` if none.
#[ffi_export]
pub extern "C" fn tachyon_take_exception(cx: *mut c_void) -> u64 {
    let cx = unsafe { cx_mut(cx) };
    cx.take_exception().unwrap_or(Value::UNDEFINED).bits()
}

// ---- Value & String Helpers ----

/// Encodes an `f64` as a NaN-boxed `Value` (preserving `-0.0` and canonicalizing
/// boxed-range NaNs).
#[ffi_export]
pub extern "C" fn tachyon_val_from_f64(value: f64) -> u64 {
    Value::number(value).bits()
}

/// Encodes an `i32` as a NaN-boxed Int32 `Value`.
#[ffi_export]
pub extern "C" fn tachyon_val_from_i32(value: i32) -> u64 {
    Value::int32(value).bits()
}

/// Extracts a numeric `Value` (Int32 or Number) as `f64`, returning `true` if numeric.
#[ffi_export]
pub extern "C" fn tachyon_val_as_f64(value: u64, out_num: *mut f64) -> bool {
    match Value::from_bits(value).as_f64() {
        Some(n) => {
            if !out_num.is_null() {
                unsafe { *out_num = n };
            }
            true
        }
        None => false,
    }
}

/// Allocates a JS string from UTF-8 bytes.
#[ffi_export]
pub extern "C" fn tachyon_new_string(
    cx: *mut c_void,
    ptr: *const u8,
    len: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let text = unsafe { (TachyonAbiStr { ptr, len }).as_str() };
    match cx.native_mut().new_string(text) {
        Ok(val) => {
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(_) => {
            let exc = cx
                .native_mut()
                .new_error(oxide_core::ErrorKind::Range, "out of memory")
                .unwrap_or(Value::UNDEFINED);
            cx.set_exception(exc);
            TachyonAbiStatus::Threw
        }
    }
}

// ---- Objects & Properties ----

/// Allocates an ordinary object literal with `count` UTF-8 key/value pairs.
#[ffi_export]
pub extern "C" fn tachyon_new_object_lit(
    cx: *mut c_void,
    keys: *const TachyonAbiStr,
    values: *const u64,
    count: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let mut entries: Vec<(&str, Value)> = Vec::with_capacity(count);
    if count > 0 && !keys.is_null() && !values.is_null() {
        let key_slice = unsafe { slice::from_raw_parts(keys, count) };
        let val_slice = unsafe { slice::from_raw_parts(values, count) };
        for i in 0..count {
            let k = unsafe { key_slice[i].as_str() };
            entries.push((k, Value::from_bits(val_slice[i])));
        }
    }
    match cx.native_mut().new_object_literal(&entries) {
        Ok(obj) => {
            if !out_val.is_null() {
                unsafe { *out_val = Value::object(obj).bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Generic slow-path property read: `object[key]`.
#[ffi_export]
pub extern "C" fn tachyon_get_prop(
    cx: *mut c_void,
    object: u64,
    key: u64,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx
        .native_mut()
        .get_computed(Value::from_bits(object), Value::from_bits(key))
    {
        Ok(val) => {
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Generic slow-path property write: `object[key] = value`.
#[ffi_export]
pub extern "C" fn tachyon_set_prop(
    cx: *mut c_void,
    object: u64,
    key: u64,
    value: u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx.native_mut().set_computed(
        Value::from_bits(object),
        Value::from_bits(key),
        Value::from_bits(value),
        false,
    ) {
        Ok(()) => TachyonAbiStatus::Ok,
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Returns the object's current `ShapeId` index, or `u32::MAX` if `object` is not an object.
#[ffi_export]
pub extern "C" fn tachyon_obj_shape(cx: *const c_void, object: u64) -> u32 {
    let cx = unsafe { cx_ref(cx) };
    match Value::from_bits(object).as_object() {
        Some(id) => cx.native().heap().object_shape(id).index(),
        None => u32::MAX,
    }
}

/// Shape-guard hit fast path: reads slot `slot` directly from `object`.
/// Returns `Value::UNDEFINED` if `object` is not an object or `slot` is out of bounds.
#[ffi_export]
pub extern "C" fn tachyon_obj_slot_get(cx: *const c_void, object: u64, slot: u32) -> u64 {
    let cx = unsafe { cx_ref(cx) };
    let Some(id) = Value::from_bits(object).as_object() else {
        return Value::UNDEFINED.bits();
    };
    cx.native()
        .heap()
        .object_slot(id, slot)
        .unwrap_or(Value::UNDEFINED)
        .bits()
}

/// Shape-guard hit fast path: writes `value` directly to slot `slot` of `object`.
/// Returns `false` if `object` is not an object or `slot` is out of bounds.
#[ffi_export]
pub extern "C" fn tachyon_obj_slot_set(
    cx: *mut c_void,
    object: u64,
    slot: u32,
    value: u64,
) -> bool {
    let cx = unsafe { cx_mut(cx) };
    let Some(id) = Value::from_bits(object).as_object() else {
        return false;
    };
    cx.native_mut()
        .heap_mut()
        .set_object_slot(id, slot, Value::from_bits(value))
}

// ---- Calls & Arithmetic Slow Paths ----

/// Calls `callee` with `this_val` and `args[0..argc]`.
#[ffi_export]
pub extern "C" fn tachyon_call(
    cx: *mut c_void,
    callee: u64,
    this_val: u64,
    args: *const u64,
    argc: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let mut stack_args = [Value::UNDEFINED; 8];
    let heap_args: Vec<Value>;
    let arg_slice: &[Value] = if argc == 0 || args.is_null() {
        &[]
    } else {
        let raw = unsafe { slice::from_raw_parts(args, argc) };
        if argc <= stack_args.len() {
            for (dst, &bits) in stack_args.iter_mut().zip(raw.iter()) {
                *dst = Value::from_bits(bits);
            }
            &stack_args[..argc]
        } else {
            heap_args = raw.iter().copied().map(Value::from_bits).collect();
            &heap_args
        }
    };
    match cx
        .native_mut()
        .call(Value::from_bits(callee), Value::from_bits(this_val), arg_slice)
    {
        Ok(val) => {
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Generic JS `lhs + rhs` slow path (numbers, strings, BigInt, ToPrimitive).
#[ffi_export]
pub extern "C" fn tachyon_add(
    cx: *mut c_void,
    lhs: u64,
    rhs: u64,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx
        .native_mut()
        .add(Value::from_bits(lhs), Value::from_bits(rhs))
    {
        Ok(val) => {
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Generic JS abstract equality (`lhs == rhs`).
#[ffi_export]
pub extern "C" fn tachyon_eq(
    cx: *mut c_void,
    lhs: u64,
    rhs: u64,
    out_eq: *mut bool,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx
        .native_mut()
        .loose_equals(Value::from_bits(lhs), Value::from_bits(rhs))
    {
        Ok(eq) => {
            if !out_eq.is_null() {
                unsafe { *out_eq = eq };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// JS strict equality (`lhs === rhs`).
#[ffi_export]
pub extern "C" fn tachyon_strict_eq(cx: *const c_void, lhs: u64, rhs: u64) -> bool {
    let cx = unsafe { cx_ref(cx) };
    cx.native()
        .strict_equals(Value::from_bits(lhs), Value::from_bits(rhs))
}

/// Generic JS relational comparison (`<`, `<=`, `>`, `>=`).
#[ffi_export]
pub extern "C" fn tachyon_cmp(
    cx: *mut c_void,
    op: TachyonAbiCmpOp,
    lhs: u64,
    rhs: u64,
    out_cmp: *mut bool,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx
        .native_mut()
        .relation(op.into(), Value::from_bits(lhs), Value::from_bits(rhs))
    {
        Ok(result) => {
            if !out_cmp.is_null() {
                unsafe { *out_cmp = result };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Generic JS `ToNumber(value)`, preserving `NaN` and `-0.0`.
#[ffi_export]
pub extern "C" fn tachyon_to_number(
    cx: *mut c_void,
    value: u64,
    out_num: *mut f64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx.native_mut().to_number(Value::from_bits(value)) {
        Ok(num) => {
            if !out_num.is_null() {
                unsafe { *out_num = num };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

#[cfg(feature = "headers")]
/// Generates `include/tachyon_abi_v1.h` from the exported items.
///
/// Run with:
/// `rustup run 1.99.0 cargo test -p tachyon-abi --features headers -- --exact generate_c_header --nocapture`
#[test]
fn generate_c_header() -> std::io::Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("include/tachyon_abi_v1.h");
    ::safer_ffi::headers::builder()
        .with_guard("__TACHYON_ABI_V1_H__")
        .to_file(&path)?
        .generate()?;
    let text = std::fs::read_to_string(&path)?;
    let helper = r#"
/* Value constants matching oxide_core::value::Value bit patterns. */
#define TACHYON_VAL_UNDEFINED 0xFFFA000000000001ULL
#define TACHYON_VAL_NULL      0xFFFA000000000002ULL
#define TACHYON_VAL_FALSE     0xFFFA000000000000ULL
#define TACHYON_VAL_TRUE      0xFFFA000000000004ULL
#define TACHYON_SHAPE_NONE    0xFFFFFFFFU

/* Helper to build a TachyonAbiStr_t from a C string literal. */
#define TACHYON_ABI_STR(lit) ((TachyonAbiStr_t){ (const uint8_t *)(lit), sizeof(lit) - 1 })

/* Unified C signature for AOT function entries registered on CodeUnit. */
typedef TachyonAbiStatus_t (*tachyon_aot_entry_fn)(
    void * cx,
    uint64_t this_val,
    uint64_t const * args_ptr,
    size_t argc,
    uint64_t * out_val);
"#;
    let end_marker = "#ifdef __cplusplus";
    let patched = if let Some(at) = text.rfind(end_marker) {
        format!("{}{}
{}", &text[..at], helper, &text[at..])
    } else {
        format!("{}{}
", text, helper)
    };
    std::fs::write(&path, patched)?;
    Ok(())
}

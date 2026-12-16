//! Internal `tachyon_abi_v1` C ABI for AOT-compiled JavaScript functions.
//!
//! Unlike `tachyon-ffi` (the external C embedder API with slot tables and
//! handle release), `tachyon-abi` operates directly on `oxide_core::AotCx` and
//! raw 64-bit NaN-boxed `oxide_core::Value` bit patterns.

#![allow(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::slice;

use oxide_core::shape::PropertyFlags;
use oxide_core::vm::native::HostFn;
use oxide_core::{AotCx, AotEntry, AotStatus, CmpOp, ObjectId, PropertyKey, RootMark, Value};

#[inline]
fn key_from_str(cx: &mut AotCx<'_>, s: &str) -> Result<PropertyKey, oxide_core::HeapError> {
    let units: Vec<u16> = s.encode_utf16().collect();
    cx.native_mut().key_from_units(&units)
}
use quickjs_oxide::engine::api::core::{EvalOptions, QjsHelpers, Runtime};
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

/// Name -> AOT entry binding used when attaching compiled functions onto
/// interpreter bytecode `CodeUnit`s in hybrid execution mode.
#[derive_ReprC]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TachyonAbiFuncBinding {
    pub name: TachyonAbiStr,
    pub entry: *const c_void,
}

#[inline]
unsafe fn cx_mut<'a>(cx: *mut c_void) -> &'a mut AotCx<'a> {
    unsafe { &mut *cx.cast::<AotCx<'a>>() }
}

#[inline]
unsafe fn cx_ref<'a>(cx: *const c_void) -> &'a AotCx<'a> {
    unsafe { &*cx.cast::<AotCx<'a>>() }
}

// ---- RootStack & GC ----

/// Returns the current `RootStack` watermark for this AOT frame.
#[ffi_export]
pub extern "C" fn tachyon_root_mark(cx: *mut c_void) -> usize {
    let cx = unsafe { cx_mut(cx) };
    cx.root_mark().as_usize()
}

/// Pushes a raw 64-bit `Value` onto the heap's exact `RootStack`.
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

/// Forces a stop-the-world GC cycle (useful for tests and gc-stress checks).
#[ffi_export]
pub extern "C" fn tachyon_gc_collect(cx: *mut c_void) {
    let cx = unsafe { cx_mut(cx) };
    cx.native_mut().heap_mut().collect();
}

// ---- Exceptions ----

/// Records `value` as the pending JS exception on `cx` and returns `Threw`.
#[ffi_export]
pub extern "C" fn tachyon_throw(cx: *mut c_void, value: u64) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    cx.set_exception(Value::from_bits(value));
    TachyonAbiStatus::Threw
}

/// Returns `true` if a JS exception is currently pending on `cx`.
#[ffi_export]
pub extern "C" fn tachyon_has_exception(cx: *const c_void) -> bool {
    let cx = unsafe { cx_ref(cx) };
    cx.has_exception()
}

/// Clears and returns the pending JS exception (or `Value::UNDEFINED` if none).
#[ffi_export]
pub extern "C" fn tachyon_take_exception(cx: *mut c_void) -> u64 {
    let cx = unsafe { cx_mut(cx) };
    cx.take_exception().unwrap_or(Value::UNDEFINED).bits()
}

// ---- Value Conversions ----

/// Boxes an `f64` into a canonical 64-bit `oxide_core::Value`.
/// Canonicalizes any boxed-range NaN and preserves `-0.0`.
#[ffi_export]
pub extern "C" fn tachyon_val_from_f64(value: f64) -> u64 {
    Value::number(value).bits()
}

/// Boxes an `i32` into a 64-bit `oxide_core::Value`.
#[ffi_export]
pub extern "C" fn tachyon_val_from_i32(value: i32) -> u64 {
    Value::int32(value).bits()
}

/// Unboxes a numeric `Value` (int32 or f64) into `*out_num`.
/// Returns `true` if `value` was a JS Number, `false` otherwise.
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

// ---- Globals ----

/// Reads a named property from the realm's global object.
#[ffi_export]
pub extern "C" fn tachyon_get_global(
    cx: *mut c_void,
    name: TachyonAbiStr,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let key_str = unsafe { name.as_str() };
    let global = cx.native().global_object();
    let key = match key_from_str(cx, key_str) {
        Ok(k) => k,
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            return TachyonAbiStatus::Threw;
        }
    };
    match cx.native_mut().get(global, key, Value::object(global)) {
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

/// Writes a named property on the realm's global object.
#[ffi_export]
pub extern "C" fn tachyon_set_global(
    cx: *mut c_void,
    name: TachyonAbiStr,
    value: u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let key_str = unsafe { name.as_str() };
    let global = cx.native().global_object();
    let key = match key_from_str(cx, key_str) {
        Ok(k) => k,
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            return TachyonAbiStatus::Threw;
        }
    };
    match cx
        .native_mut()
        .set(global, key, Value::from_bits(value), Value::object(global))
    {
        Ok(_) => TachyonAbiStatus::Ok,
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

// ---- Objects, Shapes, Inline Caches & Properties ----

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
            entries.push((unsafe { key_slice[i].as_str() }, Value::from_bits(val_slice[i])));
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

/// Named property read with inline-cache feedback.
#[ffi_export]
pub extern "C" fn tachyon_prop_ic_get(
    cx: *mut c_void,
    object: u64,
    name: TachyonAbiStr,
    out_shape: *mut u32,
    out_slot: *mut u32,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let key_str = unsafe { name.as_str() };
    let obj_val = Value::from_bits(object);
    if let Some(obj_id) = obj_val.as_object() {
        let key = match key_from_str(cx, key_str) {
            Ok(k) => k,
            Err(_) => {
                cx.set_exception(Value::UNDEFINED);
                return TachyonAbiStatus::Threw;
            }
        };
        if let Some((slot, flags)) = cx.native().heap().lookup_own(obj_id, key)
            && !flags.has(PropertyFlags::ACCESSOR)
            && !flags.has(PropertyFlags::AUTOINIT)
            && let Some(val) = cx.native().heap().object_slot(obj_id, slot)
        {
            let shape = cx.native().heap().object_shape(obj_id).index();
            if !out_shape.is_null() {
                unsafe { *out_shape = shape };
            }
            if !out_slot.is_null() {
                unsafe { *out_slot = slot };
            }
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            return TachyonAbiStatus::Ok;
        }
        match cx.native_mut().get(obj_id, key, obj_val) {
            Ok(val) => {
                if !out_val.is_null() {
                    unsafe { *out_val = val.bits() };
                }
                return TachyonAbiStatus::Ok;
            }
            Err(throw) => {
                cx.set_exception(throw.0);
                return TachyonAbiStatus::Threw;
            }
        }
    }
    let key_val = match cx.native_mut().new_string(key_str) {
        Ok(v) => v,
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            return TachyonAbiStatus::Threw;
        }
    };
    match cx.native_mut().get_computed(obj_val, key_val) {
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

/// Named property write with inline-cache feedback.
#[ffi_export]
pub extern "C" fn tachyon_prop_ic_set(
    cx: *mut c_void,
    object: u64,
    name: TachyonAbiStr,
    value: u64,
    out_shape: *mut u32,
    out_slot: *mut u32,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let key_str = unsafe { name.as_str() };
    let obj_val = Value::from_bits(object);
    let val = Value::from_bits(value);
    if let Some(obj_id) = obj_val.as_object() {
        let key = match key_from_str(cx, key_str) {
            Ok(k) => k,
            Err(_) => {
                cx.set_exception(Value::UNDEFINED);
                return TachyonAbiStatus::Threw;
            }
        };
        if let Some((slot, flags)) = cx.native().heap().lookup_own(obj_id, key)
            && flags.has(PropertyFlags::WRITABLE)
            && !flags.has(PropertyFlags::ACCESSOR)
            && !flags.has(PropertyFlags::AUTOINIT)
            && cx.native_mut().heap_mut().set_object_slot(obj_id, slot, val)
        {
            let shape = cx.native().heap().object_shape(obj_id).index();
            if !out_shape.is_null() {
                unsafe { *out_shape = shape };
            }
            if !out_slot.is_null() {
                unsafe { *out_slot = slot };
            }
            return TachyonAbiStatus::Ok;
        }
        match cx.native_mut().set(obj_id, key, val, obj_val) {
            Ok(_) => {
                if let Some((slot, flags)) = cx.native().heap().lookup_own(obj_id, key)
                    && flags.has(PropertyFlags::WRITABLE)
                    && !flags.has(PropertyFlags::ACCESSOR)
                    && !flags.has(PropertyFlags::AUTOINIT)
                {
                    let shape = cx.native().heap().object_shape(obj_id).index();
                    if !out_shape.is_null() {
                        unsafe { *out_shape = shape };
                    }
                    if !out_slot.is_null() {
                        unsafe { *out_slot = slot };
                    }
                }
                return TachyonAbiStatus::Ok;
            }
            Err(throw) => {
                cx.set_exception(throw.0);
                return TachyonAbiStatus::Threw;
            }
        }
    }
    let key_val = match cx.native_mut().new_string(key_str) {
        Ok(v) => v,
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            return TachyonAbiStatus::Threw;
        }
    };
    match cx.native_mut().set_computed(obj_val, key_val, val, false) {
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
#[ffi_export]
pub extern "C" fn tachyon_obj_slot_get(cx: *const c_void, object: u64, slot: u32) -> u64 {
    let cx = unsafe { cx_ref(cx) };
    match Value::from_bits(object).as_object() {
        Some(id) => cx
            .native()
            .heap()
            .object_slot(id, slot)
            .unwrap_or(Value::UNDEFINED)
            .bits(),
        None => Value::UNDEFINED.bits(),
    }
}

/// Shape-guard hit fast path: writes `value` directly to slot `slot` of `object`.
#[ffi_export]
pub extern "C" fn tachyon_obj_slot_set(
    cx: *mut c_void,
    object: u64,
    slot: u32,
    value: u64,
) -> bool {
    let cx = unsafe { cx_mut(cx) };
    match Value::from_bits(object).as_object() {
        Some(id) => cx
            .native_mut()
            .heap_mut()
            .set_object_slot(id, slot, Value::from_bits(value)),
        None => false,
    }
}

// ---- Arrays, Elements & Fast-Loop Buffer Hoisting ----

/// Allocates a dense JS Array initialized with `elems[0..count]`.
#[ffi_export]
pub extern "C" fn tachyon_new_array(
    cx: *mut c_void,
    elems: *const u64,
    count: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let vals: Vec<Value> = if count > 0 && !elems.is_null() {
        unsafe { slice::from_raw_parts(elems, count) }
            .iter()
            .copied()
            .map(Value::from_bits)
            .collect()
    } else {
        Vec::new()
    };
    match cx.native_mut().new_array_from(&vals) {
        Ok(arr) => {
            if !out_val.is_null() {
                unsafe { *out_val = Value::object(arr).bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Element read `container[index]` with fast path for dense Arrays.
#[ffi_export]
pub extern "C" fn tachyon_get_elem(
    cx: *mut c_void,
    container: u64,
    index: u64,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let cont_val = Value::from_bits(container);
    let idx_val = Value::from_bits(index);
    let fast_idx = idx_val
        .as_int32()
        .and_then(|i| u32::try_from(i).ok())
        .or_else(|| {
            idx_val.as_f64().and_then(|d| {
                if d >= 0.0 && d <= f64::from(u32::MAX) && (d as u32) as f64 == d {
                    Some(d as u32)
                } else {
                    None
                }
            })
        });
    if let (Some(obj_id), Some(idx)) = (cont_val.as_object(), fast_idx) {
        let elem = cx.native().heap().get_element(obj_id, idx);
        if !elem.is_empty() {
            if !out_val.is_null() {
                unsafe { *out_val = elem.bits() };
            }
            return TachyonAbiStatus::Ok;
        }
    }
    match cx.native_mut().get_computed(cont_val, idx_val) {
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

/// Element write `container[index] = value` with fast path for dense Arrays.
#[ffi_export]
pub extern "C" fn tachyon_set_elem(
    cx: *mut c_void,
    container: u64,
    index: u64,
    value: u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let cont_val = Value::from_bits(container);
    let idx_val = Value::from_bits(index);
    let val = Value::from_bits(value);
    let fast_idx = idx_val
        .as_int32()
        .and_then(|i| u32::try_from(i).ok())
        .or_else(|| {
            idx_val.as_f64().and_then(|d| {
                if d >= 0.0 && d <= f64::from(u32::MAX) && (d as u32) as f64 == d {
                    Some(d as u32)
                } else {
                    None
                }
            })
        });
    if let (Some(obj_id), Some(idx)) = (cont_val.as_object(), fast_idx)
        && let Some(slice) = cx.native_mut().heap_mut().dense_array_elements_mut(obj_id)
        && (idx as usize) < slice.len()
    {
        slice[idx as usize] = val;
        return TachyonAbiStatus::Ok;
    }
    match cx.native_mut().set_computed(cont_val, idx_val, val, false) {
        Ok(()) => TachyonAbiStatus::Ok,
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Reads `container.length` as `u32` (fast path for Array and TypedArray).
#[ffi_export]
pub extern "C" fn tachyon_len_get(
    cx: *mut c_void,
    container: u64,
    out_len: *mut u32,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let cont_val = Value::from_bits(container);
    if let Some(obj_id) = cont_val.as_object() {
        if cx.native().heap().object_kind(obj_id) == oxide_core::ObjectKind::Array {
            let len = cx.native().heap().array_length(obj_id);
            if !out_len.is_null() {
                unsafe { *out_len = len };
            }
            return TachyonAbiStatus::Ok;
        }
        if let Some((_, _, _, Some(ta_len))) = cx.native().typed_array_view(obj_id) {
            if !out_len.is_null() {
                unsafe { *out_len = ta_len as u32 };
            }
            return TachyonAbiStatus::Ok;
        }
    }
    let key = match cx.native_mut().new_string("length") {
        Ok(k) => k,
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            return TachyonAbiStatus::Threw;
        }
    };
    match cx.native_mut().get_computed(cont_val, key) {
        Ok(v) => match cx.native_mut().to_number(v) {
            Ok(n) => {
                let len = if n.is_finite() && n >= 0.0 {
                    n as u32
                } else {
                    0
                };
                if !out_len.is_null() {
                    unsafe { *out_len = len };
                }
                TachyonAbiStatus::Ok
            }
            Err(throw) => {
                cx.set_exception(throw.0);
                TachyonAbiStatus::Threw
            }
        },
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Fast single-element `arr.push(value)` helper with full JS fallback.
#[ffi_export]
pub extern "C" fn tachyon_array_push1(
    cx: *mut c_void,
    receiver: u64,
    value: u64,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    match cx
        .native_mut()
        .array_push_one(Value::from_bits(receiver), Value::from_bits(value))
    {
        Ok(res) => {
            if !out_val.is_null() {
                unsafe { *out_val = res.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(throw) => {
            cx.set_exception(throw.0);
            TachyonAbiStatus::Threw
        }
    }
}

/// Fast-loop hoisting helper for dense JS Arrays.
#[ffi_export]
pub extern "C" fn tachyon_array_fast_buf(
    cx: *mut c_void,
    container: u64,
    out_ptr: *mut *mut u64,
    out_len: *mut u32,
) -> bool {
    let cx = unsafe { cx_mut(cx) };
    let Some(obj_id) = Value::from_bits(container).as_object() else {
        return false;
    };
    let Some(slice) = cx.native_mut().heap_mut().dense_array_elements_mut(obj_id) else {
        return false;
    };
    if !out_ptr.is_null() {
        unsafe { *out_ptr = slice.as_mut_ptr().cast::<u64>() };
    }
    if !out_len.is_null() {
        unsafe { *out_len = slice.len() as u32 };
    }
    true
}

/// Fast-loop hoisting helper for TypedArrays.
#[ffi_export]
pub extern "C" fn tachyon_ta_fast_buf(
    cx: *mut c_void,
    container: u64,
    out_ptr: *mut *mut u8,
    out_len: *mut u32,
) -> bool {
    let cx = unsafe { cx_mut(cx) };
    let Some(obj_id) = Value::from_bits(container).as_object() else {
        return false;
    };
    let Some((_, buffer_id, byte_offset, Some(len))) = cx.native().typed_array_view(obj_id) else {
        return false;
    };
    let Some(bytes) = cx.native_mut().array_buffer_bytes_mut(buffer_id) else {
        return false;
    };
    if byte_offset > bytes.len() {
        return false;
    }
    if !out_ptr.is_null() {
        unsafe { *out_ptr = bytes.as_mut_ptr().add(byte_offset) };
    }
    if !out_len.is_null() {
        unsafe { *out_len = len as u32 };
    }
    true
}

// ---- Closures & Upvalues ----

/// Creates a callable JS function wrapping an AOT C entry point with `captures`.
#[ffi_export]
pub extern "C" fn tachyon_make_closure(
    cx: *mut c_void,
    entry: *const c_void,
    captures: *const u64,
    capture_count: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let entry_fn: oxide_core::AotEntryFn = unsafe { core::mem::transmute(entry) };
    let data: Vec<Value> = if capture_count > 0 && !captures.is_null() {
        unsafe { slice::from_raw_parts(captures, capture_count) }
            .iter()
            .copied()
            .map(Value::from_bits)
            .collect()
    } else {
        Vec::new()
    };
    let mark = cx.root_mark();
    for &v in &data {
        cx.root_push(v);
    }
    let body: Rc<HostFn> = Rc::new(move |native_cx, call| {
        let env_obj: Option<ObjectId> = call
            .callee()
            .as_object()
            .and_then(|fn_obj| native_cx.heap().function_scope(fn_obj).map(|s| s.object()));
        let this_bits = call.this(native_cx).bits();
        let argc = call.argc();
        let mut stack_buf = [0u64; 8];
        let heap_buf: Vec<u64>;
        let args_ptr = if argc == 0 {
            core::ptr::null()
        } else if argc <= stack_buf.len() {
            for i in 0..argc {
                stack_buf[i] = call.arg(native_cx, i).bits();
            }
            stack_buf.as_ptr()
        } else {
            heap_buf = (0..argc).map(|i| call.arg(native_cx, i).bits()).collect();
            heap_buf.as_ptr()
        };
        let mut out_bits = Value::UNDEFINED.bits();
        let (status, exc) = {
            let mut aot_cx = AotCx::with_env(native_cx.reborrow(), env_obj);
            let st = unsafe {
                entry_fn(
                    (&mut aot_cx as *mut AotCx<'_>).cast(),
                    this_bits,
                    args_ptr,
                    argc,
                    &mut out_bits,
                )
            };
            (st, aot_cx.take_exception())
        };
        match status {
            AotStatus::Ok => Ok(Value::from_bits(out_bits)),
            AotStatus::Threw => Err(oxide_core::Throw(exc.unwrap_or(Value::UNDEFINED))),
            AotStatus::Fallback => Err(oxide_core::Throw(Value::UNDEFINED)),
        }
    });
    let res = cx
        .native_mut()
        .new_host_function("", 0, false, &data, body);
    cx.root_truncate(mark);
    match res {
        Ok(obj) => {
            if !out_val.is_null() {
                unsafe { *out_val = Value::object(obj).bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            TachyonAbiStatus::Threw
        }
    }
}

/// Reads captured upvalue `slot` from the current AOT closure environment.
#[ffi_export]
pub extern "C" fn tachyon_upvalue_get(cx: *const c_void, slot: u32) -> u64 {
    let cx = unsafe { cx_ref(cx) };
    let Some(env) = cx.env() else {
        return Value::UNDEFINED.bits();
    };
    cx.native().heap().internal_slot(env, slot as usize).bits()
}

/// Writes `value` into captured upvalue `slot` of the current AOT closure environment.
#[ffi_export]
pub extern "C" fn tachyon_upvalue_set(cx: *mut c_void, slot: u32, value: u64) {
    let cx = unsafe { cx_mut(cx) };
    let Some(env) = cx.env() else {
        return;
    };
    cx.native_mut()
        .heap_mut()
        .set_internal_slot(env, slot as usize, Value::from_bits(value));
}

// ---- Calls & Constructors ----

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
    let mut stack_buf = [Value::UNDEFINED; 8];
    let heap_buf: Vec<Value>;
    let arg_slice: &[Value] = if argc == 0 || args.is_null() {
        &[]
    } else {
        let raw = unsafe { slice::from_raw_parts(args, argc) };
        if argc <= stack_buf.len() {
            for (dst, &bits) in stack_buf.iter_mut().zip(raw.iter()) {
                *dst = Value::from_bits(bits);
            }
            &stack_buf[..argc]
        } else {
            heap_buf = raw.iter().copied().map(Value::from_bits).collect();
            &heap_buf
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

/// Calls `new callee(args[0..argc])`.
#[ffi_export]
pub extern "C" fn tachyon_construct(
    cx: *mut c_void,
    callee: u64,
    args: *const u64,
    argc: usize,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let mut stack_buf = [Value::UNDEFINED; 8];
    let heap_buf: Vec<Value>;
    let arg_slice: &[Value] = if argc == 0 || args.is_null() {
        &[]
    } else {
        let raw = unsafe { slice::from_raw_parts(args, argc) };
        if argc <= stack_buf.len() {
            for (dst, &bits) in stack_buf.iter_mut().zip(raw.iter()) {
                *dst = Value::from_bits(bits);
            }
            &stack_buf[..argc]
        } else {
            heap_buf = raw.iter().copied().map(Value::from_bits).collect();
            &heap_buf
        }
    };
    let callee_val = Value::from_bits(callee);
    match cx.native_mut().construct(callee_val, arg_slice, callee_val) {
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

// ---- Generic JS Operators ----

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

/// Generic JS `lhs == rhs` (abstract equality).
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

/// JS `lhs === rhs` (strict equality, no GC).
#[ffi_export]
pub extern "C" fn tachyon_strict_eq(cx: *const c_void, lhs: u64, rhs: u64) -> bool {
    let cx = unsafe { cx_ref(cx) };
    cx.native()
        .strict_equals(Value::from_bits(lhs), Value::from_bits(rhs))
}

/// JS `ToBoolean(value)` (no GC).
#[ffi_export]
pub extern "C" fn tachyon_to_boolean(cx: *const c_void, value: u64) -> bool {
    let cx = unsafe { cx_ref(cx) };
    cx.native().to_boolean(Value::from_bits(value))
}

/// JS `typeof value`, returning a JS string.
#[ffi_export]
pub extern "C" fn tachyon_typeof(
    cx: *mut c_void,
    value: u64,
    out_val: *mut u64,
) -> TachyonAbiStatus {
    let cx = unsafe { cx_mut(cx) };
    let name = cx.native_mut().type_of(Value::from_bits(value));
    match cx.native_mut().new_string(&name) {
        Ok(val) => {
            if !out_val.is_null() {
                unsafe { *out_val = val.bits() };
            }
            TachyonAbiStatus::Ok
        }
        Err(_) => {
            cx.set_exception(Value::UNDEFINED);
            TachyonAbiStatus::Threw
        }
    }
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

// ---- Standalone Native Runtime & Hybrid Interpreter <-> AOT Bootstrap ----


fn api_value_to_bits(rt: &Runtime, val: &quickjs_oxide::engine::api::core::Value) -> u64 {
    use quickjs_oxide::engine::api::core::Value as ApiVal;
    match val {
        ApiVal::Undefined => Value::UNDEFINED.bits(),
        ApiVal::Null => Value::NULL.bits(),
        ApiVal::Bool(b) => Value::bool(*b).bits(),
        ApiVal::Int(n) => Value::int32(*n).bits(),
        ApiVal::Float(f) => Value::number(*f).bits(),
        ApiVal::String(s) => {
            let text = s.to_utf8_lossy();
            rt.with_core_mut(|core| {
                core.native_cx()
                    .new_string(&text)
                    .unwrap_or(Value::UNDEFINED)
                    .bits()
            })
            .unwrap_or(Value::UNDEFINED.bits())
        }
        _ => Value::UNDEFINED.bits(),
    }
}

struct StandaloneRuntime {
    rt: Runtime,
}

/// Creates a standalone runtime for a compiled AOT native executable.
#[ffi_export]
pub extern "C" fn tachyon_rt_new(gc_stress_interval: u32) -> *mut c_void {
    let rt = Runtime::new();
    if gc_stress_interval > 0 {
        let _ = rt.set_gc_stress(Some(gc_stress_interval));
    }
    let ctx = rt.context();
    let _ = ctx.install_qjs_helpers(&QjsHelpers::default());
    Box::into_raw(Box::new(StandaloneRuntime { rt })).cast()
}

/// Destroys a runtime created by `tachyon_rt_new`.
#[ffi_export]
pub extern "C" fn tachyon_rt_free(rt_ptr: *mut c_void) {
    if !rt_ptr.is_null() {
        unsafe { drop(Box::from_raw(rt_ptr.cast::<StandaloneRuntime>())) };
    }
}

/// Executes a standalone AOT module inside `rt_ptr`.
#[ffi_export]
pub extern "C" fn tachyon_rt_run_main(
    rt_ptr: *mut c_void,
    entry: *const c_void,
    fallback_src: TachyonAbiStr,
    bindings: *const TachyonAbiFuncBinding,
    binding_count: usize,
    use_hybrid: i32,
    out_val: *mut u64,
) -> i32 {
    if rt_ptr.is_null() {
        return 1;
    }
    let holder = unsafe { &mut *rt_ptr.cast::<StandaloneRuntime>() };

    if use_hybrid == 0 && !entry.is_null() {
        let entry_fn: oxide_core::AotEntryFn = unsafe { core::mem::transmute(entry) };
        let outcome = holder.rt.with_core_mut(|core| {
            let global = Value::object(core.global_object());
            let mut out_bits = Value::UNDEFINED.bits();
            let (status, exc) = {
                let mut aot_cx = AotCx::new(core.native_cx());
                let st = unsafe {
                    entry_fn(
                        (&mut aot_cx as *mut AotCx<'_>).cast(),
                        global.bits(),
                        core::ptr::null(),
                        0,
                        &mut out_bits,
                    )
                };
                (st, aot_cx.take_exception())
            };
            let _ = core.run_jobs();
            (status, out_bits, exc)
        });
        match outcome {
            Ok((AotStatus::Ok, bits, _)) => {
                if !out_val.is_null() {
                    unsafe { *out_val = bits };
                }
                return 0;
            }
            Ok((AotStatus::Threw, _, exc)) => {
                let _ = holder.rt.with_core_mut(|core| {
                    let msg = exc
                        .and_then(|v| core.display(v).ok())
                        .unwrap_or_else(|| "<exception>".into());
                    eprintln!("Uncaught {msg}");
                });
                return 1;
            }
            Ok((AotStatus::Fallback, _, _)) => {}
            Err(_) => return 1,
        }
    }

    let src = unsafe { fallback_src.as_str() };
    let ctx = holder.rt.context();
    let compiled = match ctx.compile(src) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("Compile error: {err}");
            return 1;
        }
    };

    if binding_count > 0 && !bindings.is_null() {
        let slice = unsafe { slice::from_raw_parts(bindings, binding_count) };
        let pairs: Vec<(&str, AotEntry)> = slice
            .iter()
            .filter(|b| !b.entry.is_null())
            .map(|b| {
                let name = unsafe { b.name.as_str() };
                let f: oxide_core::AotEntryFn = unsafe { core::mem::transmute(b.entry) };
                (name, AotEntry::new(f))
            })
            .collect();
        let _ = holder.rt.with_core_mut(|core| {
            let mut matched: Vec<(oxide_core::CodeUnitId, AotEntry)> = Vec::new();
            for (unit_id, unit) in core.units().all() {
                if let Some(atom) = unit.name_atom {
                    let units: Vec<u16> = core.heap().string(atom).repr().units().collect();
                    let unit_name = alloc::string::String::from_utf16_lossy(&units);
                    if let Some((_, aot_entry)) = pairs.iter().find(|(n, _)| *n == unit_name) {
                        matched.push((unit_id, *aot_entry));
                    }
                }
            }
            for (unit_id, aot_entry) in matched {
                core.set_aot_entry(unit_id, Some(aot_entry));
            }
        });
    }

    match ctx.execute(&compiled) {
        Ok(val) => {
            let _ = holder.rt.run_jobs();
            if !out_val.is_null() {
                unsafe { *out_val = api_value_to_bits(&holder.rt, &val) };
            }
            0
        }
        Err(err) => {
            eprintln!("Uncaught {err}");
            1
        }
    }
}

/// Evaluates `src` in the pure interpreter (for differential testing harness).
#[ffi_export]
pub extern "C" fn tachyon_rt_eval_interp(
    rt_ptr: *mut c_void,
    src: TachyonAbiStr,
    out_val: *mut u64,
) -> i32 {
    if rt_ptr.is_null() {
        return 1;
    }
    let holder = unsafe { &mut *rt_ptr.cast::<StandaloneRuntime>() };
    let text = unsafe { src.as_str() };
    let ctx = holder.rt.context();
    match ctx.eval_with_options(text, &EvalOptions::default()) {
        Ok(val) => {
            let _ = holder.rt.run_jobs();
            if !out_val.is_null() {
                unsafe { *out_val = api_value_to_bits(&holder.rt, &val) };
            }
            0
        }
        Err(err) => {
            eprintln!("Uncaught {err}");
            1
        }
    }
}

#[cfg(feature = "headers")]
#[test]
fn generate_c_header() -> std::io::Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("include/tachyon_abi_v1.h");
    ::safer_ffi::headers::builder()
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

/* Compile-time GC stress interval (0 = disabled). */
#ifndef TACHYON_GC_STRESS_INTERVAL
#define TACHYON_GC_STRESS_INTERVAL 0U
#endif

/* C-visible shadow root frame (matches oxide_core::aot::AotRootFrame).
 * AotCx stores `TachyonRootFrame **shadow_head` at byte offset 0 so AOT C
 * functions link/unlink frames inline with zero FFI at safepoints. */
typedef struct TachyonRootFrame {
    struct TachyonRootFrame *prev;
    uint64_t *slots;
    uint32_t count;
    uint32_t _pad;
} TachyonRootFrame;

static inline void tachyon_shadow_push(
    void *cx,
    TachyonRootFrame *frame,
    uint64_t *slots,
    uint32_t count)
{
    TachyonRootFrame **head = *(TachyonRootFrame ***)cx;
    frame->prev = *head;
    frame->slots = slots;
    frame->count = count;
    frame->_pad = 0U;
    *head = frame;
}

static inline void tachyon_shadow_pop(void *cx, TachyonRootFrame *frame) {
    TachyonRootFrame **head = *(TachyonRootFrame ***)cx;
    *head = frame->prev;
}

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

//! C ABI over the quickjs-oxide embedding API, built with `safer_ffi`.
//!
//! The engine lives behind an opaque `TachyonRuntime` pointer. Values cross
//! the ABI as `TachyonVal`, an 8-byte NaN-boxed word:
//!
//! | Bits | Meaning |
//! | --- | --- |
//! | any value below `0xFFF9_0000_0000_0000` | an `f64` (its IEEE-754 bits) |
//! | `0xFFF9` + `i32` | int32 |
//! | `0xFFFA` + 0..3 | `false`, `true`, `null`, `undefined` |
//! | `0xFFFB` + `u32` | slot index in the runtime's value table |
//!
//! Every string, BigInt, symbol and object the C side receives is a slot: a
//! `quickjs_oxide::engine::api::core::Value` the runtime keeps until
//! `tachyon_val_release`. Slots are also what the C side roots a value with
//! across a call that may allocate; the alternative is the core's root
//! stack, which `tachyon_root_push` / `tachyon_root_truncate` move.
//!
//! An entry returns `TachyonStatus`: `Ok` when it completed, `Threw` when the
//! script threw (the value is `tachyon_exception`), `Failed` when the call
//! was rejected (the text is `tachyon_error`).

#![allow(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::slice;

use safer_ffi::prelude::*;

use quickjs_oxide::engine::api::core::{
    CallableRef, Context, EvalOptions, FunctionBytecodeRef, ObjectRef, Runtime, RuntimeError,
    Value as ApiValue,
};

const TAG_SHIFT: u64 = 48;
const TAG_INT32: u64 = 0xFFF9;
const TAG_SPECIAL: u64 = 0xFFFA;
const TAG_SLOT: u64 = 0xFFFB;
const BOXED_MIN: u64 = TAG_INT32 << TAG_SHIFT;

const SPECIAL_FALSE: u64 = 0;
const SPECIAL_TRUE: u64 = 1;
const SPECIAL_NULL: u64 = 2;
const SPECIAL_UNDEFINED: u64 = 3;

/// What a fallible entry did.
#[derive_ReprC]
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TachyonStatus {
    /// The call completed; a result, when there is one, is in the out
    /// parameter.
    Ok = 0,
    /// A JavaScript exception was thrown; `tachyon_exception` holds it.
    Threw = 1,
    /// The engine rejected the call; `tachyon_error` holds the message.
    Failed = 2,
}

/// A JavaScript value: 8 bytes, NaN-boxed. See the module documentation.
#[derive_ReprC]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TachyonVal {
    pub bits: u64,
}

impl TachyonVal {
    const UNDEFINED: TachyonVal = TachyonVal {
        bits: (TAG_SPECIAL << TAG_SHIFT) | SPECIAL_UNDEFINED,
    };
    const NULL: TachyonVal = TachyonVal {
        bits: (TAG_SPECIAL << TAG_SHIFT) | SPECIAL_NULL,
    };
    const FALSE: TachyonVal = TachyonVal {
        bits: (TAG_SPECIAL << TAG_SHIFT) | SPECIAL_FALSE,
    };
    const TRUE: TachyonVal = TachyonVal {
        bits: (TAG_SPECIAL << TAG_SHIFT) | SPECIAL_TRUE,
    };

    #[inline]
    fn int32(value: i32) -> Self {
        TachyonVal {
            bits: (TAG_INT32 << TAG_SHIFT) | u64::from(value as u32),
        }
    }

    #[inline]
    fn number(value: f64) -> Self {
        let bits = value.to_bits();
        if bits >= BOXED_MIN && bits >> TAG_SHIFT == 0xFFFF {
            // A NaN that would alias the boxed tags: use the canonical one.
            TachyonVal {
                bits: oxide_core::value::CANONICAL_NAN,
            }
        } else {
            TachyonVal { bits }
        }
    }

    #[inline]
    fn slot(index: u32) -> Self {
        TachyonVal {
            bits: (TAG_SLOT << TAG_SHIFT) | u64::from(index),
        }
    }

    #[inline]
    fn as_slot(self) -> Option<u32> {
        (self.bits >> TAG_SHIFT == TAG_SLOT).then_some(self.bits as u32)
    }

    #[inline]
    fn is_number(self) -> bool {
        self.bits < BOXED_MIN
    }

    #[inline]
    fn is_int32(self) -> bool {
        self.bits >> TAG_SHIFT == TAG_INT32
    }

    #[inline]
    fn is_special(self) -> bool {
        self.bits >> TAG_SHIFT == TAG_SPECIAL
    }

    #[inline]
    fn special(self) -> u64 {
        self.bits & 0xFFFF
    }

    #[inline]
    fn as_int32(self) -> Option<i32> {
        self.is_int32().then(|| self.bits as u32 as i32)
    }
}

/// A borrowed byte view. The bytes need not be NUL terminated.
#[derive_ReprC]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TachyonStr {
    pub ptr: *const u8,
    pub len: usize,
}

impl TachyonStr {
    fn bytes(&self) -> &[u8] {
        if self.ptr.is_null() || self.len == 0 {
            return &[];
        }
        // SAFETY: the caller promises `ptr` is valid for `len` bytes for the
        // duration of the call.
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }

    fn utf8(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }
}

/// An owned byte buffer handed back to C. `tachyon_buffer_free` releases it.
#[derive_ReprC]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TachyonBuffer {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

impl TachyonBuffer {
    fn of(mut bytes: Vec<u8>) -> Self {
        let cap = bytes.capacity();
        let len = bytes.len();
        let ptr = bytes.as_mut_ptr();
        core::mem::forget(bytes);
        TachyonBuffer { ptr, len, cap }
    }

    fn empty() -> Self {
        TachyonBuffer {
            ptr: core::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }
}

/// One compiled script, kept by `tachyon_compile` until
/// `tachyon_script_free`.
pub struct TachyonScript {
    script: FunctionBytecodeRef,
}

/// The engine: one runtime, one realm, and the value slots C holds.
pub struct TachyonRuntime {
    runtime: Runtime,
    context: Context,
    /// The slot table: every heap value the C side holds.
    slots: Vec<Option<ApiValue>>,
    /// Free slot indices, reused lowest first.
    free: Vec<u32>,
    /// The thrown value of the last `Threw` entry.
    exception: Option<ApiValue>,
    /// Text of the last `Failed` entry.
    error: String,
}

impl TachyonRuntime {
    /// The runtime behind an opaque C pointer.
    ///
    /// # Safety
    /// `pointer` must come from `tachyon_runtime_new` and still be live.
    unsafe fn from_ptr<'a>(pointer: *mut ::core::ffi::c_void) -> &'a mut TachyonRuntime {
        unsafe { &mut *(pointer as *mut TachyonRuntime) }
    }

    fn new() -> Box<Self> {
        let runtime = Runtime::new();
        let context = runtime.context();
        Box::new(TachyonRuntime {
            runtime,
            context,
            slots: Vec::new(),
            free: Vec::new(),
            exception: None,
            error: String::new(),
        })
    }

    fn clear(&mut self) {
        self.exception = None;
        self.error.clear();
    }

    fn failed(&mut self, error: RuntimeError) -> TachyonStatus {
        self.error = format!("{error}");
        TachyonStatus::Failed
    }

    /// A failed entry: a thrown value or a rejected call.
    fn fail(&mut self, error: RuntimeError) -> TachyonStatus {
        match error {
            RuntimeError::Exception(value) => {
                self.exception = Some(value);
                TachyonStatus::Threw
            }
            other => self.failed(other),
        }
    }

    /// Puts `value` in a slot and returns its word.
    fn store(&mut self, value: ApiValue) -> TachyonVal {
        match value {
            ApiValue::Undefined => return TachyonVal::UNDEFINED,
            ApiValue::Null => return TachyonVal::NULL,
            ApiValue::Bool(true) => return TachyonVal::TRUE,
            ApiValue::Bool(false) => return TachyonVal::FALSE,
            ApiValue::Int(number) => return TachyonVal::int32(number),
            ApiValue::Float(number) => return TachyonVal::number(number),
            other => {
                let index = match self.free.pop() {
                    Some(index) => {
                        self.slots[index as usize] = Some(other);
                        index
                    }
                    None => {
                        self.slots.push(Some(other));
                        self.slots.len() as u32 - 1
                    }
                };
                TachyonVal::slot(index)
            }
        }
    }

    /// The API value of a word. Primitives are made fresh; a slot is cloned
    /// out.
    fn load(&self, value: TachyonVal) -> ApiValue {
        if value.is_number() {
            return ApiValue::number(f64::from_bits(value.bits));
        }
        if let Some(number) = value.as_int32() {
            return ApiValue::Int(number);
        }
        if value.is_special() {
            return match value.special() {
                SPECIAL_FALSE => ApiValue::Bool(false),
                SPECIAL_TRUE => ApiValue::Bool(true),
                SPECIAL_NULL => ApiValue::Null,
                _ => ApiValue::Undefined,
            };
        }
        match value.as_slot().and_then(|index| self.slots.get(index as usize)) {
            Some(Some(value)) => value.clone(),
            _ => ApiValue::Undefined,
        }
    }

    /// The object behind a word, or `None` when it is not an object.
    fn object(&self, value: TachyonVal) -> Option<ObjectRef> {
        match self.load(value) {
            ApiValue::Object(object) => Some(object),
            _ => None,
        }
    }

    /// The callable behind a word, or `None` when it is not callable.
    fn callable(&mut self, value: TachyonVal) -> Result<CallableRef, RuntimeError> {
        let Some(object) = self.object(value) else {
            return Err(RuntimeError::Invariant("not an object"));
        };
        self.context
            .as_callable(&object)?
            .ok_or(RuntimeError::Invariant("not callable"))
    }
}

/// Releases one value slot. Primitive words are ignored.
#[ffi_export]
pub fn tachyon_val_release(runtime: *mut ::core::ffi::c_void, value: TachyonVal) {
    if let Some(index) = value.as_slot() {
        // SAFETY: the caller passes the runtime the word came from.
        let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
        if let Some(slot) = runtime.slots.get_mut(index as usize) {
            if slot.take().is_some() {
                runtime.free.push(index);
            }
        }
    }
}

/// `undefined`.
#[ffi_export]
pub fn tachyon_val_undefined() -> TachyonVal {
    TachyonVal::UNDEFINED
}

/// `null`.
#[ffi_export]
pub fn tachyon_val_null() -> TachyonVal {
    TachyonVal::NULL
}

/// A boolean.
#[ffi_export]
pub fn tachyon_val_bool(value: bool) -> TachyonVal {
    if value { TachyonVal::TRUE } else { TachyonVal::FALSE }
}

/// An int32.
#[ffi_export]
pub fn tachyon_val_int32(value: i32) -> TachyonVal {
    TachyonVal::int32(value)
}

/// A double.
#[ffi_export]
pub fn tachyon_val_number(value: f64) -> TachyonVal {
    TachyonVal::number(value)
}

/// Whether the word is an object.
#[ffi_export]
pub fn tachyon_val_is_object(runtime: *mut ::core::ffi::c_void, value: TachyonVal) -> bool {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.object(value).is_some()
}

/// `typeof value`.
#[ffi_export]
pub fn tachyon_val_type_of(runtime: *mut ::core::ffi::c_void, value: TachyonVal) -> char_p::Box {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let value = runtime.load(value);
    let text = runtime.context.type_of(&value).unwrap_or_else(|_| String::from("undefined"));
    char_p::new(text)
}

/// `ToString(value)`. Fails with `Threw` when the conversion runs JavaScript
/// that throws.
#[ffi_export]
pub fn tachyon_val_to_string(
    runtime: *mut ::core::ffi::c_void,
    value: TachyonVal,
    out: *mut TachyonBuffer,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonBuffer::empty();
    let value = runtime.load(value);
    match runtime.context.to_js_string(&value) {
        Ok(text) => {
            *out = TachyonBuffer::of(text.to_utf8_lossy().into_bytes());
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Whether two words are `===`.
#[ffi_export]
pub fn tachyon_val_strict_equal(
    runtime: *mut ::core::ffi::c_void,
    left: TachyonVal,
    right: TachyonVal,
) -> bool {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.load(left).strict_equal(&runtime.load(right))
}

/// Frees a buffer from this library. Null and empty buffers are ignored.
#[ffi_export]
pub fn tachyon_buffer_free(buffer: TachyonBuffer) {
    if buffer.ptr.is_null() || buffer.cap == 0 {
        return;
    }
    // SAFETY: the buffer came from `Vec::into_raw_parts` in this library.
    unsafe {
        drop(Vec::from_raw_parts(buffer.ptr, buffer.len, buffer.cap));
    }
}

/// Frees a `char_p` string returned by this library.
#[ffi_export]
pub fn tachyon_string_free(text: char_p::Box) {
    drop(text);
}

/// A new runtime with the default host and options.
#[ffi_export]
pub fn tachyon_runtime_new() -> *mut ::core::ffi::c_void {
    Box::into_raw(TachyonRuntime::new()) as *mut ::core::ffi::c_void
}

/// Frees a runtime. Every slot it holds is released.
#[ffi_export]
pub fn tachyon_runtime_free(runtime: *mut ::core::ffi::c_void) {
    if runtime.is_null() {
        return;
    }
    // SAFETY: the pointer came from `tachyon_runtime_new`.
    let mut runtime = unsafe { Box::from_raw(runtime as *mut TachyonRuntime) };
    runtime.slots.clear();
    drop(runtime);
}

/// The text of the last `Failed` entry.
#[ffi_export]
pub fn tachyon_error(runtime: *mut ::core::ffi::c_void) -> char_p::Box {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    char_p::new(runtime.error.clone())
}

/// The value of the last `Threw` entry, in a new slot.
#[ffi_export]
pub fn tachyon_exception(runtime: *mut ::core::ffi::c_void) -> TachyonVal {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    match runtime.exception.take() {
        Some(value) => runtime.store(value),
        None => TachyonVal::UNDEFINED,
    }
}

/// Forgets the pending exception.
#[ffi_export]
pub fn tachyon_exception_clear(runtime: *mut ::core::ffi::c_void) {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.exception = None;
}

/// Compiles and runs `source` as a script named `filename`.
#[ffi_export]
pub fn tachyon_eval(
    runtime: *mut ::core::ffi::c_void,
    source: TachyonStr,
    filename: TachyonStr,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    let out = unsafe { &mut *out };
    *out = TachyonVal::UNDEFINED;
    let options = EvalOptions::new(filename.utf8());
    let text = source.utf8();
    let result = runtime.context.eval_with_options(&text, &options);
    match result {
        Ok(value) => {
            *out = runtime.store(value);
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Runs the pending jobs of the job queue.
#[ffi_export]
pub fn tachyon_run_jobs(runtime: *mut ::core::ffi::c_void) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    match runtime.runtime.run_jobs() {
        Ok(()) => TachyonStatus::Ok,
        Err(error) => runtime.fail(error),
    }
}

/// Runs a garbage collection.
#[ffi_export]
pub fn tachyon_gc(runtime: *mut ::core::ffi::c_void) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    match runtime.runtime.run_gc() {
        Ok(_) => TachyonStatus::Ok,
        Err(error) => runtime.fail(error),
    }
}

/// The live bytes of the heap.
#[ffi_export]
pub fn tachyon_heap_bytes(runtime: *mut ::core::ffi::c_void) -> usize {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime
        .runtime
        .memory_report()
        .map(|report| report.reserved_bytes())
        .unwrap_or(0)
}
/// Creates an ordinary object inheriting `%Object.prototype%`.
#[ffi_export]
pub fn tachyon_object_new(runtime: *mut ::core::ffi::c_void, out: *mut TachyonVal) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    let object = match runtime.context.new_object() {
        Ok(object) => object,
        Err(error) => return runtime.fail(error),
    };
    *out = runtime.store(ApiValue::Object(object));
    TachyonStatus::Ok
}

/// Creates an array from `values[0..len]`.
#[ffi_export]
pub fn tachyon_array_new(
    runtime: *mut ::core::ffi::c_void,
    values: *const TachyonVal,
    len: usize,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime, a readable array of `len`
    // words and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    let words = if len == 0 || values.is_null() {
        &[][..]
    } else {
        unsafe { slice::from_raw_parts(values, len) }
    };
    let items: Vec<ApiValue> = words.iter().map(|word| runtime.load(*word)).collect();
    match runtime.context.new_array_from_values(items) {
        Ok(array) => {
            *out = runtime.store(ApiValue::Object(array));
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// The length of an array, or `None` when the word is not an array.
#[ffi_export]
pub fn tachyon_array_length(runtime: *mut ::core::ffi::c_void, value: TachyonVal) -> i64 {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let Some(object) = runtime.object(value) else {
        return -1;
    };
    let Ok(key) = runtime.runtime.intern_property_key("length") else {
        return -1;
    };
    match runtime.context.get_property(&object, &key) {
        Ok(ApiValue::Int(length)) => i64::from(length),
        Ok(ApiValue::Float(length)) if length >= 0.0 => length as i64,
        _ => -1,
    }
}

/// `object[key]`, with `key` read as a UTF-8 property name.
#[ffi_export]
pub fn tachyon_object_get(
    runtime: *mut ::core::ffi::c_void,
    object: TachyonVal,
    key: TachyonStr,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    let Some(object) = runtime.object(object) else {
        return runtime.failed(RuntimeError::Invariant("not an object"));
    };
    let key = match runtime.runtime.intern_property_key(&key.utf8()) {
        Ok(key) => key,
        Err(error) => return runtime.fail(error),
    };
    match runtime.context.get_property(&object, &key) {
        Ok(value) => {
            *out = runtime.store(value);
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// `object[key] = value`, with `key` read as a UTF-8 property name.
#[ffi_export]
pub fn tachyon_object_set(
    runtime: *mut ::core::ffi::c_void,
    object: TachyonVal,
    key: TachyonStr,
    value: TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    let Some(object) = runtime.object(object) else {
        return runtime.failed(RuntimeError::Invariant("not an object"));
    };
    let key = match runtime.runtime.intern_property_key(&key.utf8()) {
        Ok(key) => key,
        Err(error) => return runtime.fail(error),
    };
    let value = runtime.load(value);
    match runtime.context.set_property(&object, &key, value) {
        Ok(_) => TachyonStatus::Ok,
        Err(error) => runtime.fail(error),
    }
}

/// `delete object[key]`.
#[ffi_export]
pub fn tachyon_object_delete(
    runtime: *mut ::core::ffi::c_void,
    object: TachyonVal,
    key: TachyonStr,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    let Some(object) = runtime.object(object) else {
        return runtime.failed(RuntimeError::Invariant("not an object"));
    };
    let key = match runtime.runtime.intern_property_key(&key.utf8()) {
        Ok(key) => key,
        Err(error) => return runtime.fail(error),
    };
    match runtime.context.delete_property(&object, &key) {
        Ok(_) => TachyonStatus::Ok,
        Err(error) => runtime.fail(error),
    }
}

/// Whether `key in object`.
#[ffi_export]
pub fn tachyon_object_has(
    runtime: *mut ::core::ffi::c_void,
    object: TachyonVal,
    key: TachyonStr,
    out: *mut bool,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    let Some(object) = runtime.object(object) else {
        return runtime.failed(RuntimeError::Invariant("not an object"));
    };
    let key = match runtime.runtime.intern_property_key(&key.utf8()) {
        Ok(key) => key,
        Err(error) => return runtime.fail(error),
    };
    match runtime.context.has_property(&object, &key) {
        Ok(found) => {
            *out = found;
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Calls `callable` with `this` and `args[0..argc]`.
#[ffi_export]
pub fn tachyon_call(
    runtime: *mut ::core::ffi::c_void,
    callable: TachyonVal,
    this: TachyonVal,
    args: *const TachyonVal,
    argc: usize,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime, a readable argument array and
    // a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    let function = match runtime.callable(callable) {
        Ok(function) => function,
        Err(error) => return runtime.fail(error),
    };
    let words = if argc == 0 || args.is_null() {
        &[][..]
    } else {
        unsafe { slice::from_raw_parts(args, argc) }
    };
    let arguments: Vec<ApiValue> = words.iter().map(|word| runtime.load(*word)).collect();
    let this = runtime.load(this);
    match runtime.context.call(&function, this, &arguments) {
        Ok(value) => {
            *out = runtime.store(value);
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// `new callable(args[0..argc])`.
#[ffi_export]
pub fn tachyon_construct(
    runtime: *mut ::core::ffi::c_void,
    callable: TachyonVal,
    args: *const TachyonVal,
    argc: usize,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime, a readable argument array and
    // a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    let constructor = match runtime.callable(callable) {
        Ok(constructor) => constructor,
        Err(error) => return runtime.fail(error),
    };
    let words = if argc == 0 || args.is_null() {
        &[][..]
    } else {
        unsafe { slice::from_raw_parts(args, argc) }
    };
    let arguments: Vec<ApiValue> = words.iter().map(|word| runtime.load(*word)).collect();
    match runtime.context.construct(&constructor, &arguments) {
        Ok(value) => {
            *out = runtime.store(value);
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Compiles `source` as a script named `filename`, without running it.
/// The returned script is released with `tachyon_script_free`.
#[ffi_export]
pub fn tachyon_compile(
    runtime: *mut ::core::ffi::c_void,
    source: TachyonStr,
    filename: TachyonStr,
) -> *mut ::core::ffi::c_void {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    let text = source.utf8();
    let name = filename.utf8();
    match runtime.context.compile_with_filename(&text, &name) {
        Ok(script) => Box::into_raw(Box::new(TachyonScript { script })) as *mut core::ffi::c_void,
        Err(error) => {
            runtime.fail(error);
            core::ptr::null_mut()
        }
    }
}

/// Runs a script from `tachyon_compile`.
#[ffi_export]
pub fn tachyon_execute(
    runtime: *mut ::core::ffi::c_void,
    script: *mut ::core::ffi::c_void,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime, a script from
    // `tachyon_compile` and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    if script.is_null() {
        return runtime.failed(RuntimeError::Invariant("null script"));
    }
    let script = unsafe { &*(script as *const TachyonScript) };
    match runtime.context.execute(&script.script) {
        Ok(value) => {
            *out = runtime.store(value);
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Frees a script from `tachyon_compile`.
#[ffi_export]
pub fn tachyon_script_free(script: *mut ::core::ffi::c_void) {
    if script.is_null() {
        return;
    }
    // SAFETY: the pointer came from `tachyon_compile`.
    drop(unsafe { Box::from_raw(script as *mut TachyonScript) });
}

#[cfg(feature = "headers")]
/// Writes `include/tachyon.h` from the exported items.
///
/// Run with `cargo test -p tachyon-ffi --features headers -- --exact
/// generate_c_header --nocapture`. The file is checked in, so a change to an
/// export shows up as a diff.
#[test]
fn generate_c_header() -> std::io::Result<()> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("include/tachyon.h");
    ::safer_ffi::headers::builder()
        .with_guard("__TACHYON_H__")
        .to_file(path)?
        .generate()
}

/// One compiled RegExp program and the scratch buffers it runs with.
pub struct TachyonRegexp {
    program: oxide_regexp::CompiledRegExp,
    scratch: oxide_regexp::ScratchCache,
}

impl TachyonRegexp {
    /// A program compiled from a UTF-8 pattern and flags.
    fn compile(pattern: &str, flags: &str) -> Result<Box<TachyonRegexp>, String> {
        let pattern: Vec<u16> = pattern.encode_utf16().collect();
        let flags: Vec<u16> = flags.encode_utf16().collect();
        match oxide_regexp::compile(&pattern, &flags) {
            Ok(program) => Ok(Box::new(TachyonRegexp {
                program,
                scratch: oxide_regexp::ScratchCache::new(),
            })),
            Err(error) => Err(oxide_regexp::javascript_compile_error_message(&error).into()),
        }
    }
}

/// Compiles a RegExp pattern. Returns null and sets `tachyon_error` when the
/// pattern or the flags are invalid.
#[ffi_export]
pub fn tachyon_regexp_compile(
    runtime: *mut ::core::ffi::c_void,
    pattern: TachyonStr,
    flags: TachyonStr,
) -> *mut ::core::ffi::c_void {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.clear();
    match TachyonRegexp::compile(&pattern.utf8(), &flags.utf8()) {
        Ok(program) => Box::into_raw(program) as *mut core::ffi::c_void,
        Err(message) => {
            runtime.error = message;
            core::ptr::null_mut()
        }
    }
}

/// Frees a compiled RegExp.
#[ffi_export]
pub fn tachyon_regexp_free(regexp: *mut ::core::ffi::c_void) {
    if regexp.is_null() {
        return;
    }
    // SAFETY: the pointer came from `tachyon_regexp_compile`.
    drop(unsafe { Box::from_raw(regexp as *mut TachyonRegexp) });
}

/// Runs a compiled RegExp over `input` (UTF-16 code units) from `start`.
///
/// On a match, writes the number of capture ranges to `captures` and the
/// UTF-16 offset pairs to `ranges` (2 entries per capture, `-1` for an
/// unmatched one), and returns `true`. On no match, writes 0 and returns
/// `false`. A program or execution error is `TachyonStatus::Failed`.
#[ffi_export]
pub fn tachyon_regexp_exec(
    runtime: *mut ::core::ffi::c_void,
    regexp: *mut ::core::ffi::c_void,
    input: *const u16,
    len: usize,
    start: usize,
    ranges: *mut i64,
    ranges_cap: usize,
    captures: *mut usize,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime, a regexp from
    // `tachyon_regexp_compile`, a readable input and writable outputs.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let captures = unsafe { &mut *captures };
    runtime.clear();
    *captures = 0;
    if regexp.is_null() {
        return runtime.failed(RuntimeError::Invariant("null regexp"));
    }
    let regexp = unsafe { &mut *(regexp as *mut TachyonRegexp) };
    let units = if len == 0 || input.is_null() {
        &[][..]
    } else {
        unsafe { slice::from_raw_parts(input, len) }
    };
    let matched = match oxide_regexp::execute(&regexp.scratch, &regexp.program, units, start) {
        Ok(matched) => matched,
        Err(error) => {
            runtime.error = format!("{error:?}");
            return TachyonStatus::Failed;
        }
    };
    let Some(matched) = matched else {
        return TachyonStatus::Ok;
    };
    let captures_slice = matched.captures();
    let count = captures_slice.len().min(ranges_cap / 2);
    let ranges = if count == 0 || ranges.is_null() {
        &mut [][..]
    } else {
        unsafe { slice::from_raw_parts_mut(ranges, count * 2) }
    };
    for (index, capture) in captures_slice.iter().take(count).enumerate() {
        match capture {
            Some(range) => {
                ranges[index * 2] = range.start as i64;
                ranges[index * 2 + 1] = range.end as i64;
            }
            None => {
                ranges[index * 2] = -1;
                ranges[index * 2 + 1] = -1;
            }
        }
    }
    *captures = count;
    TachyonStatus::Ok
}

/// `value` as an int32 when it is one.
#[ffi_export]
pub fn tachyon_val_int32_value(value: TachyonVal, out: *mut i32) -> bool {
    let out = unsafe { &mut *out };
    match value.as_int32() {
        Some(number) => {
            *out = number;
            true
        }
        None => false,
    }
}

/// `value` as an f64 when it is a number (int32 widened, double as is).
#[ffi_export]
pub fn tachyon_val_number_value(value: TachyonVal, out: *mut f64) -> bool {
    let out = unsafe { &mut *out };
    if value.is_number() {
        *out = f64::from_bits(value.bits);
        return true;
    }
    match value.as_int32() {
        Some(number) => {
            *out = f64::from(number);
            true
        }
        None => false,
    }
}

/// `value` as a boolean: true, false, or `None` for `null` and `undefined`.
#[ffi_export]
pub fn tachyon_val_bool_value(value: TachyonVal, out: *mut bool) -> bool {
    let out = unsafe { &mut *out };
    if !value.is_special() {
        return false;
    }
    match value.special() {
        SPECIAL_TRUE => {
            *out = true;
            true
        }
        SPECIAL_FALSE => {
            *out = false;
            true
        }
        _ => false,
    }
}

/// Whether the word is `undefined`.
#[ffi_export]
pub fn tachyon_val_is_undefined(value: TachyonVal) -> bool {
    value.is_special() && value.special() == SPECIAL_UNDEFINED
}

/// Whether the word is `null`.
#[ffi_export]
pub fn tachyon_val_is_null(value: TachyonVal) -> bool {
    value.is_special() && value.special() == SPECIAL_NULL
}

/// The runtime's global object.
#[ffi_export]
pub fn tachyon_global_object(
    runtime: *mut ::core::ffi::c_void,
    out: *mut TachyonVal,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonVal::UNDEFINED;
    match runtime.context.global_object() {
        Ok(object) => {
            *out = runtime.store(ApiValue::Object(object));
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

/// Whether the word is callable.
#[ffi_export]
pub fn tachyon_val_is_callable(runtime: *mut ::core::ffi::c_void, value: TachyonVal) -> bool {
    // SAFETY: the caller passes a live runtime.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    runtime.callable(value).is_ok()
}

/// A JavaScript value's `typeof` as bytes in a buffer.
#[ffi_export]
pub fn tachyon_val_type_of_bytes(
    runtime: *mut ::core::ffi::c_void,
    value: TachyonVal,
    out: *mut TachyonBuffer,
) -> TachyonStatus {
    // SAFETY: the caller passes a live runtime and a writable out pointer.
    let runtime = unsafe { TachyonRuntime::from_ptr(runtime) };
    let out = unsafe { &mut *out };
    runtime.clear();
    *out = TachyonBuffer::empty();
    let value = runtime.load(value);
    match runtime.context.type_of(&value) {
        Ok(text) => {
            *out = TachyonBuffer::of(text.into_bytes());
            TachyonStatus::Ok
        }
        Err(error) => runtime.fail(error),
    }
}

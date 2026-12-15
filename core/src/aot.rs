//! Internal AOT execution boundary: `AotStatus`, `AotCx`, `AotEntry` and the
//! interpreter <-> AOT dispatch bridge.
//!
//! This module is the one AOT-boundary module in `oxide-core` that allows
//! `unsafe_code` (like `heap::region`), strictly for invoking C-ABI AOT
//! function pointers with raw `Value` bit patterns.

#![allow(unsafe_code)]

use alloc::vec::Vec;
use core::fmt;

use crate::embed::NativeCx;
use crate::heap::gc::{Handle, RootMark};
use crate::value::Value;
use crate::vm::{Cx, Throw, error};

/// Result code returned by an AOT function entry or an internal ABI helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum AotStatus {
    /// Completed normally; when applicable, the result was written to `out_val`.
    Ok = 0,
    /// A JavaScript exception was thrown and recorded on `AotCx`.
    Threw = 1,
    /// The AOT entry declined this call; the interpreter must fall back to
    /// executing the function bytecode from the start.
    Fallback = 2,
}

/// Relational comparison operator for `NativeCx::relation` / `tachyon_cmp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum CmpOp {
    Lt = 0,
    Lte = 1,
    Gt = 2,
    Gte = 3,
}

/// Internal execution context passed as an opaque pointer (`*mut AotCx`) to
/// AOT-compiled C functions and `tachyon_abi_v1` helpers.
///
/// Wraps a borrowed `NativeCx` (heap + realm + code store + host services) and
/// tracks any pending JS exception as a GC-rooted `Handle`.
pub struct AotCx<'a> {
    cx: NativeCx<'a>,
    exception: Option<Handle>,
    env: Option<crate::value::ObjectId>,
}

impl<'a> AotCx<'a> {
    #[inline]
    pub fn new(cx: NativeCx<'a>) -> Self {
        AotCx {
            cx,
            exception: None,
            env: None,
        }
    }

    #[inline]
    pub fn with_env(cx: NativeCx<'a>, env: Option<crate::value::ObjectId>) -> Self {
        AotCx {
            cx,
            exception: None,
            env,
        }
    }

    #[inline]
    pub fn env(&self) -> Option<crate::value::ObjectId> {
        self.env
    }

    #[inline]
    pub fn set_env(&mut self, env: Option<crate::value::ObjectId>) -> Option<crate::value::ObjectId> {
        core::mem::replace(&mut self.env, env)
    }

    #[inline]
    pub fn native(&self) -> &NativeCx<'a> {
        &self.cx
    }

    #[inline]
    pub fn native_mut(&mut self) -> &mut NativeCx<'a> {
        &mut self.cx
    }

    #[inline]
    pub fn root_mark(&self) -> RootMark {
        self.cx.heap().roots_ref().mark()
    }

    #[inline]
    pub fn root_push(&mut self, value: Value) {
        self.cx.heap_mut().roots().push(value);
    }

    #[inline]
    pub fn root_truncate(&mut self, mark: RootMark) {
        self.cx.heap_mut().roots().truncate(mark);
    }

    /// Records `value` as the pending exception (rooted in `Handles`).
    pub fn set_exception(&mut self, value: Value) {
        let value = if value.is_empty() {
            Value::UNDEFINED
        } else {
            value
        };
        if let Some(handle) = self.exception {
            self.cx.heap_mut().handles().set(handle, value);
        } else {
            let handle = self.cx.heap_mut().handles().create(value);
            self.exception = Some(handle);
        }
    }

    #[inline]
    pub fn has_exception(&self) -> bool {
        self.exception.is_some()
    }

    /// Removes and returns the pending exception, if any.
    pub fn take_exception(&mut self) -> Option<Value> {
        let handle = self.exception.take()?;
        let value = self.cx.heap().handles_ref().get(handle);
        self.cx.heap_mut().handles().release(handle);
        Some(value)
    }
}

impl Drop for AotCx<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.exception.take() {
            self.cx.heap_mut().handles().release(handle);
        }
    }
}

/// Raw C-ABI signature of an AOT-compiled function entry.
pub type AotEntryFn = unsafe extern "C" fn(
    cx: *mut AotCx<'_>,
    this_val: u64,
    args_ptr: *const u64,
    argc: usize,
    out_val: *mut u64,
) -> AotStatus;

/// An optional native AOT entry point attached to a `CodeUnit`.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct AotEntry(pub AotEntryFn);

impl AotEntry {
    #[inline]
    pub const fn new(func: AotEntryFn) -> Self {
        AotEntry(func)
    }

    #[inline]
    pub fn as_ptr(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Debug for AotEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AotEntry({:#x})", self.0 as usize)
    }
}

impl PartialEq for AotEntry {
    fn eq(&self, other: &Self) -> bool {
        self.0 as usize == other.0 as usize
    }
}

impl Eq for AotEntry {}

/// Outcome of dispatching a call to an `AotEntry`.
pub(crate) enum AotOutcome {
    Ok(Value),
    Threw(Throw),
    Fallback,
}

/// Invokes `entry` with `this` and `argc` arguments from `vm.registers[args_start..]`.
pub(crate) fn invoke_entry_from_registers(
    cx: &mut Cx<'_>,
    entry: AotEntry,
    this: Value,
    args_start: usize,
    argc: usize,
) -> AotOutcome {
    if !cx.heap.vm.enter_native() {
        return AotOutcome::Threw(error::stack_overflow(cx));
    }
    let root_mark = cx.heap.roots().mark();

    // Copy argument bit patterns into a stable buffer so `args_ptr` cannot
    // dangle if `cx.heap.vm.registers` reallocates during a re-entrant call.
    let mut stack_buf = [0u64; 8];
    let heap_buf: Vec<u64>;
    let args_ptr: *const u64 = if argc == 0 {
        core::ptr::null()
    } else {
        let args = &cx.heap.vm.registers[args_start..args_start + argc];
        if argc <= stack_buf.len() {
            for (dst, &val) in stack_buf.iter_mut().zip(args.iter()) {
                *dst = val.bits();
            }
            stack_buf.as_ptr()
        } else {
            heap_buf = args.iter().map(|v| v.bits()).collect();
            heap_buf.as_ptr()
        }
    };

    let mut out_bits = Value::UNDEFINED.bits();
    let (status, pending_exception) = {
        let mut aot_cx = AotCx::new(NativeCx::from_cx(cx));
        let status = unsafe {
            (entry.0)(
                (&mut aot_cx as *mut AotCx<'_>).cast(),
                this.bits(),
                args_ptr,
                argc,
                &mut out_bits,
            )
        };
        let exc = aot_cx.take_exception();
        (status, exc)
    };

    cx.heap.roots().truncate(root_mark);
    cx.heap.vm.leave_native();

    match status {
        AotStatus::Ok => AotOutcome::Ok(Value::from_bits(out_bits)),
        AotStatus::Threw => AotOutcome::Threw(Throw(pending_exception.unwrap_or(Value::UNDEFINED))),
        AotStatus::Fallback => AotOutcome::Fallback,
    }
}

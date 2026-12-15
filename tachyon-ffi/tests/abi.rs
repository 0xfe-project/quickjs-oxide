//! The C ABI driven from Rust: the same entries `csrc/smoke.c` calls.
//!
//! `csrc/smoke.c` compiles against `include/tachyon.h` and links
//! `libtachyon_ffi`; this file covers the same ground without a C compiler,
//! so `cargo test -p tachyon-ffi` checks the ABI's behaviour on its own.

#![allow(unsafe_code)]

use core::ffi::c_void;

use tachyon_ffi::{
    TachyonBuffer, TachyonStatus, TachyonStr, TachyonVal, tachyon_array_length, tachyon_array_new,
    tachyon_buffer_free, tachyon_call, tachyon_compile, tachyon_eval, tachyon_exception,
    tachyon_execute, tachyon_gc, tachyon_error, tachyon_object_get, tachyon_object_has,
    tachyon_object_new, tachyon_object_set, tachyon_regexp_compile, tachyon_regexp_exec,
    tachyon_regexp_free, tachyon_runtime_free, tachyon_runtime_new, tachyon_script_free,
    tachyon_val_is_object, tachyon_val_strict_equal, tachyon_val_to_string, tachyon_val_undefined,
};

fn view(text: &str) -> TachyonStr {
    TachyonStr {
        ptr: text.as_ptr(),
        len: text.len(),
    }
}

fn undefined() -> TachyonVal {
    tachyon_val_undefined()
}

fn eval(runtime: *mut c_void, source: &str) -> TachyonVal {
    let mut out = undefined();
    let status = tachyon_eval(runtime, view(source), view("abi.js"), &mut out);
    assert_eq!(status, TachyonStatus::Ok, "eval of {source:?}");
    out
}

fn empty_buffer() -> TachyonBuffer {
    TachyonBuffer {
        ptr: core::ptr::null_mut(),
        len: 0,
        cap: 0,
    }
}

fn text(runtime: *mut c_void, value: TachyonVal) -> String {
    let mut buffer = empty_buffer();
    assert_eq!(
        tachyon_val_to_string(runtime, value, &mut buffer),
        TachyonStatus::Ok
    );
    let bytes = unsafe { core::slice::from_raw_parts(buffer.ptr, buffer.len) }.to_vec();
    tachyon_buffer_free(buffer);
    String::from_utf8(bytes).unwrap()
}

#[test]
fn the_abi_evaluates_calls_objects_and_catches() {
    let runtime = tachyon_runtime_new();
    assert!(!runtime.is_null());

    assert_eq!(eval(runtime, "6 * 7").bits, 0xFFF9_0000_0000_002A);
    assert_eq!(text(runtime, eval(runtime, "'hello'.toUpperCase()")), "HELLO");

    let object = eval(runtime, "({ answer: 40 })");
    assert!(tachyon_val_is_object(runtime, object));
    let mut answer = undefined();
    assert_eq!(
        tachyon_object_get(runtime, object, view("answer"), &mut answer),
        TachyonStatus::Ok
    );
    assert_eq!(answer.bits, 0xFFF9_0000_0000_0028);

    let extra = eval(runtime, "2");
    assert_eq!(
        tachyon_object_set(runtime, object, view("two"), extra),
        TachyonStatus::Ok
    );
    let mut two = undefined();
    assert_eq!(
        tachyon_object_get(runtime, object, view("two"), &mut two),
        TachyonStatus::Ok
    );
    assert_eq!(two.bits, 0xFFF9_0000_0000_0002);
    let mut found = false;
    assert_eq!(
        tachyon_object_has(runtime, object, view("answer"), &mut found),
        TachyonStatus::Ok
    );
    assert!(found);
    assert_eq!(
        tachyon_object_get(runtime, object, view("missing"), &mut answer),
        TachyonStatus::Ok
    );
    assert_eq!(answer, undefined());
    assert!(tachyon_val_strict_equal(runtime, undefined(), undefined()));

    let mut fresh = undefined();
    assert_eq!(tachyon_object_new(runtime, &mut fresh), TachyonStatus::Ok);
    assert!(tachyon_val_is_object(runtime, fresh));

    let items = [eval(runtime, "1"), eval(runtime, "2"), eval(runtime, "3")];
    let mut array = undefined();
    assert_eq!(
        tachyon_array_new(runtime, items.as_ptr(), 3, &mut array),
        TachyonStatus::Ok
    );
    assert_eq!(tachyon_array_length(runtime, array), 3);

    let function = eval(runtime, "(function (a, b) { return a + b; })");
    let mut result = undefined();
    assert_eq!(
        tachyon_call(runtime, function, undefined(), items.as_ptr(), 2, &mut result),
        TachyonStatus::Ok
    );
    assert_eq!(result.bits, 0xFFF9_0000_0000_0003);

    // A thrown exception arrives as Threw with the value in tachyon_exception.
    let throwing = eval(runtime, "(function () { throw new RangeError('nope'); })");
    let status = tachyon_call(runtime, throwing, undefined(), core::ptr::null(), 0, &mut result);
    assert_eq!(status, TachyonStatus::Threw);
    let exception = tachyon_exception(runtime);
    let message = text(runtime, exception);
    assert!(message.starts_with("RangeError"), "{message}");

    // Syntax errors are a SyntaxError the script threw, as in QuickJS.
    let mut out = undefined();
    assert_eq!(
        tachyon_eval(runtime, view("let = ;"), view("abi.js"), &mut out),
        TachyonStatus::Threw
    );
    let syntax = tachyon_exception(runtime);
    assert!(text(runtime, syntax).starts_with("SyntaxError"));

    // Compiled scripts run through a separate entry.
    let script = tachyon_compile(runtime, view("40 + 2"), view("compiled.js"));
    assert!(!script.is_null());
    let mut scripted = undefined();
    assert_eq!(
        tachyon_execute(runtime, script, &mut scripted),
        TachyonStatus::Ok
    );
    assert_eq!(scripted.bits, 0xFFF9_0000_0000_002A);
    tachyon_script_free(script);

    // A collection keeps what the C side holds in slots.
    assert_eq!(tachyon_gc(runtime), TachyonStatus::Ok);
    assert_eq!(
        tachyon_object_get(runtime, object, view("answer"), &mut answer),
        TachyonStatus::Ok
    );
    assert_eq!(answer.bits, 0xFFF9_0000_0000_0028);

    tachyon_runtime_free(runtime);
}

#[test]
fn the_abi_compiles_and_runs_a_regexp() {
    let runtime = tachyon_runtime_new();
    let regexp = tachyon_regexp_compile(runtime, view("(\\d+)-(\\d+)"), view("g"));
    assert!(!regexp.is_null());
    let input: Vec<u16> = "ab 12-34 cd".encode_utf16().collect();
    let mut ranges = [0i64; 8];
    let mut captures = 0usize;
    assert_eq!(
        tachyon_regexp_exec(
            runtime,
            regexp,
            input.as_ptr(),
            input.len(),
            0,
            ranges.as_mut_ptr(),
            8,
            &mut captures
        ),
        TachyonStatus::Ok
    );
    assert_eq!(captures, 3);
    assert_eq!(&ranges[..6], &[3, 8, 3, 5, 6, 8]);
    tachyon_regexp_free(regexp);

    // An invalid pattern is Failed with the message in tachyon_error.
    let bad = tachyon_regexp_compile(runtime, view("("), view(""));
    assert!(bad.is_null());
    let error = tachyon_error(runtime);
    assert!(!error.to_str().is_empty());
    tachyon_runtime_free(runtime);
}

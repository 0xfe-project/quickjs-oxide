//! The C ABI driven from Rust: the same entries `csrc/smoke.c` calls.
//!
//! `csrc/smoke.c` compiles against `include/tachyon.h` and links
//! `libtachyon_ffi`; this file covers the same ground without a C compiler,
//! so `cargo test -p tachyon-ffi` checks the ABI's behaviour on its own.

#![allow(unsafe_code)]

use core::ffi::c_void;

use tachyon_ffi::*;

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

#[test]
fn the_abi_covers_strings_symbols_errors_and_conversions() {
    let runtime = tachyon_runtime_new();
    let greeting = eval(runtime, "'a' + 'b'");
    assert!(tachyon_val_is_string(runtime, greeting));
    let mut buffer = empty_buffer();
    assert_eq!(tachyon_string_bytes(runtime, greeting, &mut buffer), TachyonStatus::Ok);
    assert_eq!(std::str::from_utf8(unsafe { core::slice::from_raw_parts(buffer.ptr, buffer.len) }).unwrap(), "ab");
    tachyon_buffer_free(buffer);
    let mut length = 0usize;
    assert!(tachyon_string_length(runtime, greeting, &mut length));
    assert_eq!(length, 2);

    let mut number = 0.0f64;
    assert_eq!(tachyon_to_number(runtime, eval(runtime, "'41'"), &mut number), TachyonStatus::Ok);
    assert_eq!(number, 41.0);
    let mut stringified = tachyon_val_undefined();
    assert_eq!(tachyon_to_string(runtime, eval(runtime, "41"), &mut stringified), TachyonStatus::Ok);
    assert_eq!(text(runtime, stringified), "41");

    let mut printed = empty_buffer();
    assert_eq!(tachyon_print_value(runtime, eval(runtime, "({a: 1})"), &mut printed), TachyonStatus::Ok);
    assert!(printed.len > 0);
    tachyon_buffer_free(printed);

    let mut symbol = tachyon_val_undefined();
    assert_eq!(tachyon_symbol_new(runtime, view("tag"), &mut symbol), TachyonStatus::Ok);
    let mut description = tachyon_val_undefined();
    assert_eq!(tachyon_symbol_description(runtime, symbol, &mut description), TachyonStatus::Ok);
    assert_eq!(text(runtime, description), "tag");

    let mut iterator = tachyon_val_undefined();
    assert_eq!(tachyon_well_known_symbol(runtime, 1, &mut iterator), TachyonStatus::Ok);

    let mut error = tachyon_val_undefined();
    assert_eq!(tachyon_error_new(runtime, 4, view("boom"), &mut error), TachyonStatus::Ok);
    assert!(tachyon_val_is_error(runtime, error));

    tachyon_runtime_free(runtime);
}

#[test]
fn the_abi_covers_prototypes_keys_arrays_and_modules() {
    let runtime = tachyon_runtime_new();
    let object = eval(runtime, "({ a: 1, b: 2 })");
    assert!(tachyon_val_is_object(runtime, object));
    assert!(!tachyon_val_is_array(runtime, object));

    let mut prototype = tachyon_val_undefined();
    assert_eq!(tachyon_object_prototype(runtime, object, &mut prototype), TachyonStatus::Ok);
    assert!(tachyon_val_is_object(runtime, prototype));

    let mut changed = false;
    assert_eq!(
        tachyon_object_set_prototype(runtime, object, tachyon_val_null(), &mut changed),
        TachyonStatus::Ok
    );
    assert!(changed);

    let mut keys = tachyon_val_undefined();
    assert_eq!(tachyon_object_own_keys(runtime, object, &mut keys), TachyonStatus::Ok);
    assert_eq!(tachyon_array_length(runtime, keys), 2);

    let mut found = false;
    // The prototype is null now, but the object's own property is still there.
    assert_eq!(
        tachyon_object_has_property(runtime, object, view("a"), &mut found),
        TachyonStatus::Ok
    );
    assert!(found);
    assert_eq!(
        tachyon_object_has_property(runtime, object, view("nope"), &mut found),
        TachyonStatus::Ok
    );
    assert!(!found);

    let mut array = tachyon_val_undefined();
    assert_eq!(tachyon_array_new(runtime, core::ptr::null(), 0, &mut array), TachyonStatus::Ok);
    assert!(tachyon_val_is_array(runtime, array));
    assert_eq!(tachyon_array_set(runtime, array, 0, tachyon_val_int32(9)), TachyonStatus::Ok);
    let mut element = tachyon_val_undefined();
    assert_eq!(tachyon_array_get(runtime, array, 0, &mut element), TachyonStatus::Ok);
    assert_eq!(element.bits, 0xFFF9_0000_0000_0009);

    let module = tachyon_module_compile(runtime, view("export const answer = 41 + 1;"), view("m.js"));
    assert!(!module.is_null());
    let mut evaluated = tachyon_val_undefined();
    assert_eq!(tachyon_module_execute(runtime, module, &mut evaluated), TachyonStatus::Ok);
    tachyon_module_free(module);

    tachyon_runtime_free(runtime);
}

#[test]
fn the_abi_covers_promises_buffers_and_runtime_services() {
    let runtime = tachyon_runtime_new();

    let mut words = [tachyon_val_undefined(); 3];
    assert_eq!(tachyon_promise_new(runtime, words.as_mut_ptr()), TachyonStatus::Ok);
    let mut state = -1i32;
    let mut result = tachyon_val_undefined();
    assert!(tachyon_promise_state(runtime, words[0], &mut state, &mut result));
    assert_eq!(state, 0);
    let mut resolved = tachyon_val_undefined();
    let args = [tachyon_val_int32(7)];
    assert_eq!(
        tachyon_call(runtime, words[1], tachyon_val_undefined(), args.as_ptr(), 1, &mut resolved),
        TachyonStatus::Ok
    );
    assert!(tachyon_promise_state(runtime, words[0], &mut state, &mut result));
    assert_eq!(state, 1);
    assert_eq!(result.bits, 0xFFF9_0000_0000_0007);

    let mut buffer = tachyon_val_undefined();
    let seed = [1u8, 2, 3, 4];
    assert_eq!(
        tachyon_array_buffer_new(runtime, seed.as_ptr(), seed.len(), &mut buffer),
        TachyonStatus::Ok
    );
    let mut length = 0usize;
    assert!(tachyon_array_buffer_len(runtime, buffer, &mut length));
    assert_eq!(length, 4);
    assert_eq!(
        tachyon_array_buffer_write(runtime, buffer, 1, [9u8, 9].as_ptr(), 2),
        TachyonStatus::Ok
    );
    let mut bytes = empty_buffer();
    assert_eq!(tachyon_array_buffer_bytes(runtime, buffer, &mut bytes), TachyonStatus::Ok);
    assert_eq!(unsafe { core::slice::from_raw_parts(bytes.ptr, bytes.len) }, &[1, 9, 9, 4]);
    tachyon_buffer_free(bytes);

    let mut view_array = tachyon_val_undefined();
    assert_eq!(
        tachyon_typed_array_new(runtime, 1, buffer, 0, 0, false, &mut view_array),
        TachyonStatus::Ok
    );
    let mut kind = -1i32;
    let mut view_buffer = tachyon_val_undefined();
    let (mut offset, mut view_length) = (0usize, 0usize);
    let mut has_length = false;
    assert!(tachyon_typed_array_view(
        runtime,
        view_array,
        &mut kind,
        &mut view_buffer,
        &mut offset,
        &mut view_length,
        &mut has_length
    ));
    assert_eq!(kind, 1);
    assert_eq!(view_length, 4);
    assert!(has_length);
    assert_eq!(tachyon_typed_array_element_size(kind), 1);

    let mut stats = [0usize; 3];
    assert_eq!(tachyon_gc_stats(runtime, stats.as_mut_ptr()), TachyonStatus::Ok);
    assert_eq!(tachyon_set_gc_policy(runtime, 1), TachyonStatus::Ok);
    assert_eq!(tachyon_gc(runtime), TachyonStatus::Ok);
    assert_eq!(tachyon_set_gc_policy(runtime, 0), TachyonStatus::Ok);

    let interrupt = tachyon_interrupt_handle(runtime);
    assert!(!interrupt.is_null());
    assert!(!tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt(interrupt);
    assert!(tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt_clear(interrupt);
    assert!(!tachyon_interrupt_is_set(interrupt));
    tachyon_interrupt_handle_free(interrupt);

    let mut disassembled = empty_buffer();
    assert_eq!(tachyon_disassemble(runtime, view("1 + 1"), view("d.js"), &mut disassembled), TachyonStatus::Ok);
    assert!(disassembled.len > 0);
    tachyon_buffer_free(disassembled);

    let mut pending = false;
    assert_eq!(tachyon_has_pending_job(runtime, &mut pending), TachyonStatus::Ok);

    tachyon_runtime_free(runtime);
}

#[test]
fn the_abi_canonicalizes_nans_in_the_boxed_tag_range() {
    // Every NaN bit pattern >= BOXED_MIN (0xFFF9..=0xFFFF) would alias
    // int32 / special / slot tags if passed through verbatim.
    for tag in 0xFFF9u64..=0xFFFFu64 {
        let payload = (tag << 48) | 0x0000_0000_0000_002A;
        let value = tachyon_val_number(f64::from_bits(payload));
        assert_eq!(value.bits, 0x7FF8_0000_0000_0000, "tag {tag:#x} was not canonicalized");
        let mut out = 0.0f64;
        assert!(tachyon_val_number_value(value, &mut out));
        assert!(out.is_nan());
        let mut int_out = 0i32;
        assert!(!tachyon_val_int32_value(value, &mut int_out));
        assert!(!tachyon_val_is_undefined(value));
        assert!(!tachyon_val_is_null(value));
    }

    // Regular doubles and standard quiet NaNs stay intact.
    let normal = tachyon_val_number(-3.25);
    let mut out = 0.0f64;
    assert!(tachyon_val_number_value(normal, &mut out));
    assert_eq!(out, -3.25);
}

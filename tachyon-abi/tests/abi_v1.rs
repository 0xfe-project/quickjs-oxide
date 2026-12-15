#![allow(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

use oxide_core::{AotCx, AotEntry, AotStatus, Value};
use quickjs_oxide::engine::api::core::{EvalOptions, Runtime, Value as ApiValue};

// Ensure tachyon_abi symbols are linked into the test binary for csrc/aot_kernels.c.
extern crate tachyon_abi;

unsafe extern "C" {
    fn c_aot_add_and_callback(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_fallback_if_non_number(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_throw_custom(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_propagate_js_throw(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_catch_js_throw(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_shape_and_slots(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_root_stress(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
    fn c_aot_echo_to_number(cx: *mut AotCx<'_>, this_val: u64, args_ptr: *const u64, argc: usize, out_val: *mut u64) -> AotStatus;
}

fn eval_js(rt: &Runtime, source: &str) -> ApiValue {
    let ctx = rt.context();
    ctx.eval_with_options(source, &EvalOptions::new("test.js")).unwrap()
}

fn as_str(v: &ApiValue) -> String {
    match v {
        ApiValue::String(s) => s.to_string(),
        other => panic!("expected string, got {other:?}"),
    }
}

#[test]
fn js_calls_c_aot_and_c_aot_calls_back_into_js() {
    let rt = Runtime::new();
    let f = eval_js(&rt, "function target(a, b, cb) { return -999; } target");
    assert!(rt.set_function_aot_entry(&f, Some(AotEntry::new(c_aot_add_and_callback))).unwrap());

    let res = eval_js(&rt, "target(19, 23, function(sum) { return sum * 2; })");
    assert_eq!(res.as_number(), Some(84.0));

    let res = eval_js(&rt, "target('hello, ', 'aot', function(s) { return s.toUpperCase(); })");
    assert_eq!(as_str(&res), "HELLO, AOT");
}

#[test]
fn aot_fallback_executes_original_bytecode_from_entry() {
    let rt = Runtime::new();
    let f = eval_js(&rt, "function compute(a, b) { return String(a) + ':' + String(b); } compute");
    assert!(rt.set_function_aot_entry(&f, Some(AotEntry::new(c_aot_fallback_if_non_number))).unwrap());

    let fast = eval_js(&rt, "compute(4, 2)");
    assert_eq!(fast.as_number(), Some(42.0));

    let fallback = eval_js(&rt, "compute('foo', 'bar')");
    assert_eq!(as_str(&fallback), "foo:bar");

    let fallback_short = eval_js(&rt, "compute(7)");
    assert_eq!(as_str(&fallback_short), "7:undefined");
}

#[test]
fn exceptions_propagate_across_js_and_aot_boundaries() {
    let rt = Runtime::new();

    // 1. C AOT throws -> caught by JS try/catch
    let thrower = eval_js(&rt, "function boom() { return 0; } boom");
    assert!(rt.set_function_aot_entry(&thrower, Some(AotEntry::new(c_aot_throw_custom))).unwrap());
    let caught = eval_js(&rt, "let out = ''; try { boom(); } catch (e) { out = 'caught:' + e; } out");
    assert_eq!(as_str(&caught), "caught:aot-boom");

    // 2. JS throws -> through C AOT tachyon_call -> caught by outer JS try/catch
    let prop = eval_js(&rt, "function run(fn) { return 0; } run");
    assert!(rt.set_function_aot_entry(&prop, Some(AotEntry::new(c_aot_propagate_js_throw))).unwrap());
    let caught2 = eval_js(&rt, "let msg = ''; try { run(function() { throw new TypeError('inner-fail'); }); } catch (e) { msg = e.name + ':' + e.message; } msg");
    assert_eq!(as_str(&caught2), "TypeError:inner-fail");

    // 3. JS throws -> caught inside C AOT via tachyon_take_exception -> returned as value
    let catcher = eval_js(&rt, "function trap(fn) { return 0; } trap");
    assert!(rt.set_function_aot_entry(&catcher, Some(AotEntry::new(c_aot_catch_js_throw))).unwrap());
    let trapped = eval_js(&rt, "trap(function() { throw 'recovered-from-js'; })");
    assert_eq!(as_str(&trapped), "recovered-from-js");
}

#[test]
fn object_literal_shape_guard_slots_and_generic_props() {
    let rt = Runtime::new();
    let maker = eval_js(&rt, "function make() { return null; } make");
    assert!(rt.set_function_aot_entry(&maker, Some(AotEntry::new(c_aot_shape_and_slots))).unwrap());

    let res = eval_js(&rt, "const o = make(); o.x + ',' + o.y + ',' + o.z");
    assert_eq!(as_str(&res), "99,20,3");
}

#[test]
fn root_stack_keeps_heap_objects_alive_across_allocations_and_gc() {
    let rt = Runtime::new();
    let stress = eval_js(&rt, "function gcTest() { return 0; } gcTest");
    assert!(rt.set_function_aot_entry(&stress, Some(AotEntry::new(c_aot_root_stress))).unwrap());

    for _ in 0..5 {
        let res = eval_js(&rt, "gcTest()");
        assert_eq!(res.as_number(), Some(12345.0));
    }
}

#[test]
fn nan_and_negative_zero_roundtrip_across_aot_boundary() {
    let rt = Runtime::new();
    let echo = eval_js(&rt, "function echoNum(x) { return 0; } echoNum");
    assert!(rt.set_function_aot_entry(&echo, Some(AotEntry::new(c_aot_echo_to_number))).unwrap());

    let neg_zero_ok = eval_js(&rt, "const z = echoNum(-0); Object.is(z, -0) && (1 / z) === -Infinity");
    assert_eq!(neg_zero_ok, ApiValue::Bool(true));

    let neg_zero_str_ok = eval_js(&rt, "Object.is(echoNum('-0'), -0)");
    assert_eq!(neg_zero_str_ok, ApiValue::Bool(true));

    let nan_ok = eval_js(&rt, "Number.isNaN(echoNum(NaN)) && Number.isNaN(echoNum('not-a-num'))");
    assert_eq!(nan_ok, ApiValue::Bool(true));

    let boxed_nan = f64::from_bits(0xFFFA_0000_0000_0001);
    let bits = tachyon_abi::tachyon_val_from_f64(boxed_nan);
    assert_eq!(bits, oxide_core::value::CANONICAL_NAN);
    assert!(Value::from_bits(bits).as_f64().unwrap().is_nan());
}

#[test]
fn aot_dispatch_covers_method_call_apply_and_rust_callbacks() {
    let rt = Runtime::new();
    let f = eval_js(&rt, "function combine(a, b) { return a - b; } combine");
    assert!(rt.set_function_aot_entry(&f, Some(AotEntry::new(c_aot_fallback_if_non_number))).unwrap());

    let res = eval_js(&rt, "const o = { combine }; [o.combine(3, 5), combine.call(null, 2, 7), combine.apply(null, [6, 1]), [1, 2, 3].map(combine).join(',')].join('|')");
    assert_eq!(as_str(&res), "35|27|61|10,21,32");
}

#[test]
fn staticlib_links_cleanly_with_c11_smoke_test() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().expect("workspace root");
    let lib_a = workspace_root.join("target/debug/libtachyon_abi.a");
    if !lib_a.exists() {
        let build = Command::new(env!("CARGO"))
            .args(["build", "-p", "tachyon-abi"])
            .current_dir(workspace_root)
            .status()
            .expect("cargo build -p tachyon-abi");
        assert!(build.success(), "failed to build libtachyon_abi.a");
    }
    let out_bin = std::env::temp_dir().join("tachyon_abi_static_smoke");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-ffp-contract=off"])
        .arg(manifest_dir.join("csrc/aot_kernels.c"))
        .arg(manifest_dir.join("csrc/static_link_smoke.c"))
        .arg(&lib_a)
        .args(["-lm", "-lpthread", "-ldl", "-o"])
        .arg(&out_bin)
        .status()
        .expect("invoke C compiler");
    assert!(compile.success(), "static linking against libtachyon_abi.a failed");

    let run = Command::new(&out_bin).status().expect("run static smoke binary");
    let _ = std::fs::remove_file(&out_bin);
    assert!(run.success(), "static smoke binary failed");
}

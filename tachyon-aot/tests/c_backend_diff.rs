use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use tachyon::engine::api::core::{
    EvalOptions, Host, CliHelpers, Runtime, RuntimeOptions, Stream,
};
use tachyon_aot::{
    CBackend, CBackendConfig, NativeBuildConfig, ParseGoal, SourceKind, compile_source_to_native,
    compile_with_backend, lower_source,
};

struct CaptureHost {
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Host for CaptureHost {
    fn write(&mut self, stream: Stream, text: &[u8]) {
        match stream {
            Stream::Stdout => self.stdout.lock().unwrap().extend_from_slice(text),
            Stream::Stderr => self.stderr.lock().unwrap().extend_from_slice(text),
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn ensure_tachyon_abi_staticlib() -> PathBuf {
    static LIB_PATH: OnceLock<PathBuf> = OnceLock::new();
    LIB_PATH
        .get_or_init(|| {
            let root = workspace_root();
            let mut cmd = Command::new(env!("CARGO"));
            cmd.args(["build", "-p", "tachyon-abi"]);
            if cfg!(feature = "gc-stress") {
                cmd.args(["--features", "gc-stress"]);
            }
            let status = cmd
                .current_dir(&root)
                .status()
                .expect("invoke cargo build -p tachyon-abi");
            assert!(status.success(), "cargo build -p tachyon-abi failed");
            root.join("target/debug/libtachyon_abi.a")
        })
        .clone()
}

fn run_interpreter(source: &str, source_kind: SourceKind) -> (bool, String) {
    let js = if matches!(source_kind, SourceKind::TypeScript | SourceKind::Tsx) {
        tachyon_frontend::lower("diff.ts", source, source_kind, ParseGoal::Script)
            .expect("frontend lower")
            .code
    } else {
        source.to_owned()
    };
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let host = CaptureHost {
        stdout: Arc::clone(&stdout),
        stderr: Arc::clone(&stderr),
    };
    let rt = Runtime::with_host(host, RuntimeOptions::default());
    if cfg!(feature = "gc-stress") {
        let _ = rt.set_gc_stress(Some(1));
    }
    let ctx = rt.context();
    ctx.install_tachyon_helpers(&CliHelpers::default())
        .expect("install_tachyon_helpers");
    let ok = match ctx.eval_with_options(&js, &EvalOptions::default()) {
        Ok(_) => {
            let _ = rt.run_jobs();
            true
        }
        Err(_) => false,
    };
    let out = String::from_utf8_lossy(&stdout.lock().unwrap()).into_owned();
    (ok, out)
}

fn run_native_aot(
    case_name: &str,
    source: &str,
    source_kind: SourceKind,
) -> (bool, String) {
    let root = workspace_root();
    let lib = ensure_tachyon_abi_staticlib();
    let mut cfg = NativeBuildConfig::for_workspace(&root, false);
    cfg.abi_static_lib = lib;
    cfg.gc_stress_interval = if cfg!(feature = "gc-stress") { 1 } else { 0 };
    let ext = if matches!(source_kind, SourceKind::TypeScript) {
        "ts"
    } else {
        "js"
    };
    let filename = format!("{case_name}.{ext}");
    let out_dir = std::env::temp_dir().join("tachyon_aot_diff_tests");
    let _ = std::fs::create_dir_all(&out_dir);
    let exe = out_dir.join(format!(
        "{case_name}_{}",
        if cfg!(feature = "gc-stress") { "stress" } else { "norm" }
    ));

    let artifact = compile_source_to_native(
        &filename,
        source,
        source_kind,
        ParseGoal::Script,
        &exe,
        &cfg,
    )
    .unwrap_or_else(|e| panic!("native build failed for {case_name}: {e}"));

    assert!(
        artifact.cflags.iter().any(|f| f == "-ffp-contract=off"),
        "missing mandatory -ffp-contract=off"
    );

    let run = Command::new(&artifact.executable)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", artifact.executable.display()));
    let _ = std::fs::remove_file(&artifact.executable);
    let _ = std::fs::remove_file(&artifact.c_source_path);
    let out = String::from_utf8_lossy(&run.stdout).into_owned();
    (run.status.success(), out)
}

fn assert_diff(case_name: &str, source: &str, source_kind: SourceKind) {
    let (interp_ok, interp_out) = run_interpreter(source, source_kind);
    let (aot_ok, aot_out) = run_native_aot(case_name, source, source_kind);
    assert_eq!(
        aot_ok, interp_ok,
        "[{case_name}] exit status mismatch: aot_ok={aot_ok} interp_ok={interp_ok}
aot_out={aot_out:?}
interp_out={interp_out:?}"
    );
    assert_eq!(
        aot_out, interp_out,
        "[{case_name}] stdout mismatch:
AOT:
{aot_out}
INTERP:
{interp_out}"
    );
}

#[test]
fn c_backend_emits_required_header_macros_and_flags() {
    let src = r#"
        function sum(n: number): number {
            let s = 0;
            for (let i = 0; i < n; i++) s += i;
            return s;
        }
    "#;
    let module = lower_source("flags.ts", src, SourceKind::TypeScript, ParseGoal::Script).unwrap();
    let out = compile_with_backend(&module, &CBackend::new(CBackendConfig::default())).unwrap();
    assert!(out.source.contains("#include \"tachyon_abi_v1.h\""));
    assert!(out.source.contains("TACHYON_GC_STRESS_INTERVAL"));
    assert!(out.source.contains("TachyonPropIC"));
    assert!(out.required_cflags.iter().any(|f| f == "-ffp-contract=off"));
}

#[test]
fn diff_numeric_edge_cases_nan_negzero_inf_overflow() {
    let src = r#"
        function checkEdges(): void {
            const z = 0;
            const nz = -z;
            console.log("negzero", Object.is(nz, -0), 1 / nz === -Infinity, 1 / z === Infinity);
            const nan = 0 / 0;
            console.log("nan", Number.isNaN(nan), nan === nan, nan !== nan);
            const maxI32 = 2147483647;
            const minI32 = -2147483648;
            console.log("overflow", maxI32 + 1, minI32 - 1, -minI32, 100000 * 100000);
            console.log("rem", -7 % 3, 7 % -3, -7 % -3);
            console.log("bit", (-1) >>> 0, (1 << 31), (1 << 31) >> 1, ~0, 5 ^ 3);
            console.log("math", Math.floor(-1.2), Math.ceil(-1.2), Math.trunc(-1.9), Math.round(-0.5), Object.is(Math.round(-0.5), -0), Math.sqrt(9), Math.abs(-42));
        }
        checkEdges();
    "#;
    assert_diff("numeric_edges", src, SourceKind::TypeScript);
}

#[test]
fn diff_return_values_and_recursion() {
    let src = r#"
        function fib(n: number): number {
            return n < 2 ? n : fib(n - 1) + fib(n - 2);
        }
        function pick(flag: boolean): string {
            return flag ? "yes" : "no";
        }
        function nothing(): void {}
        console.log(fib(15), pick(true), pick(false), nothing(), null, undefined, true, false);
    "#;
    assert_diff("returns_recursion", src, SourceKind::TypeScript);
}

#[test]
fn diff_exceptions_try_catch_finally_and_cross_boundary() {
    let src = r#"
        function boom(x: number): number {
            if (x < 0) throw "neg:" + x;
            return x * 2;
        }
        let log = "";
        try {
            log += boom(3) + ",";
            log += boom(-5) + ",";
        } catch (e) {
            log += "caught(" + e + "),";
        } finally {
            log += "fin";
        }
        console.log(log);

        let outer = "";
        try {
            try {
                throw "inner";
            } finally {
                outer += "inner-fin,";
            }
        } catch (e) {
            outer += "outer-caught:" + e;
        }
        console.log(outer);
    "#;
    assert_diff("exceptions", src, SourceKind::TypeScript);
}

#[test]
fn diff_closures_upvalues_and_higher_order() {
    let src = r#"
        function makeCounter(start: number): () => number {
            let v = start;
            return () => {
                v = v + 1;
                return v;
            };
        }
        function makeAdder(k: number): (x: number) => number {
            return (x: number) => x + k;
        }
        const c1 = makeCounter(10);
        const c2 = makeCounter(100);
        const add7 = makeAdder(7);
        console.log(c1(), c1(), c2(), c1(), add7(35));

        const arr = [1, 2, 3, 4, 5];
        const mapped = arr.map((x: number) => x * 3);
        const filtered = mapped.filter((x: number) => x > 6);
        console.log(mapped.join(","), filtered.join(","));
    "#;
    assert_diff("closures", src, SourceKind::TypeScript);
}

#[test]
fn diff_objects_shape_guards_polymorphic_ic_and_gc_roots() {
    let src = r#"
        function makeNode(a: number, b: number) {
            return { a: a, b: b, tag: "n" + a };
        }
        function readSum(o: any): number {
            return o.a + o.b;
        }
        let total = 0;
        const kept: any[] = [];
        for (let i = 0; i < 40; i++) {
            const liveObj = makeNode(i, i * 2);
            const tmp1 = { x: i, y: i + 1, s: "tmp" + i };
            const tmp2 = { z: i * 3, a: i, b: i + 10 };
            liveObj.a = liveObj.a + 1;
            total += liveObj.a + liveObj.b + readSum(liveObj) + readSum(tmp2) + tmp1.x;
            if (i % 5 === 0) kept.push(liveObj);
        }
        console.log("obj", total, kept.length, kept[kept.length - 1].tag);
    "#;
    assert_diff("objects_ic_gc", src, SourceKind::TypeScript);
}

#[test]
fn diff_fast_loops_arrays_typed_arrays_and_control_flow() {
    let src = r#"
        const a: number[] = [];
        const b: number[] = [];
        for (let i = 0; i < 200; i++) {
            a.push(i * 0.5);
            b.push(i + 1);
        }
        let dot = 0;
        for (let i = 0; i < a.length; i++) {
            dot += a[i] * b[i];
        }
        const ta = new Int32Array(64);
        for (let i = 0; i < ta.length; i++) {
            ta[i] = i * 3;
        }
        let tsum = 0;
        for (let i = 0; i < ta.length; i++) {
            if (i % 2 === 0) continue;
            if (i > 50) break;
            tsum += ta[i];
        }
        let sw = 0;
        for (let k = 0; k < 5; k++) {
            switch (k) {
                case 0: sw += 10; break;
                case 1: sw += 20; break;
                case 2: sw += 30; break;
                default: sw += 1;
            }
        }
        console.log("loops", dot, tsum, sw);
    "#;
    assert_diff("fast_loops", src, SourceKind::TypeScript);
}

#[test]
fn diff_hybrid_fallback_and_gc_disabled_baseline() {
    let src = r#"
        class Box {
            v: number;
            constructor(v: number) { this.v = v; }
            get(): number { return this.v * 2; }
        }
        function compute(n: number): number {
            let s = 0;
            for (let i = 1; i <= n; i++) s += i;
            return s;
        }
        const b = new Box(21);
        console.log("hybrid", b.get(), compute(100));
    "#;
    assert_diff("hybrid_fallback", src, SourceKind::TypeScript);

}

#[test]
fn diff_method_chain() {
    assert_diff("method_chain", r#"function source() { console.log(1); return [1,2,3]; }
console.log(source().filter(x=>x>1).map(x=>x*2).reduce((a,b)=>a+b,0));"#, SourceKind::JavaScript);
}

#[test]
fn diff_method_order() {
    assert_diff("method_order", r#"function source() { console.log(1); return { reduce: (cb, init) => cb(init, 4) }; }
function arg() { console.log(2); return 3; }
console.log(source().reduce((a,b)=>a+b,arg()));"#, SourceKind::JavaScript);
}

#[test]
fn diff_method_err() {
    assert_diff("method_err", r#"function source() { console.log(1); return [1,2]; }
source().map(x=>{console.log(x);throw 42;}).slice(0);"#, SourceKind::JavaScript);
}

#[test]
fn diff_fast_lookup() {
    assert_diff("fast_lookup", r#"function source() { console.log(1); let obj = {}; Object.defineProperty(obj, "reduce", {get: () => { console.log(2); return (f, a) => f(a, 5); }}); return obj; }
function init() { console.log(3); return 4; }
console.log(source().reduce((x,y)=>x+y, init()));"#, SourceKind::JavaScript);
}

#[test]
fn diff_fast_catch() {
    assert_diff("fast_catch", r#"try { [1,2].map(x=>{ throw x; }); } catch(e) { console.log(e); }
console.log([1,2].reduce((x,y)=>x+y,0));"#, SourceKind::JavaScript);
}

#[test]
fn diff_fast_strings() {
    assert_diff("fast_strings", r#"console.log(-2147483648 + "", "" + -0, 1.25 + "", 2147483648 + "", "😀".length, [1,2].length, ({length:42}).length);"#, SourceKind::JavaScript);
}

#[test]
fn diff_fast_dense() {
    assert_diff("fast_dense", r#"let a = [1,2,3]; let b = [2,3,4]; let k = 3;
for(let i=0;i<3;i++) a[i] = a[i] + k*b[i];
console.log(a[0],a[1],a[2]);"#, SourceKind::JavaScript);
}

#[test]
fn diff_fast_cache() {
    assert_diff("fast_cache", r#"function make(n) { return x => n+x; }
let f = make(8);
for (let i=0;i<20;i++) { let a = [f(i),make(i)(2)]; console.log(a[0],a[1]); }"#, SourceKind::JavaScript);
}

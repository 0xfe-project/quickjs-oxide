use std::path::PathBuf;
use std::process::ExitCode;

use tachyon_aot::{NativeBuildConfig, ParseGoal, SourceKind, compile_source_to_native};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!(
            "Usage: tachyon-aotc <input.js|ts> [-o <output>] [--release] [--no-gc] [--gc-stress=N] [--emit-c <path>] [--emit-js <path>]"
        );
        return ExitCode::from(2);
    }

    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut release = false;
    let mut gc_enabled = true;
    let mut gc_stress_interval = 0u32;
    let mut emit_c_path: Option<PathBuf> = None;
    let mut emit_js_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                i += 1;
                output = args.get(i).map(PathBuf::from);
            }
            "--release" => release = true,
            "--no-gc" => gc_enabled = false,
            "--emit-c" => {
                i += 1;
                emit_c_path = args.get(i).map(PathBuf::from);
            }
            "--emit-js" => {
                i += 1;
                emit_js_path = args.get(i).map(PathBuf::from);
            }
            s if s.starts_with("--gc-stress=") => {
                gc_stress_interval = s["---gc-stress=".len() - 1..].parse().unwrap_or(1);
            }
            s if !s.starts_with('-') && input.is_none() => {
                input = Some(PathBuf::from(s));
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(input_path) = input else {
        eprintln!("missing input file");
        return ExitCode::from(2);
    };
    let source = match std::fs::read_to_string(&input_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to read {}: {e}", input_path.display());
            return ExitCode::from(1);
        }
    };

    let filename = input_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("input.js")
        .to_owned();
    let source_kind = SourceKind::from_filename(&filename);

    if let Some(js_path) = emit_js_path {
        let js = if matches!(source_kind, SourceKind::TypeScript | SourceKind::Tsx) {
            match tachyon_frontend::lower(&filename, &source, source_kind, ParseGoal::Script) {
                Ok(r) => r.code,
                Err(e) => {
                    eprintln!("frontend lower failed: {e}");
                    return ExitCode::from(1);
                }
            }
        } else {
            source.clone()
        };
        if let Err(e) = std::fs::write(&js_path, js) {
            eprintln!("failed to write {}: {e}", js_path.display());
            return ExitCode::from(1);
        }
        if output.is_none() {
            return ExitCode::SUCCESS;
        }
    }

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf();
    let mut cfg = NativeBuildConfig::for_workspace(&workspace_root, release);
    cfg.gc_enabled = gc_enabled;
    cfg.gc_stress_interval = gc_stress_interval;
    cfg.keep_c_path = emit_c_path;

    let out_exe = output.unwrap_or_else(|| input_path.with_extension("out"));
    match compile_source_to_native(&filename, &source, source_kind, ParseGoal::Script, &out_exe, &cfg) {
        Ok(art) => {
            eprintln!(
                "Compiled {} -> {} (compiled={}, fallback={}, hybrid={})",
                input_path.display(),
                art.executable.display(),
                art.c_output.compiled_functions,
                art.c_output.fallback_functions,
                art.c_output.uses_hybrid_fallback
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Compilation failed: {e}");
            ExitCode::from(1)
        }
    }
}

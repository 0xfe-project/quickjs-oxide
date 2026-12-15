//! Native Linux compilation and static linking driver for Tachyon AOT.
//!
//! Invokes `/usr/bin/clang` (or `/usr/bin/cc`) with mandatory `-std=c11 -ffp-contract=off`
//! and statically links generated C11 code against `libtachyon_abi.a`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tachyon_frontend::{ParseGoal, SourceKind};

use crate::backend::compile_with_backend;
use crate::c_backend::{CBackend, CBackendConfig, CBackendOutput};
use crate::lower::lower_source;

/// Build configuration for compiling JS/TS source into a Linux native executable.
#[derive(Clone, Debug)]
pub struct NativeBuildConfig {
    /// Path to C compiler (`/usr/bin/clang` or `/usr/bin/cc`).
    pub cc: PathBuf,
    /// Directory containing `tachyon_abi_v1.h`.
    pub abi_include_dir: PathBuf,
    /// Path to `libtachyon_abi.a`.
    pub abi_static_lib: PathBuf,
    /// C optimization level (e.g. `"-O2"`, `"-O3"`, `"-O0"`).
    pub opt_level: String,
    /// Compile-time GC toggle (`TACHYON_GC_ENABLED`).
    pub gc_enabled: bool,
    /// Compile-time GC stress interval (`TACHYON_GC_STRESS_INTERVAL`).
    pub gc_stress_interval: u32,
    /// Optional path to keep the generated C file for inspection.
    pub keep_c_path: Option<PathBuf>,
}

impl NativeBuildConfig {
    /// Builds default configuration pointing at a quickjs-oxide workspace root.
    #[must_use]
    pub fn for_workspace(workspace_root: &Path, release: bool) -> Self {
        let cc = if Path::new("/usr/bin/clang").exists() {
            PathBuf::from("/usr/bin/clang")
        } else {
            PathBuf::from("/usr/bin/cc")
        };
        let profile = if release { "release" } else { "debug" };
        Self {
            cc,
            abi_include_dir: workspace_root.join("tachyon-abi/include"),
            abi_static_lib: workspace_root.join(format!("target/{profile}/libtachyon_abi.a")),
            opt_level: if release { "-O3".to_owned() } else { "-O2".to_owned() },
            gc_enabled: true,
            gc_stress_interval: 0,
            keep_c_path: None,
        }
    }
}

/// Result of compiling and linking a native executable.
#[derive(Clone, Debug)]
pub struct NativeBuildArtifact {
    pub executable: PathBuf,
    pub c_source_path: PathBuf,
    pub cflags: Vec<String>,
    pub c_output: CBackendOutput,
}

/// Error returned by the native build driver.
#[derive(Clone, Debug)]
pub struct NativeBuildError {
    pub message: String,
}

impl fmt::Display for NativeBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NativeBuildError {}

/// Compiles JS/TS source through OXC + Tachyon AOT IR + CBackend + clang/cc into a native executable.
pub fn compile_source_to_native(
    filename: &str,
    source: &str,
    source_kind: SourceKind,
    goal: ParseGoal,
    output_exe: &Path,
    config: &NativeBuildConfig,
) -> Result<NativeBuildArtifact, NativeBuildError> {
    // Prepare lowered plain JS source for hybrid interpreter fallback when needed.
    let fallback_js = if matches!(source_kind, SourceKind::TypeScript | SourceKind::Tsx) {
        tachyon_frontend::lower(filename, source, source_kind, goal)
            .map(|r| r.code)
            .map_err(|e| NativeBuildError {
                message: format!("frontend TS->JS lowering failed: {e}"),
            })?
    } else {
        source.to_owned()
    };

    let module = lower_source(filename, source, source_kind, goal).map_err(|e| NativeBuildError {
        message: format!("AOT IR lowering failed: {e}"),
    })?;

    let c_cfg = CBackendConfig {
        emit_main: true,
        fallback_js_source: Some(fallback_js),
        gc_enabled: config.gc_enabled,
        gc_stress_interval: config.gc_stress_interval,
    };
    let c_output = compile_with_backend(&module, &CBackend::new(c_cfg)).map_err(|e| {
        NativeBuildError {
            message: format!("CBackend emission failed: {e}"),
        }
    })?;

    let c_source_path = config
        .keep_c_path
        .clone()
        .unwrap_or_else(|| output_exe.with_extension("c"));
    if let Some(parent) = c_source_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Some(parent) = output_exe.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&c_source_path, &c_output.source).map_err(|e| NativeBuildError {
        message: format!("failed to write {}: {e}", c_source_path.display()),
    })?;

    if !config.abi_static_lib.exists() {
        return Err(NativeBuildError {
            message: format!(
                "static ABI library not found at {} (run cargo build -p tachyon-abi)",
                config.abi_static_lib.display()
            ),
        });
    }

    let mut cflags = c_output.required_cflags.clone();
    // Always enforce -ffp-contract=off regardless of caller overrides.
    if !cflags.iter().any(|f| f == "-ffp-contract=off") {
        cflags.push("-ffp-contract=off".to_owned());
    }
    cflags.push(config.opt_level.clone());
    cflags.push("-Wall".to_owned());
    cflags.push("-Wno-unused-function".to_owned());
    cflags.push("-Wno-unused-label".to_owned());
    cflags.push(format!("-I{}", config.abi_include_dir.display()));

    let mut cmd = Command::new(&config.cc);
    cmd.args(&cflags)
        .arg(&c_source_path)
        .arg(&config.abi_static_lib)
        .args(["-lm", "-lpthread", "-ldl", "-o"])
        .arg(output_exe);

    let out = cmd.output().map_err(|e| NativeBuildError {
        message: format!("failed to invoke C compiler {}: {e}", config.cc.display()),
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(NativeBuildError {
            message: format!(
                "C compilation/linking failed (status {:?}):
{stderr}",
                out.status.code()
            ),
        });
    }

    Ok(NativeBuildArtifact {
        executable: output_exe.to_path_buf(),
        c_source_path,
        cflags,
        c_output,
    })
}

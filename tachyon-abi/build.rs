use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=csrc/aot_kernels.c");
    println!("cargo:rerun-if-changed=include/tachyon_abi_v1.h");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let src = manifest_dir.join("csrc/aot_kernels.c");
    let obj = out_dir.join("aot_kernels.o");

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let status = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-ffp-contract=off",
            "-O2",
            "-c",
        ])
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("failed to invoke C compiler for csrc/aot_kernels.c");
    assert!(status.success(), "C compilation of csrc/aot_kernels.c failed");

    // Link the test C kernels ONLY into test binaries, never into libtachyon_abi.a.
    println!("cargo:rustc-link-arg-tests={}", obj.display());
}

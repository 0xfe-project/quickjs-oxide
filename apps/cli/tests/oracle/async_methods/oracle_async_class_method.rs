use crate::runtime_completion_oracle::run;

#[test]
fn public_async_generator_class_method_smoke_is_admitted() {
    let source = r#"
class C {
    async *method() { yield 42; }
}
new C().method().next().then(function (result) {
    print(result.value);
});
"#;

    let oracle = std::env::var_os("REFERENCE_ORACLE");
    if oracle.is_none() {
        eprintln!(
            "SKIP public async-generator class method smoke oracle check: \
             set REFERENCE_ORACLE to pinned upstream qjs"
        );
    }
    let tachyon = run(env!("CARGO_BIN_EXE_tachyon").as_ref(), source);
    assert!(
        tachyon.status.success(),
        "tachyon rejected the public async-generator class method: {}",
        String::from_utf8_lossy(&tachyon.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&tachyon.stdout), "42\n");

    if let Some(oracle) = &oracle {
        let reference = run(oracle, source);
        assert!(
            reference.status.success(),
            "pinned QuickJS rejected the recorded async-generator frontier: {}",
            String::from_utf8_lossy(&reference.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&reference.stdout), "42\n");
    }
}

use crate::runtime_completion_oracle::run;

#[test]
fn async_generator_object_method_smoke_uses_the_independent_driver() {
    const SOURCE: &str = r#"
var object = {
    async *method() {
        yield 42;
    }
};
object.method().next().then(function (result) {
    print(result.value);
});
"#;

    let tachyon = run(env!("CARGO_BIN_EXE_tachyon").as_ref(), SOURCE);
    assert!(
        tachyon.status.success(),
        "tachyon rejected the async-generator object method smoke: {}",
        String::from_utf8_lossy(&tachyon.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&tachyon.stdout), "42\n");

    let oracle = require_pinned_reference_oracle!("async-generator object-method smoke oracle check");
    let reference = run(&oracle, SOURCE);
    assert!(
        reference.status.success(),
        "pinned QuickJS rejected the async-generator object-method smoke: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    assert_eq!(reference.stdout, tachyon.stdout);
}

#![cfg(feature = "tachyon-frontend")]

use quickjs_oxide::engine::api::core::{EvalOptions, Runtime, RuntimeError, Value};

fn eval(source: &str, filename: &str) -> Value {
    let runtime = Runtime::new();
    let context = runtime.new_context().unwrap();
    context
        .eval_with_options(source, &EvalOptions::new(filename))
        .unwrap_or_else(|error| panic!("{filename}: {error}"))
}

#[test]
fn direct_oxc_stack_ir_executes_closures_generators_and_loops() {
    let source = r#"
        function outer(x) {
            let captured = x;
            return function inner(y) { return captured += y; };
        }
        const add = outer(40);
        const generated = (function* () { yield 1; yield 2; })();
        let total = 0;
        for (let i = 0; i < 3; ++i) {
            if (i === 1) { continue; }
            total += i;
        }
        [add(2), generated.next().value, total].join(",")
    "#;
    let Value::String(text) = eval(source, "direct.js") else {
        panic!("expected result string");
    };
    assert_eq!(text.to_utf8_lossy(), "42,1,2");
}

#[test]
fn source_preserving_javascript_matches_interpreter_semantics() {
    let source = r#"
        (function () {
            function outer(x) {
                let captured = x;
                return function inner(y) { return captured += y; };
            }
            const add = outer(40);
            const generated = (function* () { yield 1; yield 2; })();
            const first = generated.next().value;
            class Box { #value = 38; get() { return this.#value; } }
            return [add(2), first, new Box().get()].join(",");
        })()
    "#;
    let Value::String(text) = eval(source, "differential.js") else {
        panic!("expected result string");
    };
    assert_eq!(text.to_utf8_lossy(), "42,1,38");
}

#[test]
fn function_to_string_keeps_the_original_javascript_bytes() {
    let source = "function f( a ){return a+1}\n; f.toString()";
    let Value::String(text) = eval(source, "source.js") else {
        panic!("expected source string");
    };
    assert_eq!(text.to_utf8_lossy(), "function f( a ){return a+1}");
}

#[test]
fn typescript_enum_namespace_and_parameter_properties_execute() {
    let source = r#"
        enum Answer { No = 39, Yes = 42 }
        namespace MathBox { export const add = (a: number, b: number) => a + b; }
        class Box { constructor(public value: number) {} }
        MathBox.add(Answer.Yes, new Box(1).value) - 1
    "#;
    assert!(matches!(eval(source, "runtime.ts"), Value::Int(42)));
}

#[test]
fn jsx_and_tsx_lower_to_the_classic_factory() {
    let source = r#"
        function h(tag: string, props: any, ...children: any[]) {
            return [tag, props && props.id, children.join(",")];
        }
        const Fragment = "fragment";
        try {
            const value: any = <div id="ok">a<span>b</span></div>;
            value.join(":")
        } catch (e) {
            "ERR:" + String(e)
        }
    "#;
    let Value::String(text) = eval(source, "runtime.tsx") else {
        panic!("expected JSX result string");
    };
    assert_eq!(text.to_utf8_lossy(), "div:ok:a,span,,b");
}

#[test]
fn quickjs_syntax_diagnostics_stay_authoritative_for_javascript() {
    let runtime = Runtime::new();
    let context = runtime.new_context().unwrap();
    let error = context.eval("let = ;").unwrap_err();
    assert!(matches!(error, RuntimeError::Exception(_)));
}

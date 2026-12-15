use tachyon_aot::{
    AotBackend, AotModule, BinOp, CompileError, ConvertOp, Expr, ExprKind, FX, FallbackReason,
    FunctionLowering, LocalId, ParseGoal, SafepointId, SafepointRootPlan, SourceKind, Stmt,
    StmtKind, TextDumpBackend, TypedArrayKind, UnOp, ValType, compile_with_backend, lower_source,
};

#[test]
fn ir_build_time_constant_folding() {
    assert_eq!(
        Expr::binary(BinOp::Add, ValType::I32, Expr::const_i32(10), Expr::const_i32(32)),
        Expr::const_i32(42)
    );
    assert_eq!(
        Expr::binary(
            BinOp::BitXor,
            ValType::I32,
            Expr::const_i32(0b1100),
            Expr::const_i32(0b1010),
        ),
        Expr::const_i32(0b0110)
    );
    assert_eq!(
        Expr::binary(BinOp::Shl, ValType::I32, Expr::const_i32(1), Expr::const_i32(5)),
        Expr::const_i32(32)
    );
    assert_eq!(
        Expr::binary(BinOp::Lt, ValType::I32, Expr::const_i32(3), Expr::const_i32(7)),
        Expr::const_i32(1)
    );

    // i32 div-by-zero must NOT fold
    let div0 = Expr::binary(BinOp::Div, ValType::I32, Expr::const_i32(1), Expr::const_i32(0));
    assert!(matches!(div0.kind, ExprKind::Binary { op: BinOp::Div, .. }));

    assert_eq!(
        Expr::binary(BinOp::Mul, ValType::F64, Expr::const_f64(2.5), Expr::const_f64(4.0)),
        Expr::const_f64(10.0)
    );
    assert_eq!(
        Expr::unary(UnOp::Sqrt, ValType::F64, Expr::const_f64(9.0)),
        Expr::const_f64(3.0)
    );
    assert_eq!(
        Expr::unary(UnOp::Not, ValType::I32, Expr::const_i32(0)),
        Expr::const_i32(1)
    );

    assert_eq!(
        Expr::convert(ConvertOp::I32ToF64, Expr::const_i32(7)),
        Expr::const_f64(7.0)
    );
    let loc = Expr::local(LocalId(0), ValType::I32);
    let roundtrip =
        Expr::convert(ConvertOp::UnboxI32, Expr::convert(ConvertOp::BoxI32, loc.clone()));
    assert_eq!(roundtrip, loc);

    let folded_sel = Expr::select(Expr::const_bool(true), Expr::const_i32(1), Expr::const_i32(2));
    assert_eq!(folded_sel, Expr::const_i32(1));
    let effectful_else = Expr::global_get(tachyon_aot::StringId(0));
    let kept_sel = Expr::select(Expr::const_bool(true), Expr::const_i32(1), effectful_else);
    assert!(matches!(kept_sel.kind, ExprKind::Select { .. }));
}

#[test]
fn effects_bitmask_propagation() {
    let mut m = AotModule::new();
    let g = m.intern_string("g");
    let read_g = Expr::global_get(g);
    assert_eq!(read_g.fx, FX::READ_GLOBAL);
    assert!(!read_g.fx.may_gc());

    let assign = Stmt::assign_local(LocalId(0), read_g);
    assert!(assign.fx.contains(FX::WRITE_LOCAL));
    assert!(assign.fx.contains(FX::READ_GLOBAL));
    assert!(!assign.fx.may_gc());

    let shape = m.intern_shape(vec![g]);
    let obj = Expr::new_obj(shape, vec![Expr::const_null()]);
    assert!(obj.fx.contains(FX::CALL));
    assert!(obj.fx.contains(FX::WRITE_MEM));
    assert!(obj.fx.may_gc());

    let ta_get = Expr::elem_get(
        Expr::local(LocalId(0), ValType::JsVal),
        Expr::const_i32(0),
        Some(TypedArrayKind::Int32),
    );
    assert_eq!(ta_get.ty, ValType::I32);
    assert_eq!(ta_get.fx, FX::READ_MEM);
    assert!(!ta_get.fx.may_gc());

    let generic_get = Expr::elem_get(
        Expr::local(LocalId(0), ValType::JsVal),
        Expr::const_i32(0),
        None,
    );
    assert_eq!(generic_get.ty, ValType::JsVal);
    assert!(generic_get.fx.contains(FX::READ_MEM | FX::CALL));
}

#[test]
fn new_obj_keys_synthesis_and_shape_dedup() {
    let src = r#"
        function makePoint(x, y) {
            const p1 = { x: x, y: y, tag: "pt" };
            const p2 = { x: 1, y: 2, tag: "origin" };
            return p1;
        }
    "#;
    let module = lower_source("point.js", src, SourceKind::JavaScript, ParseGoal::Script)
        .expect("lower_source failed");
    module.validate().expect("module validation failed");

    assert_eq!(module.shapes.len(), 1);
    let keys: Vec<&str> = module.shapes[0]
        .keys
        .iter()
        .map(|sid| module.strings[sid.0 as usize].as_str())
        .collect();
    assert_eq!(keys, vec!["x", "y", "tag"]);

    let make_pt = module
        .functions
        .iter()
        .find(|f| f.name.as_deref() == Some("makePoint"))
        .expect("makePoint function missing");
    let FunctionLowering::Compiled { body, .. } = &make_pt.lowering else {
        panic!("expected makePoint to compile");
    };
    let new_obj_count = body
        .iter()
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StmtKind::AssignLocal {
                    value: Expr {
                        kind: ExprKind::NewObj { shape, values, .. },
                        ..
                    },
                    ..
                } if shape.0 == 0 && values.len() == 3
            )
        })
        .count();
    assert_eq!(new_obj_count, 2, "expected 2 synthesized NewObj(keys) nodes");
}

#[test]
fn safepoint_rooting_analysis_tracks_live_jsvals_only() {
    let src = r#"
        function foo(a: number) {
            let liveObj = { x: 1 };
            let deadObj = { y: 2 };
            let num = 10;
            let second = { z: num + 5 };
            return liveObj;
        }
    "#;
    let module = lower_source("rooting.ts", src, SourceKind::TypeScript, ParseGoal::Script)
        .expect("lower_source failed");
    module.validate().expect("module validation failed");

    let foo = module
        .functions
        .iter()
        .find(|f| f.name.as_deref() == Some("foo"))
        .expect("foo missing");
    let live_obj_id = foo.locals.iter().find(|l| l.name == "liveObj").unwrap().id;
    let dead_obj_id = foo.locals.iter().find(|l| l.name == "deadObj").unwrap().id;
    let num_id = foo.locals.iter().find(|l| l.name == "num").unwrap().id;
    assert_eq!(foo.local(num_id).unwrap().ty, ValType::I32);

    let FunctionLowering::Compiled { safepoints, .. } = &foo.lowering else {
        panic!("foo should compile");
    };
    assert_eq!(safepoints.len(), 3);
    assert!(safepoints[1].live_jsvals.contains(&live_obj_id));
    assert!(safepoints[1].root_mark_required);
    assert!(safepoints[2].live_jsvals.contains(&live_obj_id));
    assert!(!safepoints[2].live_jsvals.contains(&dead_obj_id));
    for sp in safepoints {
        assert!(!sp.live_jsvals.contains(&num_id));
    }
}

#[test]
fn safepoint_rooting_across_loops_and_try_catch() {
    let src = r#"
        function loopAndTry(x) {
            let acc = { v: 0 };
            for (let i = 0; i < 3; i++) {
                let tmp = { step: i };
                acc.v = i;
            }
            try {
                let risky = { k: 1 };
                return risky;
            } catch (e) {
                return acc;
            }
        }
    "#;
    let module = lower_source("loop_try.js", src, SourceKind::JavaScript, ParseGoal::Script)
        .expect("lower_source failed");
    module.validate().expect("validation failed");

    let f = module
        .functions
        .iter()
        .find(|f| f.name.as_deref() == Some("loopAndTry"))
        .unwrap();
    let acc_id = f.locals.iter().find(|l| l.name == "acc").unwrap().id;
    let FunctionLowering::Compiled { safepoints, .. } = &f.lowering else {
        panic!("loopAndTry should compile");
    };
    assert!(safepoints.len() >= 3);
    assert!(
        safepoints.iter().skip(1).any(|sp| sp.live_jsvals.contains(&acc_id)),
        "acc must be rooted across loop and try safepoints"
    );
}

#[test]
fn control_flow_closures_typed_arrays_and_const_folding() {
    let src = r#"
        function compute(n: number): number {
            const factor = 2 + 3;
            let buf = new Int32Array(n);
            let sum = 0;
            for (let i = 0; i < buf.length; i++) {
                buf[i] = i * factor;
                switch (i) {
                    case 0:
                        sum += 1;
                        break;
                    default:
                        sum += buf[i];
                }
            }
            const adder = (k: number) => sum + k;
            return adder(1);
        }
    "#;
    let module = lower_source("compute.ts", src, SourceKind::TypeScript, ParseGoal::Script)
        .expect("lower_source failed");
    module.validate().expect("validation failed");

    let compute = module
        .functions
        .iter()
        .find(|f| f.name.as_deref() == Some("compute"))
        .unwrap();
    assert!(compute.is_compiled());
    let closure_fn = module
        .functions
        .iter()
        .find(|f| f.name.is_none())
        .expect("arrow function missing");
    assert!(closure_fn.is_compiled());
    assert_eq!(closure_fn.upvalues.len(), 1);
    assert_eq!(closure_fn.upvalues[0].name, "sum");
}

#[test]
fn unsupported_features_mark_fallback_without_breaking_siblings() {
    let src = r#"
        function okAdd(a, b) {
            return a + b;
        }
        async function asyncFn() {
            return 1;
        }
        function* genFn() {
            yield 1;
        }
        function evalFn(code) {
            return eval(code);
        }
        function withFn(o) {
            with (o) { return x; }
        }
    "#;
    let module = lower_source("mixed.js", src, SourceKind::JavaScript, ParseGoal::Script)
        .expect("lower_source failed");
    module.validate().expect("validation failed");

    let find = |name: &str| {
        module
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some(name))
            .unwrap()
    };
    assert!(find("okAdd").is_compiled());
    assert_eq!(find("asyncFn").fallback_reason(), Some(&FallbackReason::AsyncFunction));
    assert_eq!(find("genFn").fallback_reason(), Some(&FallbackReason::GeneratorFunction));
    assert_eq!(find("evalFn").fallback_reason(), Some(&FallbackReason::DirectEval));
    assert_eq!(find("withFn").fallback_reason(), Some(&FallbackReason::WithStatement));
}

struct MockCountBackend;

#[derive(Debug, Eq, PartialEq)]
struct ModuleStats {
    compiled_fns: usize,
    fallback_fns: usize,
    shapes: usize,
    total_safepoints: usize,
}

impl AotBackend for MockCountBackend {
    type Output = ModuleStats;
    type Error = String;

    fn name(&self) -> &'static str {
        "mock-count"
    }

    fn emit(&self, module: &AotModule) -> Result<Self::Output, Self::Error> {
        let mut compiled_fns = 0;
        let mut fallback_fns = 0;
        let mut total_safepoints = 0;
        for f in &module.functions {
            match &f.lowering {
                FunctionLowering::Compiled { safepoints, .. } => {
                    compiled_fns += 1;
                    total_safepoints += safepoints.len();
                }
                FunctionLowering::Fallback { .. } => fallback_fns += 1,
            }
        }
        Ok(ModuleStats {
            compiled_fns,
            fallback_fns,
            shapes: module.shapes.len(),
            total_safepoints,
        })
    }
}

#[test]
fn aot_backend_trait_end_to_end_and_validation() {
    let src = r#"
        function build(v) {
            let a = { k: v };
            let b = { m: 1 };
            return a;
        }
        async function later() { return 0; }
    "#;
    let module = lower_source("e2e.js", src, SourceKind::JavaScript, ParseGoal::Script)
        .expect("lower_source failed");

    let dump = compile_with_backend(&module, &TextDumpBackend).expect("text dump failed");
    assert!(dump.contains("fn1 build"));
    assert!(dump.contains("NewObj(shape0"));
    assert!(dump.contains("safepoint sp1: roots=[l1]"));
    assert!(dump.contains("FALLBACK: async function falls back to interpreter"));

    let stats = compile_with_backend(&module, &MockCountBackend).expect("mock backend failed");
    assert_eq!(stats.compiled_fns, 2);
    assert_eq!(stats.fallback_fns, 1);
    assert_eq!(stats.shapes, 2);
    assert_eq!(stats.total_safepoints, 2);

    let mut broken = lower_source(
        "bad.ts",
        "function f() { let x = 1; return x; }",
        SourceKind::TypeScript,
        ParseGoal::Script,
    )
    .unwrap();
    let f = broken.functions.iter_mut().find(|f| f.name.as_deref() == Some("f")).unwrap();
    let x_id = f.locals.iter().find(|l| l.name == "x").unwrap().id;
    if let FunctionLowering::Compiled { safepoints, .. } = &mut f.lowering {
        safepoints.push(SafepointRootPlan {
            id: SafepointId(0),
            live_jsvals: vec![x_id],
            root_mark_required: true,
        });
    }
    assert!(matches!(
        compile_with_backend(&broken, &TextDumpBackend),
        Err(CompileError::Validation(_))
    ));
}

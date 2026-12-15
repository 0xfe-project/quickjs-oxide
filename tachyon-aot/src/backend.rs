//! Target-agnostic `AotBackend` trait and a deterministic `TextDumpBackend`.
//!
//! Neither `AotBackend` nor `AotModule` exposes any C-specific types or syntax,
//! keeping the boundary clean for both the C backend and future `njvm-ir` backend.

use std::fmt::{self, Write};

use crate::ir::{ConstLit, Expr, ExprKind, PropKey, Stmt, StmtKind};
use crate::module::{AotFunction, AotModule, FunctionLowering, ValidationError};

/// Target-independent code generation backend.
pub trait AotBackend {
    type Output;
    type Error: fmt::Display;

    /// Human-readable backend name (e.g. `"c"`, `"njvm-ir"`, `"text-dump"`).
    fn name(&self) -> &'static str;

    /// Emit target artifact from a validated `AotModule`.
    fn emit(&self, module: &AotModule) -> Result<Self::Output, Self::Error>;
}

/// Error returned by `compile_with_backend`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompileError<E> {
    Validation(ValidationError),
    Backend(E),
}

impl<E: fmt::Display> fmt::Display for CompileError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(e) => write!(f, "IR validation failed: {e}"),
            Self::Backend(e) => write!(f, "backend emission failed: {e}"),
        }
    }
}

impl<E: fmt::Display + fmt::Debug> std::error::Error for CompileError<E> {}

/// Validate `module` and emit output through `backend`.
pub fn compile_with_backend<B: AotBackend>(
    module: &AotModule,
    backend: &B,
) -> Result<B::Output, CompileError<B::Error>> {
    module.validate().map_err(CompileError::Validation)?;
    backend.emit(module).map_err(CompileError::Backend)
}

/// Minimal deterministic dump backend for inspection and end-to-end `AotBackend` tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct TextDumpBackend;

impl AotBackend for TextDumpBackend {
    type Output = String;
    type Error = fmt::Error;

    fn name(&self) -> &'static str {
        "text-dump"
    }

    fn emit(&self, module: &AotModule) -> Result<Self::Output, Self::Error> {
        let mut out = String::new();
        writeln!(out, "module {{")?;
        if let Some(entry) = module.entry_function {
            writeln!(out, "  entry: fn{}", entry.0)?;
        }
        if !module.strings.is_empty() {
            writeln!(out, "  strings:")?;
            for (i, s) in module.strings.iter().enumerate() {
                writeln!(out, "    s{i} = {s:?}")?;
            }
        }
        if !module.shapes.is_empty() {
            writeln!(out, "  shapes:")?;
            for shape in &module.shapes {
                let keys: Vec<String> = shape
                    .keys
                    .iter()
                    .map(|k| format!("s{}({:?})", k.0, module.strings[k.0 as usize]))
                    .collect();
                writeln!(out, "    shape{} = [{}]", shape.id.0, keys.join(", "))?;
            }
        }
        writeln!(out, "  abi_symbols: {}", module.abi_symbols.len())?;
        for func in &module.functions {
            dump_function(&mut out, module, func)?;
        }
        writeln!(out, "}}")?;
        Ok(out)
    }
}

fn dump_function(out: &mut String, module: &AotModule, func: &AotFunction) -> fmt::Result {
    let name = func.name.as_deref().unwrap_or("<anon>");
    let params: Vec<String> = func
        .params
        .iter()
        .map(|p| {
            let decl = &func.locals[p.0 as usize];
            format!("l{}({}): {}", decl.id.0, decl.name, decl.ty)
        })
        .collect();
    writeln!(
        out,
        "  fn{} {}({}) -> {} {{",
        func.id.0,
        name,
        params.join(", "),
        func.return_type
    )?;
    for loc in &func.locals {
        if !loc.is_param {
            writeln!(out, "    local l{}({}): {}", loc.id.0, loc.name, loc.ty)?;
        }
    }
    for uv in &func.upvalues {
        writeln!(out, "    upvalue u{}({}): {}", uv.slot, uv.name, uv.ty)?;
    }
    match &func.lowering {
        FunctionLowering::Fallback { reason } => {
            writeln!(out, "    FALLBACK: {reason}")?;
        }
        FunctionLowering::Compiled { body, safepoints } => {
            for sp in safepoints {
                let roots: Vec<String> =
                    sp.live_jsvals.iter().map(|l| format!("l{}", l.0)).collect();
                writeln!(
                    out,
                    "    safepoint sp{}: roots=[{}]",
                    sp.id.0,
                    roots.join(", ")
                )?;
            }
            for stmt in body {
                dump_stmt(out, module, stmt, 4)?;
            }
        }
    }
    writeln!(out, "  }}")
}

fn dump_stmt(out: &mut String, module: &AotModule, stmt: &Stmt, indent: usize) -> fmt::Result {
    let pad = " ".repeat(indent);
    match &stmt.kind {
        StmtKind::Expr(e) => {
            writeln!(out, "{pad}expr [fx={}] {}", stmt.fx, fmt_expr(module, e))
        }
        StmtKind::AssignLocal { local, value } => {
            writeln!(out, "{pad}l{} = {} [fx={}]", local.0, fmt_expr(module, value), stmt.fx)
        }
        StmtKind::AssignGlobal { name, value, safepoint } => {
            writeln!(
                out,
                "{pad}global[s{}] = {} [sp={:?} fx={}]",
                name.0,
                fmt_expr(module, value),
                safepoint.map(|s| s.0),
                stmt.fx
            )
        }
        StmtKind::AssignUpvalue { slot, value } => {
            writeln!(out, "{pad}u{slot} = {} [fx={}]", fmt_expr(module, value), stmt.fx)
        }
        StmtKind::PropSet { object, key, value, safepoint } => {
            writeln!(
                out,
                "{pad}prop_set({}, {}, {}) [sp={:?} fx={}]",
                fmt_expr(module, object),
                fmt_key(module, key),
                fmt_expr(module, value),
                safepoint.map(|s| s.0),
                stmt.fx
            )
        }
        StmtKind::ElemSet { container, index, value, typed, safepoint } => {
            writeln!(
                out,
                "{pad}elem_set({}, {}, {}, typed={:?}) [sp={:?} fx={}]",
                fmt_expr(module, container),
                fmt_expr(module, index),
                fmt_expr(module, value),
                typed,
                safepoint.map(|s| s.0),
                stmt.fx
            )
        }
        StmtKind::Block { label, body } => {
            writeln!(out, "{pad}block {:?} {{", label.map(|l| l.0))?;
            for s in body {
                dump_stmt(out, module, s, indent + 2)?;
            }
            writeln!(out, "{pad}}}")
        }
        StmtKind::If { cond, then_body, else_body } => {
            writeln!(out, "{pad}if {} {{", fmt_expr(module, cond))?;
            for s in then_body {
                dump_stmt(out, module, s, indent + 2)?;
            }
            if let Some(eb) = else_body {
                writeln!(out, "{pad}}} else {{")?;
                for s in eb {
                    dump_stmt(out, module, s, indent + 2)?;
                }
            }
            writeln!(out, "{pad}}}")
        }
        StmtKind::Loop { label, cond, update, body } => {
            writeln!(
                out,
                "{pad}loop {:?} (cond={}) {{",
                label.map(|l| l.0),
                cond.as_ref().map_or_else(|| "true".to_owned(), |c| fmt_expr(module, c))
            )?;
            for s in body {
                dump_stmt(out, module, s, indent + 2)?;
            }
            if let Some(u) = update {
                writeln!(out, "{pad}  update:")?;
                for s in u {
                    dump_stmt(out, module, s, indent + 4)?;
                }
            }
            writeln!(out, "{pad}}}")
        }
        StmtKind::Switch { label, subject, cases, default_body } => {
            writeln!(out, "{pad}switch {:?} {} {{", label.map(|l| l.0), fmt_expr(module, subject))?;
            for c in cases {
                writeln!(out, "{pad}  case {} {{", fmt_expr(module, &c.test))?;
                for s in &c.body {
                    dump_stmt(out, module, s, indent + 4)?;
                }
                writeln!(out, "{pad}  }}")?;
            }
            if let Some(def) = default_body {
                writeln!(out, "{pad}  default {{")?;
                for s in def {
                    dump_stmt(out, module, s, indent + 4)?;
                }
                writeln!(out, "{pad}  }}")?;
            }
            writeln!(out, "{pad}}}")
        }
        StmtKind::Break { label } => writeln!(out, "{pad}break {:?}", label.map(|l| l.0)),
        StmtKind::Continue { label } => writeln!(out, "{pad}continue {:?}", label.map(|l| l.0)),
        StmtKind::Return { value } => {
            writeln!(
                out,
                "{pad}return {}",
                value.as_ref().map_or_else(|| "void".to_owned(), |v| fmt_expr(module, v))
            )
        }
        StmtKind::Try { try_body, catch_local, catch_body, finally_body } => {
            writeln!(out, "{pad}try {{")?;
            for s in try_body {
                dump_stmt(out, module, s, indent + 2)?;
            }
            if let Some(cb) = catch_body {
                writeln!(out, "{pad}}} catch {:?} {{", catch_local.map(|l| l.0))?;
                for s in cb {
                    dump_stmt(out, module, s, indent + 2)?;
                }
            }
            if let Some(fb) = finally_body {
                writeln!(out, "{pad}}} finally {{")?;
                for s in fb {
                    dump_stmt(out, module, s, indent + 2)?;
                }
            }
            writeln!(out, "{pad}}}")
        }
        StmtKind::Throw { value, safepoint } => {
            writeln!(
                out,
                "{pad}throw {} [sp={:?}]",
                fmt_expr(module, value),
                safepoint.map(|s| s.0)
            )
        }
    }
}

fn fmt_key(module: &AotModule, key: &PropKey) -> String {
    match key {
        PropKey::Named(id) => format!(".{}", module.strings[id.0 as usize]),
        PropKey::Computed(e) => format!("[{}]", fmt_expr(module, e)),
    }
}

fn fmt_expr(module: &AotModule, expr: &Expr) -> String {
    let core = match &expr.kind {
        ExprKind::Const(ConstLit::I32(v)) => format!("{v}i32"),
        ExprKind::Const(ConstLit::U32(v)) => format!("{v}u32"),
        ExprKind::Const(ConstLit::F64(v)) => format!("{v}f64"),
        ExprKind::Const(ConstLit::Bool(v)) => format!("{v}"),
        ExprKind::Const(ConstLit::Null) => "null".to_owned(),
        ExprKind::Const(ConstLit::Undefined) => "undefined".to_owned(),
        ExprKind::Const(ConstLit::String(id)) => format!("s{}", id.0),
        ExprKind::Local(id) => format!("l{}", id.0),
        ExprKind::GlobalGet { name } => format!("global[s{}]", name.0),
        ExprKind::UpvalueGet { slot } => format!("u{slot}"),
        ExprKind::This => "this".to_owned(),
        ExprKind::Binary { op, lhs, rhs, safepoint } => format!(
            "({op:?} {} {} sp={:?})",
            fmt_expr(module, lhs),
            fmt_expr(module, rhs),
            safepoint.map(|s| s.0)
        ),
        ExprKind::Unary { op, arg, safepoint } => {
            format!("({op:?} {} sp={:?})", fmt_expr(module, arg), safepoint.map(|s| s.0))
        }
        ExprKind::Convert { op, arg } => format!("({op:?} {})", fmt_expr(module, arg)),
        ExprKind::Select { cond, then_expr, else_expr } => format!(
            "(select {} ? {} : {})",
            fmt_expr(module, cond),
            fmt_expr(module, then_expr),
            fmt_expr(module, else_expr)
        ),
        ExprKind::NewObj { shape, values, safepoint } => {
            let vals: Vec<String> = values.iter().map(|v| fmt_expr(module, v)).collect();
            format!(
                "NewObj(shape{}, [{}], sp={:?})",
                shape.0,
                vals.join(", "),
                safepoint.map(|s| s.0)
            )
        }
        ExprKind::NewArray { elements, safepoint } => {
            let elems: Vec<String> = elements.iter().map(|e| fmt_expr(module, e)).collect();
            format!("NewArray([{}], sp={:?})", elems.join(", "), safepoint.map(|s| s.0))
        }
        ExprKind::NewTypedArray { kind, arg, safepoint } => {
            format!(
                "NewTypedArray({kind:?}, {}, sp={:?})",
                fmt_expr(module, arg),
                safepoint.map(|s| s.0)
            )
        }
        ExprKind::PropGet { object, key, safepoint } => format!(
            "PropGet({}, {}, sp={:?})",
            fmt_expr(module, object),
            fmt_key(module, key),
            safepoint.map(|s| s.0)
        ),
        ExprKind::ElemGet { container, index, typed, safepoint } => format!(
            "ElemGet({}, {}, typed={typed:?}, sp={:?})",
            fmt_expr(module, container),
            fmt_expr(module, index),
            safepoint.map(|s| s.0)
        ),
        ExprKind::LenGet { container } => format!("LenGet({})", fmt_expr(module, container)),
        ExprKind::CallDirect { func, args, safepoint } => {
            let a: Vec<String> = args.iter().map(|x| fmt_expr(module, x)).collect();
            format!(
                "CallDirect(fn{}, [{}], sp={:?})",
                func.0,
                a.join(", "),
                safepoint.map(|s| s.0)
            )
        }
        ExprKind::CallDynamic { callee, this_arg, args, is_new, safepoint } => {
            let a: Vec<String> = args.iter().map(|x| fmt_expr(module, x)).collect();
            format!(
                "CallDynamic({}, this={}, [{}], new={is_new}, sp={:?})",
                fmt_expr(module, callee),
                this_arg.as_ref().map_or_else(|| "none".to_owned(), |t| fmt_expr(module, t)),
                a.join(", "),
                safepoint.map(|s| s.0)
            )
        }
        ExprKind::CallAbi { symbol, args, safepoint } => {
            let a: Vec<String> = args.iter().map(|x| fmt_expr(module, x)).collect();
            format!(
                "CallAbi({}, [{}], sp={:?})",
                module.abi_symbols[symbol.0 as usize].name,
                a.join(", "),
                safepoint.map(|s| s.0)
            )
        }
        ExprKind::MakeClosure { func, captures, safepoint } => {
            let c: Vec<String> = captures.iter().map(|x| fmt_expr(module, x)).collect();
            format!(
                "MakeClosure(fn{}, [{}], sp={:?})",
                func.0,
                c.join(", "),
                safepoint.map(|s| s.0)
            )
        }
    };
    format!("{core}:{}[{}]", expr.ty, expr.fx)
}

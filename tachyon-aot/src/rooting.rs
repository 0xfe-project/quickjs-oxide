//! Target-independent safepoint `RootStack` liveness analysis.
//!
//! Walks each compiled function's structured IR, assigns a sequential `SafepointId`
//! to every operation that may allocate or trigger GC, and computes the exact set
//! of `ValType::JsVal` locals live across each safepoint. Backends use the resulting
//! `SafepointRootPlan` to emit `tachyon_root_mark` / `tachyon_root_push` /
//! `tachyon_root_truncate` pairs without re-running dataflow analysis.

use std::collections::BTreeSet;

use crate::ir::{Expr, ExprKind, LocalId, PropKey, SafepointId, Stmt, StmtKind};
use crate::module::{AotFunction, AotModule, FunctionLowering, SafepointRootPlan};

/// Run safepoint rooting analysis on all compiled functions in `module`.
pub fn analyze_module(module: &mut AotModule) {
    let abi_may_gc: Vec<bool> = module.abi_symbols.iter().map(|s| s.fx.may_gc()).collect();
    for func in &mut module.functions {
        analyze_function(func, &abi_may_gc);
    }
}

/// Run safepoint rooting analysis on a single `AotFunction`.
pub fn analyze_function(func: &mut AotFunction, abi_may_gc: &[bool]) {
    let locals_jsval: Vec<bool> = func.locals.iter().map(|l| l.ty.needs_gc_root()).collect();
    let FunctionLowering::Compiled { body, safepoints } = &mut func.lowering else {
        return;
    };

    // Pass 1: assign deterministic sequential SafepointIds in forward program order.
    let mut next_id = 0u32;
    assign_safepoints_stmts(body, abi_may_gc, &mut next_id);

    // Pass 2: backward liveness analysis to collect live jsval locals at each safepoint.
    let mut live_at_sp: Vec<BTreeSet<LocalId>> = vec![BTreeSet::new(); next_id as usize];
    let mut live_out = BTreeSet::new();
    analyze_stmts_backward(body, &locals_jsval, &mut live_out, &mut live_at_sp);

    *safepoints = live_at_sp
        .into_iter()
        .enumerate()
        .map(|(idx, set)| {
            let live_jsvals: Vec<LocalId> = set.into_iter().collect();
            let root_mark_required = !live_jsvals.is_empty();
            SafepointRootPlan {
                id: SafepointId(idx as u32),
                live_jsvals,
                root_mark_required,
            }
        })
        .collect();
}

fn alloc_sp(next_id: &mut u32) -> SafepointId {
    let id = SafepointId(*next_id);
    *next_id += 1;
    id
}

fn assign_safepoints_stmts(stmts: &mut [Stmt], abi_may_gc: &[bool], next_id: &mut u32) {
    for stmt in stmts {
        assign_safepoints_stmt(stmt, abi_may_gc, next_id);
    }
}

fn assign_safepoints_stmt(stmt: &mut Stmt, abi_may_gc: &[bool], next_id: &mut u32) {
    match &mut stmt.kind {
        StmtKind::Expr(e)
        | StmtKind::AssignLocal { value: e, .. }
        | StmtKind::AssignUpvalue { value: e, .. } => {
            assign_safepoints_expr(e, abi_may_gc, next_id);
        }
        StmtKind::AssignGlobal { value, safepoint, .. } => {
            assign_safepoints_expr(value, abi_may_gc, next_id);
            *safepoint = Some(alloc_sp(next_id));
        }
        StmtKind::PropSet { object, key, value, safepoint } => {
            assign_safepoints_expr(object, abi_may_gc, next_id);
            if let PropKey::Computed(k) = key {
                assign_safepoints_expr(k, abi_may_gc, next_id);
            }
            assign_safepoints_expr(value, abi_may_gc, next_id);
            *safepoint = Some(alloc_sp(next_id));
        }
        StmtKind::ElemSet { container, index, value, typed, safepoint } => {
            assign_safepoints_expr(container, abi_may_gc, next_id);
            assign_safepoints_expr(index, abi_may_gc, next_id);
            assign_safepoints_expr(value, abi_may_gc, next_id);
            if typed.is_none() {
                *safepoint = Some(alloc_sp(next_id));
            } else {
                *safepoint = None;
            }
        }
        StmtKind::Block { body, .. } => assign_safepoints_stmts(body, abi_may_gc, next_id),
        StmtKind::If { cond, then_body, else_body } => {
            assign_safepoints_expr(cond, abi_may_gc, next_id);
            assign_safepoints_stmts(then_body, abi_may_gc, next_id);
            if let Some(eb) = else_body {
                assign_safepoints_stmts(eb, abi_may_gc, next_id);
            }
        }
        StmtKind::Loop { cond, update, body, .. } => {
            if let Some(c) = cond {
                assign_safepoints_expr(c, abi_may_gc, next_id);
            }
            assign_safepoints_stmts(body, abi_may_gc, next_id);
            if let Some(u) = update {
                assign_safepoints_stmts(u, abi_may_gc, next_id);
            }
        }
        StmtKind::Switch { subject, cases, default_body, .. } => {
            assign_safepoints_expr(subject, abi_may_gc, next_id);
            for case in cases {
                assign_safepoints_expr(&mut case.test, abi_may_gc, next_id);
                assign_safepoints_stmts(&mut case.body, abi_may_gc, next_id);
            }
            if let Some(def) = default_body {
                assign_safepoints_stmts(def, abi_may_gc, next_id);
            }
        }
        StmtKind::Break { .. } | StmtKind::Continue { .. } => {}
        StmtKind::Return { value } => {
            if let Some(v) = value {
                assign_safepoints_expr(v, abi_may_gc, next_id);
            }
        }
        StmtKind::Try { try_body, catch_body, finally_body, .. } => {
            assign_safepoints_stmts(try_body, abi_may_gc, next_id);
            if let Some(cb) = catch_body {
                assign_safepoints_stmts(cb, abi_may_gc, next_id);
            }
            if let Some(fb) = finally_body {
                assign_safepoints_stmts(fb, abi_may_gc, next_id);
            }
        }
        StmtKind::Throw { value, safepoint } => {
            assign_safepoints_expr(value, abi_may_gc, next_id);
            *safepoint = Some(alloc_sp(next_id));
        }
    }
}

fn assign_safepoints_expr(expr: &mut Expr, abi_may_gc: &[bool], next_id: &mut u32) {
    match &mut expr.kind {
        ExprKind::Const(_)
        | ExprKind::Local(_)
        | ExprKind::GlobalGet { .. }
        | ExprKind::UpvalueGet { .. }
        | ExprKind::This => {}
        ExprKind::Binary { op, lhs, rhs, safepoint } => {
            assign_safepoints_expr(lhs, abi_may_gc, next_id);
            assign_safepoints_expr(rhs, abi_may_gc, next_id);
            *safepoint = if op.may_call() {
                Some(alloc_sp(next_id))
            } else {
                None
            };
        }
        ExprKind::Unary { op, arg, safepoint } => {
            assign_safepoints_expr(arg, abi_may_gc, next_id);
            *safepoint = if op.may_call() {
                Some(alloc_sp(next_id))
            } else {
                None
            };
        }
        ExprKind::Convert { arg, .. } | ExprKind::LenGet { container: arg } => {
            assign_safepoints_expr(arg, abi_may_gc, next_id);
        }
        ExprKind::Select { cond, then_expr, else_expr } => {
            assign_safepoints_expr(cond, abi_may_gc, next_id);
            assign_safepoints_expr(then_expr, abi_may_gc, next_id);
            assign_safepoints_expr(else_expr, abi_may_gc, next_id);
        }
        ExprKind::NewObj { values, safepoint, .. } => {
            for v in values {
                assign_safepoints_expr(v, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::NewArray { elements, safepoint } => {
            for e in elements {
                assign_safepoints_expr(e, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::NewTypedArray { arg, safepoint, .. } => {
            assign_safepoints_expr(arg, abi_may_gc, next_id);
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::PropGet { object, key, safepoint } => {
            assign_safepoints_expr(object, abi_may_gc, next_id);
            if let PropKey::Computed(k) = key {
                assign_safepoints_expr(k, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::ElemGet { container, index, typed, safepoint } => {
            assign_safepoints_expr(container, abi_may_gc, next_id);
            assign_safepoints_expr(index, abi_may_gc, next_id);
            *safepoint = if typed.is_none() {
                Some(alloc_sp(next_id))
            } else {
                None
            };
        }
        ExprKind::CallDirect { args, safepoint, .. } => {
            for a in args {
                assign_safepoints_expr(a, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::CallDynamic { callee, this_arg, args, safepoint, .. } => {
            // A member call carries a copy of the receiver as this_arg. Give
            // both uses the same safepoints; the backend evaluates it once.
            let shared = matches!((&callee.kind, this_arg.as_deref()),
                (ExprKind::PropGet { object, .. }, Some(t)) if object.as_ref() == t);
            assign_safepoints_expr(callee, abi_may_gc, next_id);
            if shared && let ExprKind::PropGet { object, .. } = &callee.kind {
                *this_arg = Some(object.clone());
            } else if let Some(t) = this_arg {
                assign_safepoints_expr(t, abi_may_gc, next_id);
            }
            for a in args {
                assign_safepoints_expr(a, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
        ExprKind::CallAbi { symbol, args, safepoint } => {
            for a in args {
                assign_safepoints_expr(a, abi_may_gc, next_id);
            }
            let may_gc = abi_may_gc.get(symbol.0 as usize).copied().unwrap_or(true);
            *safepoint = if may_gc {
                Some(alloc_sp(next_id))
            } else {
                None
            };
        }
        ExprKind::MakeClosure { captures, safepoint, .. } => {
            for c in captures {
                assign_safepoints_expr(c, abi_may_gc, next_id);
            }
            *safepoint = Some(alloc_sp(next_id));
        }
    }
}

// ---- Pass 2: backward liveness ----

fn record_sp(
    sp: Option<SafepointId>,
    live: &BTreeSet<LocalId>,
    live_at_sp: &mut [BTreeSet<LocalId>],
) {
    if let Some(id) = sp
        && let Some(slot) = live_at_sp.get_mut(id.0 as usize) {
            slot.extend(live.iter().copied());
        }
}

fn analyze_stmts_backward(
    stmts: &[Stmt],
    locals_jsval: &[bool],
    live: &mut BTreeSet<LocalId>,
    live_at_sp: &mut [BTreeSet<LocalId>],
) {
    for stmt in stmts.iter().rev() {
        analyze_stmt_backward(stmt, locals_jsval, live, live_at_sp);
    }
}

fn analyze_stmt_backward(
    stmt: &Stmt,
    locals_jsval: &[bool],
    live: &mut BTreeSet<LocalId>,
    live_at_sp: &mut [BTreeSet<LocalId>],
) {
    match &stmt.kind {
        StmtKind::Expr(e) => {
            analyze_expr_backward(e, locals_jsval, live, live_at_sp);
        }
        StmtKind::AssignLocal { local, value } => {
            live.remove(local);
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
        }
        StmtKind::AssignGlobal { value, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
        }
        StmtKind::AssignUpvalue { value, .. } => {
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
        }
        StmtKind::PropSet { object, key, value, safepoint } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
            if let PropKey::Computed(k) = key {
                analyze_expr_backward(k, locals_jsval, live, live_at_sp);
            }
            analyze_expr_backward(object, locals_jsval, live, live_at_sp);
        }
        StmtKind::ElemSet { container, index, value, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
            analyze_expr_backward(index, locals_jsval, live, live_at_sp);
            analyze_expr_backward(container, locals_jsval, live, live_at_sp);
        }
        StmtKind::Block { body, .. } => {
            analyze_stmts_backward(body, locals_jsval, live, live_at_sp);
        }
        StmtKind::If { cond, then_body, else_body } => {
            let mut then_live = live.clone();
            analyze_stmts_backward(then_body, locals_jsval, &mut then_live, live_at_sp);
            let mut else_live = live.clone();
            if let Some(eb) = else_body {
                analyze_stmts_backward(eb, locals_jsval, &mut else_live, live_at_sp);
            }
            live.clear();
            live.extend(then_live);
            live.extend(else_live);
            analyze_expr_backward(cond, locals_jsval, live, live_at_sp);
        }
        StmtKind::Loop { cond, update, body, .. } => {
            let after_loop = live.clone();
            let mut header_live = after_loop.clone();
            loop {
                let prev = header_live.clone();
                let mut iter_live = header_live.clone();
                iter_live.extend(after_loop.iter().copied());
                if let Some(u) = update {
                    analyze_stmts_backward(u, locals_jsval, &mut iter_live, live_at_sp);
                }
                analyze_stmts_backward(body, locals_jsval, &mut iter_live, live_at_sp);
                if let Some(c) = cond {
                    analyze_expr_backward(c, locals_jsval, &mut iter_live, live_at_sp);
                }
                header_live.extend(iter_live);
                if header_live == prev {
                    break;
                }
            }
            *live = header_live;
        }
        StmtKind::Switch { subject, cases, default_body, .. } => {
            let after_switch = live.clone();
            let mut merged = after_switch.clone();
            if let Some(def) = default_body {
                let mut def_live = after_switch.clone();
                analyze_stmts_backward(def, locals_jsval, &mut def_live, live_at_sp);
                merged.extend(def_live);
            }
            let mut fallthrough_live = after_switch;
            for case in cases.iter().rev() {
                let mut case_live = fallthrough_live.clone();
                analyze_stmts_backward(&case.body, locals_jsval, &mut case_live, live_at_sp);
                analyze_expr_backward(&case.test, locals_jsval, &mut case_live, live_at_sp);
                merged.extend(case_live.iter().copied());
                fallthrough_live = case_live;
            }
            *live = merged;
            analyze_expr_backward(subject, locals_jsval, live, live_at_sp);
        }
        StmtKind::Break { .. } | StmtKind::Continue { .. } => {}
        StmtKind::Return { value } => {
            live.clear();
            if let Some(v) = value {
                analyze_expr_backward(v, locals_jsval, live, live_at_sp);
            }
        }
        StmtKind::Try { try_body, catch_local, catch_body, finally_body } => {
            if let Some(fb) = finally_body {
                analyze_stmts_backward(fb, locals_jsval, live, live_at_sp);
            }
            let mut catch_live = live.clone();
            if let Some(cb) = catch_body {
                analyze_stmts_backward(cb, locals_jsval, &mut catch_live, live_at_sp);
            }
            if let Some(cl) = catch_local {
                catch_live.remove(cl);
            }
            let mut try_live = live.clone();
            try_live.extend(catch_live.iter().copied());
            analyze_stmts_backward(try_body, locals_jsval, &mut try_live, live_at_sp);
            *live = try_live;
        }
        StmtKind::Throw { value, safepoint } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(value, locals_jsval, live, live_at_sp);
        }
    }
}

fn analyze_expr_backward(
    expr: &Expr,
    locals_jsval: &[bool],
    live: &mut BTreeSet<LocalId>,
    live_at_sp: &mut [BTreeSet<LocalId>],
) {
    match &expr.kind {
        ExprKind::Const(_)
        | ExprKind::GlobalGet { .. }
        | ExprKind::UpvalueGet { .. }
        | ExprKind::This => {}
        ExprKind::Local(id) => {
            if locals_jsval.get(id.0 as usize).copied().unwrap_or(false) {
                live.insert(*id);
            }
        }
        ExprKind::Binary { lhs, rhs, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(rhs, locals_jsval, live, live_at_sp);
            analyze_expr_backward(lhs, locals_jsval, live, live_at_sp);
        }
        ExprKind::Unary { arg, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(arg, locals_jsval, live, live_at_sp);
        }
        ExprKind::Convert { arg, .. } | ExprKind::LenGet { container: arg } => {
            analyze_expr_backward(arg, locals_jsval, live, live_at_sp);
        }
        ExprKind::Select { cond, then_expr, else_expr } => {
            let mut then_live = live.clone();
            analyze_expr_backward(then_expr, locals_jsval, &mut then_live, live_at_sp);
            let mut else_live = live.clone();
            analyze_expr_backward(else_expr, locals_jsval, &mut else_live, live_at_sp);
            live.clear();
            live.extend(then_live);
            live.extend(else_live);
            analyze_expr_backward(cond, locals_jsval, live, live_at_sp);
        }
        ExprKind::NewObj { values, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            for v in values.iter().rev() {
                analyze_expr_backward(v, locals_jsval, live, live_at_sp);
            }
        }
        ExprKind::NewArray { elements, safepoint } => {
            record_sp(*safepoint, live, live_at_sp);
            for e in elements.iter().rev() {
                analyze_expr_backward(e, locals_jsval, live, live_at_sp);
            }
        }
        ExprKind::NewTypedArray { arg, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(arg, locals_jsval, live, live_at_sp);
        }
        ExprKind::PropGet { object, key, safepoint } => {
            record_sp(*safepoint, live, live_at_sp);
            if let PropKey::Computed(k) = key {
                analyze_expr_backward(k, locals_jsval, live, live_at_sp);
            }
            analyze_expr_backward(object, locals_jsval, live, live_at_sp);
        }
        ExprKind::ElemGet { container, index, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            analyze_expr_backward(index, locals_jsval, live, live_at_sp);
            analyze_expr_backward(container, locals_jsval, live, live_at_sp);
        }
        ExprKind::CallDirect { args, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            for a in args.iter().rev() {
                analyze_expr_backward(a, locals_jsval, live, live_at_sp);
            }
        }
        ExprKind::CallDynamic { callee, this_arg, args, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            for a in args.iter().rev() {
                analyze_expr_backward(a, locals_jsval, live, live_at_sp);
            }
            if let Some(t) = this_arg {
                analyze_expr_backward(t, locals_jsval, live, live_at_sp);
            }
            analyze_expr_backward(callee, locals_jsval, live, live_at_sp);
        }
        ExprKind::CallAbi { args, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            for a in args.iter().rev() {
                analyze_expr_backward(a, locals_jsval, live, live_at_sp);
            }
        }
        ExprKind::MakeClosure { captures, safepoint, .. } => {
            record_sp(*safepoint, live, live_at_sp);
            for c in captures.iter().rev() {
                analyze_expr_backward(c, locals_jsval, live, live_at_sp);
            }
        }
    }
}

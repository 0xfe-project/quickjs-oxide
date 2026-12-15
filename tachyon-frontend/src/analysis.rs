//! Pre-erasure TypeScript type hints, lightweight constant folding,
//! and intra-procedural primitive type tracking for Tachyon AOT.

use crate::metadata::{
    BindingMetadata, ConstValue, FunctionTypeMetadata, NodeId, ParamTypeMetadata, PrimitiveType,
    TsTypeHint, TypedArrayKind,
};
use oxc::ast::ast::{
    ArrowFunctionExpression, AssignmentOperator, AssignmentTarget, BinaryOperator,
    BindingPattern, BindingPatternKind, Expression, FormalParameters, Function, LogicalOperator,
    SimpleAssignmentTarget, Statement, TSLiteral, TSType, TSTypeName, TSTypeOperatorOperator,
    UnaryOperator, VariableDeclarationKind, VariableDeclarator,
};
use oxc::ast::ast_kind::AstKind;
use oxc::semantic::{ScopeFlags, Scoping, Semantic, SymbolFlags};

const MAX_FOLD_DEPTH: usize = 32;
const MAX_INFER_DEPTH: usize = 32;

#[derive(Clone, Copy)]
enum ConstState {
    Unvisited,
    Visiting,
    Done,
}

enum WriteSite<'a> {
    Init {
        symbol_id: usize,
        expr: &'a Expression<'a>,
    },
    Assign {
        symbol_id: usize,
        op: AssignmentOperator,
        expr: &'a Expression<'a>,
    },
    Update {
        symbol_id: usize,
    },
}

struct FunctionRecord<'a> {
    node_id: NodeId,
    scope_id: Option<u32>,
    symbol_id: Option<u32>,
    params: Vec<ParamTypeMetadata>,
    return_type: Option<TsTypeHint>,
    body_stmts: Option<&'a [Statement<'a>]>,
    is_expression_arrow: bool,
}

/// Populate TS type hints, `const` known values, local primitive types,
/// and function signature metadata before OXC Transformer erases TS syntax.
pub(crate) fn analyze_program(
    semantic: &Semantic<'_>,
    bindings: &mut [BindingMetadata],
) -> Vec<FunctionTypeMetadata> {
    let scoping = semantic.scoping();
    let symbol_count = bindings.len();
    let scope_count = scoping.scopes_len();

    // Precompute dynamic scope taints:
    // - `with` propagates downward to all nested scopes.
    // - OXC's `ScopeFlags::DirectEval` already propagates upward from a direct `eval()` call
    //   to enclosing scopes (meaning a nested eval could mutate enclosing `var`/`let`),
    //   while `scope_has_own_direct_eval` tracks scopes that directly contain an `eval()` call
    //   (tainting `const` folding in that scope without tainting unrelated outer/sibling `const`s).
    let mut scope_has_with = vec![false; scope_count];
    let mut scope_has_own_direct_eval = vec![false; scope_count];
    if !scoping.scopes_is_empty() {
        for scope_id in scoping.scope_descendants_from_root() {
            if scoping
                .scope_ancestors(scope_id)
                .any(|sid| scoping.scope_flags(sid).contains(ScopeFlags::With))
            {
                scope_has_with[scope_id.index()] = true;
            }
        }
    }
    for node in semantic.nodes().iter() {
        if let AstKind::CallExpression(call_expr) = node.kind()
            && !call_expr.optional
            && call_expr.callee.is_specific_id("eval")
        {
            let sid = node.scope_id().index();
            if sid < scope_has_own_direct_eval.len() {
                scope_has_own_direct_eval[sid] = true;
            }
        }
    }
    let mut scope_is_dynamic = vec![false; scope_count];
    for idx in 0..scope_count {
        scope_is_dynamic[idx] = scope_has_with[idx] || scope_has_own_direct_eval[idx];
    }

    let mut const_inits: Vec<Option<&Expression<'_>>> = vec![None; symbol_count];
    let mut write_sites: Vec<WriteSite<'_>> = Vec::new();
    let mut forced_jsval = vec![false; symbol_count];
    let mut functions: Vec<FunctionRecord<'_>> = Vec::new();
    // Track function-expression / arrow-function node spans bound directly to a declarator symbol.
    let mut fn_bound_symbol: Vec<(u32, u32)> = Vec::new();

    for symbol_id in scoping.symbol_ids() {
        let idx = symbol_id.index();
        if idx >= symbol_count {
            continue;
        }
        let scope_id = scoping.symbol_scope_id(symbol_id);
        let scope_idx = scope_id.index();
        let flags = scoping.symbol_flags(symbol_id);
        let is_const = flags.contains(SymbolFlags::ConstVariable);
        let eval_taints_binding = if is_const {
            scope_idx < scope_has_own_direct_eval.len() && scope_has_own_direct_eval[scope_idx]
        } else {
            scoping.scope_flags(scope_id).contains(ScopeFlags::DirectEval)
        };
        if (scope_idx < scope_has_with.len() && scope_has_with[scope_idx]) || eval_taints_binding {
            forced_jsval[idx] = true;
            continue;
        }
        // Only variable bindings participate in local primitive tracking.
        let is_var_like = flags.intersects(
            SymbolFlags::FunctionScopedVariable
                | SymbolFlags::BlockScopedVariable
                | SymbolFlags::ConstVariable,
        );
        if !is_var_like
            || flags.intersects(
                SymbolFlags::Function
                    | SymbolFlags::Class
                    | SymbolFlags::Import
                    | SymbolFlags::CatchVariable,
            )
        {
            forced_jsval[idx] = true;
        }
    }

    for node in semantic.nodes().iter() {
        let node_id = NodeId(node.id().index() as u32);
        match node.kind() {
            AstKind::VariableDeclarator(decl) => {
                handle_variable_declarator(
                    decl,
                    scoping,
                    bindings,
                    &scope_is_dynamic,
                    &mut const_inits,
                    &mut write_sites,
                    &mut forced_jsval,
                    &mut fn_bound_symbol,
                );
            }
            AstKind::Function(func) => {
                let rec = collect_function_record(node_id, func, bindings, &mut forced_jsval, &fn_bound_symbol);
                functions.push(rec);
            }
            AstKind::ArrowFunctionExpression(arrow) => {
                let rec = collect_arrow_record(node_id, arrow, bindings, &mut forced_jsval, &fn_bound_symbol);
                functions.push(rec);
            }
            AstKind::AssignmentExpression(assign) => {
                handle_assignment_expression(assign, scoping, &mut write_sites, &mut forced_jsval);
            }
            AstKind::UpdateExpression(update) => {
                if let SimpleAssignmentTarget::AssignmentTargetIdentifier(ident) = &update.argument
                    && let Some(sym) = resolve_ident_symbol(ident, scoping)
                    && sym < symbol_count
                {
                    write_sites.push(WriteSite::Update { symbol_id: sym });
                }
            }
            AstKind::ForInStatement(stmt) => {
                mark_for_left_jsval(&stmt.left, scoping, &mut forced_jsval);
            }
            AstKind::ForOfStatement(stmt) => {
                mark_for_left_jsval(&stmt.left, scoping, &mut forced_jsval);
            }
            _ => {}
        }
    }

    // Phase 1: Lightweight static constant folding for non-mutated `const` bindings.
    let mut const_state = vec![ConstState::Unvisited; symbol_count];
    let mut const_values: Vec<Option<ConstValue>> = vec![None; symbol_count];
    for idx in 0..symbol_count {
        if const_inits[idx].is_some() && matches!(const_state[idx], ConstState::Unvisited) {
            eval_const_symbol(
                idx,
                &const_inits,
                &mut const_state,
                &mut const_values,
                scoping,
                &scope_is_dynamic,
                0,
            );
        }
    }
    for (idx, binding) in bindings.iter_mut().enumerate() {
        binding.known_value = const_values[idx].clone();
    }

    // Phase 2: Intra-procedural local primitive type tracking (I32 -> F64 -> JsVal).
    let mut local_types: Vec<Option<PrimitiveType>> = vec![None; symbol_count];
    for idx in 0..symbol_count {
        if forced_jsval[idx] {
            local_types[idx] = Some(PrimitiveType::JsVal);
        }
    }

    for _pass in 0..3 {
        let mut changed = false;
        for site in &write_sites {
            match site {
                WriteSite::Init { symbol_id, expr } => {
                    let idx = *symbol_id;
                    if local_types[idx] == Some(PrimitiveType::JsVal) {
                        continue;
                    }
                    let inferred = if let Some(cv) = &const_values[idx] {
                        const_value_primitive_type(cv)
                    } else {
                        infer_expr_type(expr, scoping, &local_types, &const_values, 0)
                    };
                    if join_slot(&mut local_types[idx], inferred) {
                        changed = true;
                    }
                }
                WriteSite::Assign { symbol_id, op, expr } => {
                    let idx = *symbol_id;
                    if local_types[idx] == Some(PrimitiveType::JsVal) {
                        continue;
                    }
                    let rhs = infer_expr_type(
                        expr,
                        scoping,
                        &local_types,
                        &const_values,
                        0,
                    );
                    let next = assignment_result_type(*op, local_types[idx], rhs);
                    if join_slot(&mut local_types[idx], next) {
                        changed = true;
                    }
                }
                WriteSite::Update { symbol_id } => {
                    let idx = *symbol_id;
                    if join_slot(&mut local_types[idx], PrimitiveType::F64) {
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    for (idx, binding) in bindings.iter_mut().enumerate() {
        binding.local_type = local_types[idx].unwrap_or(PrimitiveType::JsVal);
    }

    // Phase 3: Finalize function metadata with inferred return types.
    functions
        .into_iter()
        .map(|rec| {
            let inferred_return_type = infer_function_return_type(
                rec.body_stmts,
                rec.is_expression_arrow,
                scoping,
                &local_types,
                &const_values,
            );
            FunctionTypeMetadata {
                node_id: rec.node_id,
                scope_id: rec.scope_id,
                symbol_id: rec.symbol_id,
                params: rec.params,
                return_type: rec.return_type,
                inferred_return_type,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn handle_variable_declarator<'a>(
    decl: &'a VariableDeclarator<'a>,
    scoping: &Scoping,
    bindings: &mut [BindingMetadata],
    scope_is_dynamic: &[bool],
    const_inits: &mut [Option<&'a Expression<'a>>],
    write_sites: &mut Vec<WriteSite<'a>>,
    forced_jsval: &mut [bool],
    fn_bound_symbol: &mut Vec<(u32, u32)>,
) {
    if let BindingPatternKind::BindingIdentifier(ident) = &decl.id.kind {
        if let Some(sym) = ident.symbol_id.get() {
            let idx = sym.index();
            if idx < bindings.len() {
                if let Some(ann) = &decl.id.type_annotation {
                    bindings[idx].ts_type = extract_ts_type_hint(&ann.type_annotation);
                }
                if let Some(init) = &decl.init {
                    let unwrapped = unwrap_ts_and_parens(init);
                    match unwrapped {
                        Expression::FunctionExpression(f) => {
                            fn_bound_symbol.push((f.span.start, idx as u32));
                        }
                        Expression::ArrowFunctionExpression(a) => {
                            fn_bound_symbol.push((a.span.start, idx as u32));
                        }
                        _ => {}
                    }
                    let scope_idx = scoping.symbol_scope_id(sym).index();
                    let in_dynamic = scope_idx < scope_is_dynamic.len() && scope_is_dynamic[scope_idx];
                    if decl.kind == VariableDeclarationKind::Const
                        && scoping.symbol_flags(sym).contains(SymbolFlags::ConstVariable)
                        && !scoping.symbol_is_mutated(sym)
                        && !in_dynamic
                    {
                        const_inits[idx] = Some(init);
                    }
                    write_sites.push(WriteSite::Init {
                        symbol_id: idx,
                        expr: init,
                    });
                } else {
                    // Uninitialized declaration (e.g. `let x;` or `for (const k in o)`) starts as undefined/dynamic.
                    forced_jsval[idx] = true;
                }
            }
        }
    } else {
        mark_binding_pattern_jsval(&decl.id, forced_jsval);
    }
}

fn collect_function_record<'a>(
    node_id: NodeId,
    func: &'a Function<'a>,
    bindings: &mut [BindingMetadata],
    forced_jsval: &mut [bool],
    fn_bound_symbol: &[(u32, u32)],
) -> FunctionRecord<'a> {
    let symbol_id = func
        .id
        .as_ref()
        .and_then(|id| id.symbol_id.get())
        .map(|s| s.index() as u32)
        .or_else(|| {
            fn_bound_symbol
                .iter()
                .find(|(span_start, _)| *span_start == func.span.start)
                .map(|(_, sym)| *sym)
        });
    let params = extract_formal_params(&func.params, bindings, forced_jsval);
    let return_type = func
        .return_type
        .as_ref()
        .and_then(|ann| extract_ts_type_hint(&ann.type_annotation));
    FunctionRecord {
        node_id,
        scope_id: func.scope_id.get().map(|s| s.index() as u32),
        symbol_id,
        params,
        return_type,
        body_stmts: func.body.as_ref().map(|b| b.statements.as_slice()),
        is_expression_arrow: false,
    }
}

fn collect_arrow_record<'a>(
    node_id: NodeId,
    arrow: &'a ArrowFunctionExpression<'a>,
    bindings: &mut [BindingMetadata],
    forced_jsval: &mut [bool],
    fn_bound_symbol: &[(u32, u32)],
) -> FunctionRecord<'a> {
    let symbol_id = fn_bound_symbol
        .iter()
        .find(|(span_start, _)| *span_start == arrow.span.start)
        .map(|(_, sym)| *sym);
    let params = extract_formal_params(&arrow.params, bindings, forced_jsval);
    let return_type = arrow
        .return_type
        .as_ref()
        .and_then(|ann| extract_ts_type_hint(&ann.type_annotation));
    FunctionRecord {
        node_id,
        scope_id: arrow.scope_id.get().map(|s| s.index() as u32),
        symbol_id,
        params,
        return_type,
        body_stmts: Some(arrow.body.statements.as_slice()),
        is_expression_arrow: arrow.expression,
    }
}

fn extract_formal_params(
    params: &FormalParameters<'_>,
    bindings: &mut [BindingMetadata],
    forced_jsval: &mut [bool],
) -> Vec<ParamTypeMetadata> {
    let mut out = Vec::with_capacity(params.items.len() + usize::from(params.rest.is_some()));
    for item in &params.items {
        out.push(extract_param_pattern(&item.pattern, false, bindings, forced_jsval));
    }
    if let Some(rest) = &params.rest {
        out.push(extract_param_pattern(&rest.argument, true, bindings, forced_jsval));
    }
    out
}

fn extract_param_pattern(
    pattern: &BindingPattern<'_>,
    rest: bool,
    bindings: &mut [BindingMetadata],
    forced_jsval: &mut [bool],
) -> ParamTypeMetadata {
    // Parameters can receive any JS value from callers, so their sound local type stays JsVal.
    mark_binding_pattern_jsval(pattern, forced_jsval);
    let outer_ann = pattern
        .type_annotation
        .as_ref()
        .and_then(|ann| extract_ts_type_hint(&ann.type_annotation));
    let (inner_pat, default_optional) = match &pattern.kind {
        BindingPatternKind::AssignmentPattern(assign) => (&assign.left, true),
        _ => (pattern, false),
    };
    let ts_type = outer_ann.or_else(|| {
        inner_pat
            .type_annotation
            .as_ref()
            .and_then(|ann| extract_ts_type_hint(&ann.type_annotation))
    });
    let optional = pattern.optional || inner_pat.optional || default_optional;
    let (symbol_id, name) = match &inner_pat.kind {
        BindingPatternKind::BindingIdentifier(ident) => {
            let sym = ident.symbol_id.get().map(|s| s.index() as u32);
            if let Some(sym_u32) = sym {
                let idx = sym_u32 as usize;
                if idx < bindings.len() {
                    bindings[idx].ts_type = ts_type.clone();
                }
            }
            (sym, Some(ident.name.as_str().to_owned()))
        }
        _ => (None, None),
    };
    ParamTypeMetadata {
        symbol_id,
        name,
        ts_type,
        optional,
        rest,
    }
}

fn mark_binding_pattern_jsval(pattern: &BindingPattern<'_>, forced_jsval: &mut [bool]) {
    match &pattern.kind {
        BindingPatternKind::BindingIdentifier(ident) => {
            if let Some(sym) = ident.symbol_id.get() {
                let idx = sym.index();
                if idx < forced_jsval.len() {
                    forced_jsval[idx] = true;
                }
            }
        }
        BindingPatternKind::AssignmentPattern(assign) => {
            mark_binding_pattern_jsval(&assign.left, forced_jsval);
        }
        BindingPatternKind::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                mark_binding_pattern_jsval(elem, forced_jsval);
            }
            if let Some(rest) = &arr.rest {
                mark_binding_pattern_jsval(&rest.argument, forced_jsval);
            }
        }
        BindingPatternKind::ObjectPattern(obj) => {
            for prop in &obj.properties {
                mark_binding_pattern_jsval(&prop.value, forced_jsval);
            }
            if let Some(rest) = &obj.rest {
                mark_binding_pattern_jsval(&rest.argument, forced_jsval);
            }
        }
    }
}

fn handle_assignment_expression<'a>(
    assign: &'a oxc::ast::ast::AssignmentExpression<'a>,
    scoping: &Scoping,
    write_sites: &mut Vec<WriteSite<'a>>,
    forced_jsval: &mut [bool],
) {
    match &assign.left {
        AssignmentTarget::AssignmentTargetIdentifier(ident) => {
            if let Some(sym) = resolve_ident_symbol(ident, scoping)
                && sym < forced_jsval.len()
            {
                write_sites.push(WriteSite::Assign {
                    symbol_id: sym,
                    op: assign.operator,
                    expr: &assign.right,
                });
            }
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for elem in arr.elements.iter().flatten() {
                mark_assignment_target_maybe_default_jsval(elem, scoping, forced_jsval);
            }
            if let Some(rest) = &arr.rest {
                mark_assignment_target_jsval(&rest.target, scoping, forced_jsval);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    oxc::ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(
                        p,
                    ) => {
                        if let Some(sym) = resolve_ident_symbol(&p.binding, scoping)
                            && sym < forced_jsval.len()
                        {
                            forced_jsval[sym] = true;
                        }
                    }
                    oxc::ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(
                        p,
                    ) => {
                        mark_assignment_target_maybe_default_jsval(
                            &p.binding,
                            scoping,
                            forced_jsval,
                        );
                    }
                }
            }
            if let Some(rest) = &obj.rest {
                mark_assignment_target_jsval(&rest.target, scoping, forced_jsval);
            }
        }
        _ => {}
    }
}

fn mark_assignment_target_maybe_default_jsval(
    target: &oxc::ast::ast::AssignmentTargetMaybeDefault<'_>,
    scoping: &Scoping,
    forced_jsval: &mut [bool],
) {
    match target {
        oxc::ast::ast::AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(with_def) => {
            mark_assignment_target_jsval(&with_def.binding, scoping, forced_jsval);
        }
        _ => {
            if let Some(t) = target.as_assignment_target() {
                mark_assignment_target_jsval(t, scoping, forced_jsval);
            }
        }
    }
}

fn mark_assignment_target_jsval(
    target: &AssignmentTarget<'_>,
    scoping: &Scoping,
    forced_jsval: &mut [bool],
) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(ident) => {
            if let Some(sym) = resolve_ident_symbol(ident, scoping)
                && sym < forced_jsval.len()
            {
                forced_jsval[sym] = true;
            }
        }
        AssignmentTarget::ArrayAssignmentTarget(arr) => {
            for elem in arr.elements.iter().flatten() {
                mark_assignment_target_maybe_default_jsval(elem, scoping, forced_jsval);
            }
            if let Some(rest) = &arr.rest {
                mark_assignment_target_jsval(&rest.target, scoping, forced_jsval);
            }
        }
        AssignmentTarget::ObjectAssignmentTarget(obj) => {
            for prop in &obj.properties {
                match prop {
                    oxc::ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(
                        p,
                    ) => {
                        if let Some(sym) = resolve_ident_symbol(&p.binding, scoping)
                            && sym < forced_jsval.len()
                        {
                            forced_jsval[sym] = true;
                        }
                    }
                    oxc::ast::ast::AssignmentTargetProperty::AssignmentTargetPropertyProperty(
                        p,
                    ) => {
                        mark_assignment_target_maybe_default_jsval(
                            &p.binding,
                            scoping,
                            forced_jsval,
                        );
                    }
                }
            }
            if let Some(rest) = &obj.rest {
                mark_assignment_target_jsval(&rest.target, scoping, forced_jsval);
            }
        }
        _ => {}
    }
}

fn mark_for_left_jsval(
    left: &oxc::ast::ast::ForStatementLeft<'_>,
    scoping: &Scoping,
    forced_jsval: &mut [bool],
) {
    match left {
        oxc::ast::ast::ForStatementLeft::VariableDeclaration(decl) => {
            for d in &decl.declarations {
                mark_binding_pattern_jsval(&d.id, forced_jsval);
            }
        }
        _ => {
            if let Some(target) = left.as_assignment_target() {
                mark_assignment_target_jsval(target, scoping, forced_jsval);
            }
        }
    }
}

fn resolve_ident_symbol(
    ident: &oxc::ast::ast::IdentifierReference<'_>,
    scoping: &Scoping,
) -> Option<usize> {
    let ref_id = ident.reference_id.get()?;
    scoping
        .get_reference(ref_id)
        .symbol_id()
        .map(|s| s.index())
}

/// Extract a lightweight TypeScript type hint from an OXC `TSType`.
pub(crate) fn extract_ts_type_hint(ty: &TSType<'_>) -> Option<TsTypeHint> {
    match ty {
        TSType::TSNumberKeyword(_) => Some(TsTypeHint::Number),
        TSType::TSBooleanKeyword(_) => Some(TsTypeHint::Boolean),
        TSType::TSStringKeyword(_) => Some(TsTypeHint::String),
        TSType::TSBigIntKeyword(_) => Some(TsTypeHint::BigInt),
        TSType::TSNullKeyword(_) => Some(TsTypeHint::Null),
        TSType::TSUndefinedKeyword(_) => Some(TsTypeHint::Undefined),
        TSType::TSVoidKeyword(_) => Some(TsTypeHint::Void),
        TSType::TSSymbolKeyword(_) => Some(TsTypeHint::Symbol),
        TSType::TSObjectKeyword(_) => Some(TsTypeHint::Object),
        TSType::TSParenthesizedType(paren) => extract_ts_type_hint(&paren.type_annotation),
        TSType::TSTypeOperatorType(op) if op.operator == TSTypeOperatorOperator::Readonly => {
            extract_ts_type_hint(&op.type_annotation)
        }
        TSType::TSArrayType(arr) => Some(TsTypeHint::Array(
            extract_ts_type_hint(&arr.element_type).map(Box::new),
        )),
        TSType::TSLiteralType(lit) => match &lit.literal {
            TSLiteral::NumericLiteral(_) | TSLiteral::UnaryExpression(_) => {
                Some(TsTypeHint::Number)
            }
            TSLiteral::BooleanLiteral(_) => Some(TsTypeHint::Boolean),
            TSLiteral::StringLiteral(_) | TSLiteral::TemplateLiteral(_) => {
                Some(TsTypeHint::String)
            }
            TSLiteral::BigIntLiteral(_) => Some(TsTypeHint::BigInt),
        },
        TSType::TSTypeReference(reference) => {
            let TSTypeName::IdentifierReference(ident) = &reference.type_name else {
                return None;
            };
            match ident.name.as_str() {
                "Array" | "ReadonlyArray" => {
                    let elem = reference
                        .type_arguments
                        .as_ref()
                        .and_then(|args| args.params.first())
                        .and_then(extract_ts_type_hint)
                        .map(Box::new);
                    Some(TsTypeHint::Array(elem))
                }
                "Int8Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Int8)),
                "Uint8Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Uint8)),
                "Uint8ClampedArray" => Some(TsTypeHint::TypedArray(TypedArrayKind::Uint8Clamped)),
                "Int16Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Int16)),
                "Uint16Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Uint16)),
                "Int32Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Int32)),
                "Uint32Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Uint32)),
                "Float32Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Float32)),
                "Float64Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::Float64)),
                "BigInt64Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::BigInt64)),
                "BigUint64Array" => Some(TsTypeHint::TypedArray(TypedArrayKind::BigUint64)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn unwrap_ts_and_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(e) => expr = &e.expression,
            Expression::TSSatisfiesExpression(e) => expr = &e.expression,
            Expression::TSTypeAssertion(e) => expr = &e.expression,
            Expression::TSNonNullExpression(e) => expr = &e.expression,
            _ => return expr,
        }
    }
}

fn eval_const_symbol(
    sym_idx: usize,
    const_inits: &[Option<&Expression<'_>>],
    const_state: &mut [ConstState],
    const_values: &mut [Option<ConstValue>],
    scoping: &Scoping,
    scope_is_dynamic: &[bool],
    depth: usize,
) -> Option<ConstValue> {
    if sym_idx >= const_state.len() || depth >= MAX_FOLD_DEPTH {
        return None;
    }
    match const_state[sym_idx] {
        ConstState::Done => return const_values[sym_idx].clone(),
        ConstState::Visiting => return None,
        ConstState::Unvisited => {}
    }
    let Some(init) = const_inits[sym_idx] else {
        const_state[sym_idx] = ConstState::Done;
        return None;
    };
    const_state[sym_idx] = ConstState::Visiting;
    let val = eval_const_expr(
        init,
        const_inits,
        const_state,
        const_values,
        scoping,
        scope_is_dynamic,
        depth + 1,
    );
    const_values[sym_idx] = val.clone();
    const_state[sym_idx] = ConstState::Done;
    val
}

fn eval_const_expr(
    expr: &Expression<'_>,
    const_inits: &[Option<&Expression<'_>>],
    const_state: &mut [ConstState],
    const_values: &mut [Option<ConstValue>],
    scoping: &Scoping,
    scope_is_dynamic: &[bool],
    depth: usize,
) -> Option<ConstValue> {
    if depth >= MAX_FOLD_DEPTH {
        return None;
    }
    match unwrap_ts_and_parens(expr) {
        Expression::NumericLiteral(lit) => Some(ConstValue::Number(lit.value)),
        Expression::BooleanLiteral(lit) => Some(ConstValue::Boolean(lit.value)),
        Expression::StringLiteral(lit) => Some(ConstValue::String(lit.value.as_str().to_owned())),
        Expression::NullLiteral(_) => Some(ConstValue::Null),
        Expression::TemplateLiteral(tpl) => {
            if tpl.expressions.is_empty() {
                let cooked = tpl.quasis.first()?.value.cooked.as_ref()?;
                return Some(ConstValue::String(cooked.as_str().to_owned()));
            }
            let mut out = String::new();
            for (i, quasi) in tpl.quasis.iter().enumerate() {
                let cooked = quasi.value.cooked.as_ref()?;
                out.push_str(cooked.as_str());
                if let Some(sub) = tpl.expressions.get(i) {
                    let val = eval_const_expr(
                        sub,
                        const_inits,
                        const_state,
                        const_values,
                        scoping,
                        scope_is_dynamic,
                        depth + 1,
                    )?;
                    out.push_str(&const_value_to_string(&val)?);
                }
            }
            Some(ConstValue::String(out))
        }
        Expression::Identifier(ident) => {
            let ref_id = ident.reference_id.get()?;
            let reference = scoping.get_reference(ref_id);
            if let Some(sym) = reference.symbol_id() {
                eval_const_symbol(
                    sym.index(),
                    const_inits,
                    const_state,
                    const_values,
                    scoping,
                    scope_is_dynamic,
                    depth + 1,
                )
            } else {
                // Unresolved identifier: only fold well-known non-writable global values.
                match ident.name.as_str() {
                    "undefined" => Some(ConstValue::Undefined),
                    "NaN" => Some(ConstValue::Number(f64::NAN)),
                    "Infinity" => Some(ConstValue::Number(f64::INFINITY)),
                    _ => None,
                }
            }
        }
        Expression::UnaryExpression(unary) => {
            let arg = eval_const_expr(
                &unary.argument,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )?;
            match unary.operator {
                UnaryOperator::UnaryPlus => Some(ConstValue::Number(const_value_to_number(&arg)?)),
                UnaryOperator::UnaryNegation => {
                    Some(ConstValue::Number(-const_value_to_number(&arg)?))
                }
                UnaryOperator::LogicalNot => Some(ConstValue::Boolean(!const_value_to_bool(&arg))),
                UnaryOperator::BitwiseNot => {
                    let n = const_value_to_number(&arg)?;
                    Some(ConstValue::Number(f64::from(!js_to_int32(n))))
                }
                UnaryOperator::Void => Some(ConstValue::Undefined),
                UnaryOperator::Typeof => {
                    let tag = match arg {
                        ConstValue::Number(_) => "number",
                        ConstValue::Boolean(_) => "boolean",
                        ConstValue::String(_) => "string",
                        ConstValue::Null => "object",
                        ConstValue::Undefined => "undefined",
                    };
                    Some(ConstValue::String(tag.to_owned()))
                }
                UnaryOperator::Delete => None,
            }
        }
        Expression::BinaryExpression(bin) => {
            let lhs = eval_const_expr(
                &bin.left,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )?;
            let rhs = eval_const_expr(
                &bin.right,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )?;
            eval_binary(bin.operator, &lhs, &rhs)
        }
        Expression::LogicalExpression(logical) => {
            let lhs = eval_const_expr(
                &logical.left,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )?;
            match logical.operator {
                LogicalOperator::And => {
                    if !const_value_to_bool(&lhs) {
                        Some(lhs)
                    } else {
                        eval_const_expr(
                            &logical.right,
                            const_inits,
                            const_state,
                            const_values,
                            scoping,
                            scope_is_dynamic,
                            depth + 1,
                        )
                    }
                }
                LogicalOperator::Or => {
                    if const_value_to_bool(&lhs) {
                        Some(lhs)
                    } else {
                        eval_const_expr(
                            &logical.right,
                            const_inits,
                            const_state,
                            const_values,
                            scoping,
                            scope_is_dynamic,
                            depth + 1,
                        )
                    }
                }
                LogicalOperator::Coalesce => {
                    if !matches!(lhs, ConstValue::Null | ConstValue::Undefined) {
                        Some(lhs)
                    } else {
                        eval_const_expr(
                            &logical.right,
                            const_inits,
                            const_state,
                            const_values,
                            scoping,
                            scope_is_dynamic,
                            depth + 1,
                        )
                    }
                }
            }
        }
        Expression::ConditionalExpression(cond) => {
            let test = eval_const_expr(
                &cond.test,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )?;
            let branch = if const_value_to_bool(&test) {
                &cond.consequent
            } else {
                &cond.alternate
            };
            eval_const_expr(
                branch,
                const_inits,
                const_state,
                const_values,
                scoping,
                scope_is_dynamic,
                depth + 1,
            )
        }
        _ => None,
    }
}

fn eval_binary(op: BinaryOperator, lhs: &ConstValue, rhs: &ConstValue) -> Option<ConstValue> {
    match op {
        BinaryOperator::Addition => match (lhs, rhs) {
            (ConstValue::String(a), b) => {
                let mut s = a.clone();
                s.push_str(&const_value_to_string(b)?);
                Some(ConstValue::String(s))
            }
            (a, ConstValue::String(b)) => {
                let mut s = const_value_to_string(a)?;
                s.push_str(b);
                Some(ConstValue::String(s))
            }
            _ => Some(ConstValue::Number(
                const_value_to_number(lhs)? + const_value_to_number(rhs)?,
            )),
        },
        BinaryOperator::Subtraction => Some(ConstValue::Number(
            const_value_to_number(lhs)? - const_value_to_number(rhs)?,
        )),
        BinaryOperator::Multiplication => Some(ConstValue::Number(
            const_value_to_number(lhs)? * const_value_to_number(rhs)?,
        )),
        BinaryOperator::Division => Some(ConstValue::Number(
            const_value_to_number(lhs)? / const_value_to_number(rhs)?,
        )),
        BinaryOperator::Remainder => Some(ConstValue::Number(
            const_value_to_number(lhs)? % const_value_to_number(rhs)?,
        )),
        BinaryOperator::Exponential => {
            let a = const_value_to_number(lhs)?;
            let b = const_value_to_number(rhs)?;
            // Match ECMAScript Math.pow edge case: (±1)**±Infinity is NaN (Rust returns 1.0).
            let res = if a.abs() == 1.0 && b.is_infinite() {
                f64::NAN
            } else {
                a.powf(b)
            };
            Some(ConstValue::Number(res))
        }
        BinaryOperator::BitwiseOR => {
            let a = js_to_int32(const_value_to_number(lhs)?);
            let b = js_to_int32(const_value_to_number(rhs)?);
            Some(ConstValue::Number(f64::from(a | b)))
        }
        BinaryOperator::BitwiseAnd => {
            let a = js_to_int32(const_value_to_number(lhs)?);
            let b = js_to_int32(const_value_to_number(rhs)?);
            Some(ConstValue::Number(f64::from(a & b)))
        }
        BinaryOperator::BitwiseXOR => {
            let a = js_to_int32(const_value_to_number(lhs)?);
            let b = js_to_int32(const_value_to_number(rhs)?);
            Some(ConstValue::Number(f64::from(a ^ b)))
        }
        BinaryOperator::ShiftLeft => {
            let a = js_to_int32(const_value_to_number(lhs)?);
            let b = js_to_uint32(const_value_to_number(rhs)?) & 0x1f;
            Some(ConstValue::Number(f64::from(a.wrapping_shl(b))))
        }
        BinaryOperator::ShiftRight => {
            let a = js_to_int32(const_value_to_number(lhs)?);
            let b = js_to_uint32(const_value_to_number(rhs)?) & 0x1f;
            Some(ConstValue::Number(f64::from(a.wrapping_shr(b))))
        }
        BinaryOperator::ShiftRightZeroFill => {
            let a = js_to_uint32(const_value_to_number(lhs)?);
            let b = js_to_uint32(const_value_to_number(rhs)?) & 0x1f;
            Some(ConstValue::Number(f64::from(a.wrapping_shr(b))))
        }
        BinaryOperator::StrictEquality => Some(ConstValue::Boolean(strict_eq(lhs, rhs))),
        BinaryOperator::StrictInequality => Some(ConstValue::Boolean(!strict_eq(lhs, rhs))),
        BinaryOperator::LessThan => eval_rel(lhs, rhs, |a, b| a < b, |a, b| a < b),
        BinaryOperator::LessEqualThan => eval_rel(lhs, rhs, |a, b| a <= b, |a, b| a <= b),
        BinaryOperator::GreaterThan => eval_rel(lhs, rhs, |a, b| a > b, |a, b| a > b),
        BinaryOperator::GreaterEqualThan => eval_rel(lhs, rhs, |a, b| a >= b, |a, b| a >= b),
        _ => None,
    }
}

fn strict_eq(lhs: &ConstValue, rhs: &ConstValue) -> bool {
    match (lhs, rhs) {
        (ConstValue::Number(a), ConstValue::Number(b)) => *a == *b,
        (ConstValue::Boolean(a), ConstValue::Boolean(b)) => a == b,
        (ConstValue::String(a), ConstValue::String(b)) => a == b,
        (ConstValue::Null, ConstValue::Null) | (ConstValue::Undefined, ConstValue::Undefined) => {
            true
        }
        _ => false,
    }
}

fn eval_rel(
    lhs: &ConstValue,
    rhs: &ConstValue,
    num_cmp: impl FnOnce(f64, f64) -> bool,
    str_cmp: impl FnOnce(&str, &str) -> bool,
) -> Option<ConstValue> {
    match (lhs, rhs) {
        (ConstValue::String(a), ConstValue::String(b)) => Some(ConstValue::Boolean(str_cmp(a, b))),
        _ => {
            let a = const_value_to_number(lhs)?;
            let b = const_value_to_number(rhs)?;
            Some(ConstValue::Boolean(num_cmp(a, b)))
        }
    }
}

fn const_value_to_bool(val: &ConstValue) -> bool {
    match val {
        ConstValue::Number(n) => *n != 0.0 && !n.is_nan(),
        ConstValue::Boolean(b) => *b,
        ConstValue::String(s) => !s.is_empty(),
        ConstValue::Null | ConstValue::Undefined => false,
    }
}

fn const_value_to_number(val: &ConstValue) -> Option<f64> {
    match val {
        ConstValue::Number(n) => Some(*n),
        ConstValue::Boolean(b) => Some(if *b { 1.0 } else { 0.0 }),
        ConstValue::Null => Some(0.0),
        ConstValue::Undefined => Some(f64::NAN),
        ConstValue::String(_) => None,
    }
}

fn const_value_to_string(val: &ConstValue) -> Option<String> {
    match val {
        ConstValue::String(s) => Some(s.clone()),
        ConstValue::Boolean(b) => Some(if *b { "true" } else { "false" }.to_owned()),
        ConstValue::Null => Some("null".to_owned()),
        ConstValue::Undefined => Some("undefined".to_owned()),
        ConstValue::Number(n) => {
            if n.is_nan() {
                Some("NaN".to_owned())
            } else if n.is_infinite() {
                Some(if n.is_sign_negative() { "-Infinity" } else { "Infinity" }.to_owned())
            } else if *n == 0.0 {
                Some("0".to_owned())
            } else if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 {
                Some(format!("{}", *n as i64))
            } else {
                // Defer fractional/exponential float formatting to runtime for exact ECMA-262 compliance.
                None
            }
        }
    }
}

fn js_to_uint32(n: f64) -> u32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let int = n.trunc();
    let modulo = int.rem_euclid(4_294_967_296.0);
    modulo as u32
}

fn js_to_int32(n: f64) -> i32 {
    js_to_uint32(n) as i32
}

fn is_i32_number(n: f64) -> bool {
    n.is_finite()
        && n.fract() == 0.0
        && n >= f64::from(i32::MIN)
        && n <= f64::from(i32::MAX)
        && !(n == 0.0 && n.is_sign_negative())
}

fn number_primitive_type(n: f64) -> PrimitiveType {
    if is_i32_number(n) {
        PrimitiveType::I32
    } else {
        PrimitiveType::F64
    }
}

fn const_value_primitive_type(val: &ConstValue) -> PrimitiveType {
    match val {
        ConstValue::Number(n) => number_primitive_type(*n),
        _ => PrimitiveType::JsVal,
    }
}

fn join_slot(slot: &mut Option<PrimitiveType>, incoming: PrimitiveType) -> bool {
    let next = match *slot {
        None => incoming,
        Some(cur) => cur.join(incoming),
    };
    if *slot != Some(next) {
        *slot = Some(next);
        true
    } else {
        false
    }
}

fn assignment_result_type(
    op: AssignmentOperator,
    lhs: Option<PrimitiveType>,
    rhs: PrimitiveType,
) -> PrimitiveType {
    match op {
        AssignmentOperator::Assign => rhs,
        AssignmentOperator::BitwiseOR
        | AssignmentOperator::BitwiseAnd
        | AssignmentOperator::BitwiseXOR
        | AssignmentOperator::ShiftLeft
        | AssignmentOperator::ShiftRight => PrimitiveType::I32,
        AssignmentOperator::Subtraction
        | AssignmentOperator::Multiplication
        | AssignmentOperator::Division
        | AssignmentOperator::Remainder
        | AssignmentOperator::Exponential
        | AssignmentOperator::ShiftRightZeroFill => PrimitiveType::F64,
        AssignmentOperator::Addition => match (lhs, rhs) {
            (Some(PrimitiveType::I32 | PrimitiveType::F64), PrimitiveType::I32 | PrimitiveType::F64) => {
                PrimitiveType::F64
            }
            _ => PrimitiveType::JsVal,
        },
        AssignmentOperator::LogicalAnd
        | AssignmentOperator::LogicalOr
        | AssignmentOperator::LogicalNullish => match lhs {
            Some(cur) => cur.join(rhs),
            None => rhs,
        },
    }
}

fn infer_expr_type(
    expr: &Expression<'_>,
    scoping: &Scoping,
    local_types: &[Option<PrimitiveType>],
    const_values: &[Option<ConstValue>],
    depth: usize,
) -> PrimitiveType {
    if depth >= MAX_INFER_DEPTH {
        return PrimitiveType::JsVal;
    }
    match unwrap_ts_and_parens(expr) {
        Expression::NumericLiteral(lit) => number_primitive_type(lit.value),
        Expression::Identifier(ident) => {
            let Some(ref_id) = ident.reference_id.get() else {
                return PrimitiveType::JsVal;
            };
            let reference = scoping.get_reference(ref_id);
            if let Some(sym) = reference.symbol_id() {
                let idx = sym.index();
                if let Some(Some(cv)) = const_values.get(idx) {
                    return const_value_primitive_type(cv);
                }
                return local_types
                    .get(idx)
                    .copied()
                    .flatten()
                    .unwrap_or(PrimitiveType::JsVal);
            }
            match ident.name.as_str() {
                "NaN" | "Infinity" => PrimitiveType::F64,
                _ => PrimitiveType::JsVal,
            }
        }
        Expression::UnaryExpression(unary) => match unary.operator {
            UnaryOperator::BitwiseNot => PrimitiveType::I32,
            UnaryOperator::UnaryPlus => {
                let inner = infer_expr_type(
                    &unary.argument,
                    scoping,
                    local_types,
                    const_values,
                    depth + 1,
                );
                if inner == PrimitiveType::I32 {
                    PrimitiveType::I32
                } else {
                    PrimitiveType::F64
                }
            }
            UnaryOperator::UnaryNegation => {
                if let Expression::NumericLiteral(lit) = unwrap_ts_and_parens(&unary.argument) {
                    number_primitive_type(-lit.value)
                } else {
                    PrimitiveType::F64
                }
            }
            _ => PrimitiveType::JsVal,
        },
        Expression::BinaryExpression(bin) => match bin.operator {
            BinaryOperator::BitwiseOR
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseXOR
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight => PrimitiveType::I32,
            BinaryOperator::ShiftRightZeroFill
            | BinaryOperator::Subtraction
            | BinaryOperator::Multiplication
            | BinaryOperator::Division
            | BinaryOperator::Remainder
            | BinaryOperator::Exponential => PrimitiveType::F64,
            BinaryOperator::Addition => {
                let lhs = infer_expr_type(
                    &bin.left,
                    scoping,
                    local_types,
                    const_values,
                    depth + 1,
                );
                let rhs = infer_expr_type(
                    &bin.right,
                    scoping,
                    local_types,
                    const_values,
                    depth + 1,
                );
                match (lhs, rhs) {
                    (
                        PrimitiveType::I32 | PrimitiveType::F64,
                        PrimitiveType::I32 | PrimitiveType::F64,
                    ) => PrimitiveType::F64,
                    _ => PrimitiveType::JsVal,
                }
            }
            _ => PrimitiveType::JsVal,
        },
        Expression::ConditionalExpression(cond) => {
            let a = infer_expr_type(
                &cond.consequent,
                scoping,
                local_types,
                const_values,
                depth + 1,
            );
            let b = infer_expr_type(
                &cond.alternate,
                scoping,
                local_types,
                const_values,
                depth + 1,
            );
            a.join(b)
        }
        Expression::SequenceExpression(seq) => seq.expressions.last().map_or(
            PrimitiveType::JsVal,
            |last| {
                infer_expr_type(
                    last,
                    scoping,
                    local_types,
                    const_values,
                    depth + 1,
                )
            },
        ),
        Expression::AssignmentExpression(assign) => {
            let rhs = infer_expr_type(
                &assign.right,
                scoping,
                local_types,
                const_values,
                depth + 1,
            );
            let lhs = match &assign.left {
                AssignmentTarget::AssignmentTargetIdentifier(ident) => {
                    resolve_ident_symbol(ident, scoping)
                        .and_then(|idx| local_types.get(idx).copied().flatten())
                }
                _ => None,
            };
            assignment_result_type(assign.operator, lhs, rhs)
        }
        Expression::UpdateExpression(_) => PrimitiveType::F64,
        _ => PrimitiveType::JsVal,
    }
}

fn infer_function_return_type(
    body_stmts: Option<&[Statement<'_>]>,
    is_expression_arrow: bool,
    scoping: &Scoping,
    local_types: &[Option<PrimitiveType>],
    const_values: &[Option<ConstValue>],
) -> PrimitiveType {
    let Some(stmts) = body_stmts else {
        return PrimitiveType::JsVal;
    };
    if is_expression_arrow {
        if let Some(Statement::ExpressionStatement(expr_stmt)) = stmts.first() {
            return infer_expr_type(
                &expr_stmt.expression,
                scoping,
                local_types,
                const_values,
                0,
            );
        }
        return PrimitiveType::JsVal;
    }
    // Only infer a non-JsVal return type when every path clearly terminates in a typed return.
    let mut acc: Option<PrimitiveType> = None;
    let mut always_returns = false;
    for stmt in stmts {
        collect_returns_in_stmt(
            stmt,
            scoping,
            local_types,
            const_values,
            &mut acc,
            0,
        );
        if stmt_definitely_returns(stmt) {
            always_returns = true;
        }
    }
    if !always_returns {
        return PrimitiveType::JsVal;
    }
    acc.unwrap_or(PrimitiveType::JsVal)
}

fn stmt_definitely_returns(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
        Statement::BlockStatement(block) => block.body.iter().any(stmt_definitely_returns),
        Statement::IfStatement(if_stmt) => {
            stmt_definitely_returns(&if_stmt.consequent)
                && if_stmt
                    .alternate
                    .as_ref()
                    .is_some_and(stmt_definitely_returns)
        }
        _ => false,
    }
}

fn collect_returns_in_stmt(
    stmt: &Statement<'_>,
    scoping: &Scoping,
    local_types: &[Option<PrimitiveType>],
    const_values: &[Option<ConstValue>],
    acc: &mut Option<PrimitiveType>,
    depth: usize,
) {
    if depth >= MAX_INFER_DEPTH || *acc == Some(PrimitiveType::JsVal) {
        return;
    }
    match stmt {
        Statement::ReturnStatement(ret) => {
            let ty = ret.argument.as_ref().map_or(PrimitiveType::JsVal, |arg| {
                infer_expr_type(arg, scoping, local_types, const_values, 0)
            });
            join_slot(acc, ty);
        }
        Statement::BlockStatement(block) => {
            for s in &block.body {
                collect_returns_in_stmt(
                    s,
                    scoping,
                    local_types,
                    const_values,
                            acc,
                    depth + 1,
                );
            }
        }
        Statement::IfStatement(if_stmt) => {
            collect_returns_in_stmt(
                &if_stmt.consequent,
                scoping,
                local_types,
                const_values,
                    acc,
                depth + 1,
            );
            if let Some(alt) = &if_stmt.alternate {
                collect_returns_in_stmt(
                    alt,
                    scoping,
                    local_types,
                    const_values,
                            acc,
                    depth + 1,
                );
            }
        }
        Statement::ForStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::ForInStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::ForOfStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::WhileStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::DoWhileStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::SwitchStatement(s) => {
            for case in &s.cases {
                for cs in &case.consequent {
                    collect_returns_in_stmt(
                        cs,
                        scoping,
                        local_types,
                        const_values,
                                    acc,
                        depth + 1,
                    );
                }
            }
        }
        Statement::LabeledStatement(s) => collect_returns_in_stmt(
            &s.body,
            scoping,
            local_types,
            const_values,
            acc,
            depth + 1,
        ),
        Statement::TryStatement(s) => {
            for bs in &s.block.body {
                collect_returns_in_stmt(
                    bs,
                    scoping,
                    local_types,
                    const_values,
                            acc,
                    depth + 1,
                );
            }
            if let Some(handler) = &s.handler {
                for hs in &handler.body.body {
                    collect_returns_in_stmt(
                        hs,
                        scoping,
                        local_types,
                        const_values,
                                    acc,
                        depth + 1,
                    );
                }
            }
            if let Some(finalizer) = &s.finalizer {
                for fs in &finalizer.body {
                    collect_returns_in_stmt(
                        fs,
                        scoping,
                        local_types,
                        const_values,
                                    acc,
                        depth + 1,
                    );
                }
            }
        }
        _ => {}
    }
}

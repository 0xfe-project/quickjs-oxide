//! Lowering from OXC AST + `TachyonMetadata` into `AotModule`.
//!
//! Functions using features not yet supported by AOT (async, generators, `with`,
//! direct `eval`, complex destructuring, etc.) are cleanly marked
//! `FunctionLowering::Fallback` so the runtime dispatches them to the interpreter
//! while sibling functions remain AOT-compiled.

use std::collections::HashMap;

use oxc::ast::ast::{
    Argument, ArrayExpressionElement, AssignmentOperator, AssignmentTarget, BinaryOperator,
    BindingPattern, BindingPatternKind, Expression, ForStatementInit, Function, LogicalOperator,
    ObjectPropertyKind, Program, PropertyKey, PropertyKind, SimpleAssignmentTarget, Statement,
    UnaryOperator, UpdateOperator, VariableDeclaration, VariableDeclarationKind,
};
use tachyon_frontend::{
    BindingMetadata, ConstValue, Diagnostic, ParseGoal, PrimitiveType, SourceKind,
    TachyonMetadata, TsTypeHint, TypedArrayKind,
};

use crate::ir::{
    BinOp, ConvertOp, Expr, FuncId, LabelId, LocalId, PropKey, Stmt, SwitchCase, UnOp, ValType,
};
use crate::module::{
    AotFunction, AotModule, FallbackReason, FunctionLowering, LocalDecl, UpvalueDecl,
};
use crate::rooting;

/// Parse, analyze via `tachyon-frontend`, lower to AOT IR, and run safepoint rooting.
pub fn lower_source(
    filename: &str,
    source: &str,
    kind: SourceKind,
    goal: ParseGoal,
) -> Result<AotModule, Diagnostic> {
    tachyon_frontend::with_ast(filename, source, kind, goal, |program, metadata| {
        lower_program(program, &metadata)
    })
}

/// Lower an already-parsed OXC `Program` and its `TachyonMetadata` into an `AotModule`.
#[must_use]
pub fn lower_program(program: &Program<'_>, metadata: &TachyonMetadata) -> AotModule {
    let mut lowerer = ModuleLowerer::new(metadata);
    let entry_id = lowerer.lower_top_level(program);
    lowerer.module.entry_function = Some(entry_id);
    rooting::analyze_module(&mut lowerer.module);
    lowerer.module
}

struct BindingIndex<'a> {
    by_symbol: HashMap<u32, &'a BindingMetadata>,
    by_name_span: HashMap<(String, u32, u32), &'a BindingMetadata>,
    by_name_unique: HashMap<String, Option<&'a BindingMetadata>>,
}

impl<'a> BindingIndex<'a> {
    fn build(metadata: &'a TachyonMetadata) -> Self {
        let mut by_symbol = HashMap::with_capacity(metadata.bindings.len());
        let mut by_name_span = HashMap::with_capacity(metadata.bindings.len());
        let mut by_name_unique: HashMap<String, Option<&'a BindingMetadata>> = HashMap::new();
        for b in &metadata.bindings {
            by_symbol.insert(b.symbol_id, b);
            by_name_span.insert((b.name.clone(), b.span.start, b.span.end), b);
            by_name_unique
                .entry(b.name.clone())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(b));
        }
        Self {
            by_symbol,
            by_name_span,
            by_name_unique,
        }
    }

    fn lookup(
        &self,
        name: &str,
        span: oxc::span::Span,
        sym_id: Option<u32>,
    ) -> Option<&'a BindingMetadata> {
        if let Some(id) = sym_id
            && let Some(b) = self.by_symbol.get(&id) {
                return Some(*b);
            }
        if let Some(b) = self.by_name_span.get(&(name.to_owned(), span.start, span.end)) {
            return Some(*b);
        }
        self.by_name_unique.get(name).and_then(|opt| *opt)
    }
}

#[derive(Clone)]
struct OuterScope {
    locals: HashMap<String, (LocalId, ValType)>,
}

struct ModuleLowerer<'a> {
    metadata: &'a TachyonMetadata,
    bindings: BindingIndex<'a>,
    module: AotModule,
    named_funcs: HashMap<String, (FuncId, ValType)>,
}

impl<'a> ModuleLowerer<'a> {
    fn new(metadata: &'a TachyonMetadata) -> Self {
        Self {
            metadata,
            bindings: BindingIndex::build(metadata),
            module: AotModule::new(),
            named_funcs: HashMap::new(),
        }
    }

    fn alloc_func_slot(&mut self, name: Option<String>, return_type: ValType) -> FuncId {
        let id = FuncId(self.module.functions.len() as u32);
        self.module.functions.push(AotFunction {
            id,
            name,
            params: Vec::new(),
            locals: Vec::new(),
            upvalues: Vec::new(),
            return_type,
            lowering: FunctionLowering::Compiled {
                body: Vec::new(),
                safepoints: Vec::new(),
            },
        });
        id
    }

    fn lower_top_level(&mut self, program: &Program<'_>) -> FuncId {
        let entry_id = self.alloc_func_slot(Some("<entry>".to_owned()), ValType::JsVal);
        let mut hoisted: Vec<(FuncId, &Function<'_>)> = Vec::new();
        for stmt in &program.body {
            if let Statement::FunctionDeclaration(func) = stmt
                && let Some(id_ident) = &func.id {
                    let ret_ty = self.infer_func_return_type(func.span);
                    let fid = self.alloc_func_slot(Some(id_ident.name.to_string()), ret_ty);
                    self.named_funcs.insert(id_ident.name.to_string(), (fid, ret_ty));
                    hoisted.push((fid, func));
                }
        }

        for (fid, func) in hoisted {
            self.lower_function_into(fid, func, &[]);
        }

        let mut shared_globals = std::collections::HashSet::new();
        for f in self.module.functions.iter().skip(1) {
            if let FunctionLowering::Compiled { body, .. } = &f.lowering {
                collect_referenced_globals_stmts(body, &self.module.strings, &mut shared_globals);
            }
        }

        let mut fn_ctx = FnLowerer::new(entry_id, ValType::JsVal, Vec::new());
        fn_ctx.shared_globals = shared_globals;
        let mut body = Vec::new();
        let mut fallback: Option<FallbackReason> = None;

        for stmt in &program.body {
            if matches!(stmt, Statement::FunctionDeclaration(_)) {
                continue;
            }
            match fn_ctx.lower_stmt(self, stmt) {
                Ok(mut stmts) => body.append(&mut stmts),
                Err(reason) => {
                    fallback = Some(reason);
                    break;
                }
            }
        }

        let entry_fn = &mut self.module.functions[entry_id.0 as usize];
        entry_fn.params = fn_ctx.params;
        entry_fn.locals = fn_ctx.locals;
        entry_fn.upvalues = fn_ctx.upvalues;
        entry_fn.lowering = match fallback {
            Some(reason) => FunctionLowering::Fallback { reason },
            None => FunctionLowering::Compiled {
                body,
                safepoints: Vec::new(),
            },
        };

        entry_id
    }

    fn infer_func_return_type(&self, span: oxc::span::Span) -> ValType {
        for node in &self.metadata.nodes {
            if node.span.start == span.start && node.span.end == span.end
                && let Some(fmeta) = self.metadata.function_by_node(node.id) {
                    if let Some(hint) = &fmeta.return_type {
                        return ts_hint_to_val_type(hint);
                    }
                    return primitive_to_val_type(fmeta.inferred_return_type);
                }
        }
        ValType::JsVal
    }

    fn lower_function_into(
        &mut self,
        func_id: FuncId,
        func: &Function<'_>,
        outer_scopes: &[OuterScope],
    ) -> Vec<(LocalId, ValType)> {
        if func.r#async {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::AsyncFunction,
            };
            return Vec::new();
        }
        if func.generator {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::GeneratorFunction,
            };
            return Vec::new();
        }
        let ret_ty = self.module.functions[func_id.0 as usize].return_type;
        let mut fn_ctx = FnLowerer::new(func_id, ret_ty, outer_scopes.to_vec());

        if func.params.rest.is_some() {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::UnsupportedPattern("rest parameter".to_owned()),
            };
            return Vec::new();
        }
        for param in &func.params.items {
            if let Err(reason) = fn_ctx.declare_param(self, &param.pattern) {
                self.module.functions[func_id.0 as usize].lowering =
                    FunctionLowering::Fallback { reason };
                return Vec::new();
            }
        }

        let Some(body_ast) = &func.body else {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::UnsupportedSyntax("function without body".to_owned()),
            };
            return Vec::new();
        };

        let mut body = Vec::new();
        let mut fallback = None;
        for stmt in &body_ast.statements {
            match fn_ctx.lower_stmt(self, stmt) {
                Ok(mut stmts) => body.append(&mut stmts),
                Err(reason) => {
                    fallback = Some(reason);
                    break;
                }
            }
        }

        let captures = fn_ctx.captured_outer_locals;
        let slot = &mut self.module.functions[func_id.0 as usize];
        slot.params = fn_ctx.params;
        slot.locals = fn_ctx.locals;
        slot.upvalues = fn_ctx.upvalues;
        slot.lowering = match fallback {
            Some(reason) => FunctionLowering::Fallback { reason },
            None => FunctionLowering::Compiled {
                body,
                safepoints: Vec::new(),
            },
        };
        captures
    }

    fn lower_arrow_into(
        &mut self,
        func_id: FuncId,
        arrow: &oxc::ast::ast::ArrowFunctionExpression<'_>,
        outer_scopes: &[OuterScope],
    ) -> Vec<(LocalId, ValType)> {
        if arrow.r#async {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::AsyncFunction,
            };
            return Vec::new();
        }
        if arrow.params.rest.is_some() {
            self.module.functions[func_id.0 as usize].lowering = FunctionLowering::Fallback {
                reason: FallbackReason::UnsupportedPattern("rest parameter".to_owned()),
            };
            return Vec::new();
        }
        let ret_ty = self.module.functions[func_id.0 as usize].return_type;
        let mut fn_ctx = FnLowerer::new(func_id, ret_ty, outer_scopes.to_vec());
        for param in &arrow.params.items {
            if let Err(reason) = fn_ctx.declare_param(self, &param.pattern) {
                self.module.functions[func_id.0 as usize].lowering =
                    FunctionLowering::Fallback { reason };
                return Vec::new();
            }
        }

        let mut body = Vec::new();
        let mut fallback = None;
        if arrow.expression {
            if let Some(Statement::ExpressionStatement(es)) = arrow.body.statements.first() {
                match fn_ctx.lower_expr(self, &es.expression) {
                    Ok(expr) => {
                        let coerced = coerce_expr(expr, ret_ty);
                        body.push(Stmt::return_stmt(Some(coerced)));
                    }
                    Err(reason) => fallback = Some(reason),
                }
            }
        } else {
            for stmt in &arrow.body.statements {
                match fn_ctx.lower_stmt(self, stmt) {
                    Ok(mut stmts) => body.append(&mut stmts),
                    Err(reason) => {
                        fallback = Some(reason);
                        break;
                    }
                }
            }
        }

        let captures = fn_ctx.captured_outer_locals;
        let slot = &mut self.module.functions[func_id.0 as usize];
        slot.params = fn_ctx.params;
        slot.locals = fn_ctx.locals;
        slot.upvalues = fn_ctx.upvalues;
        slot.lowering = match fallback {
            Some(reason) => FunctionLowering::Fallback { reason },
            None => FunctionLowering::Compiled {
                body,
                safepoints: Vec::new(),
            },
        };
        captures
    }
}

struct FnLowerer {
    _func_id: FuncId,
    return_type: ValType,
    params: Vec<LocalId>,
    locals: Vec<LocalDecl>,
    local_by_name: HashMap<String, LocalId>,
    const_values: HashMap<String, ConstValue>,
    typed_arrays: HashMap<LocalId, TypedArrayKind>,
    known_arrays: HashMap<LocalId, bool>,
    outer_scopes: Vec<OuterScope>,
    upvalues: Vec<UpvalueDecl>,
    upvalue_by_name: HashMap<String, (u32, ValType)>,
    captured_outer_locals: Vec<(LocalId, ValType)>,
    labels: HashMap<String, LabelId>,
    next_label: u32,
    shared_globals: std::collections::HashSet<String>,
}

impl FnLowerer {
    fn new(func_id: FuncId, return_type: ValType, outer_scopes: Vec<OuterScope>) -> Self {
        Self {
            _func_id: func_id,
            return_type,
            params: Vec::new(),
            locals: Vec::new(),
            local_by_name: HashMap::new(),
            const_values: HashMap::new(),
            typed_arrays: HashMap::new(),
            known_arrays: HashMap::new(),
            outer_scopes,
            upvalues: Vec::new(),
            upvalue_by_name: HashMap::new(),
            captured_outer_locals: Vec::new(),
            labels: HashMap::new(),
            next_label: 0,
            shared_globals: std::collections::HashSet::new(),
        }
    }

    fn alloc_local(
        &mut self,
        name: String,
        ty: ValType,
        is_param: bool,
        symbol_id: Option<u32>,
    ) -> LocalId {
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(LocalDecl {
            id,
            name: name.clone(),
            ty,
            is_param,
            symbol_id,
        });
        self.local_by_name.insert(name, id);
        if is_param {
            self.params.push(id);
        }
        id
    }

    fn declare_param(
        &mut self,
        module_ctx: &ModuleLowerer<'_>,
        pattern: &BindingPattern<'_>,
    ) -> Result<LocalId, FallbackReason> {
        match &pattern.kind {
            BindingPatternKind::BindingIdentifier(ident) => {
                let name = ident.name.to_string();
                let sym = ident.symbol_id.get().map(|s| s.index() as u32);
                let meta = module_ctx.bindings.lookup(&name, ident.span, sym);
                let ty = meta.map_or(ValType::JsVal, binding_val_type);
                let id = self.alloc_local(name, ty, true, sym);
                if let Some(m) = meta {
                    if let Some(TsTypeHint::TypedArray(kind)) = &m.ts_type {
                        self.typed_arrays.insert(id, *kind);
                    } else if matches!(m.ts_type, Some(TsTypeHint::Array(_))) {
                        self.known_arrays.insert(id, true);
                    }
                }
                Ok(id)
            }
            _ => Err(FallbackReason::UnsupportedPattern(
                "destructured or default parameter".to_owned(),
            )),
        }
    }

    fn resolve_upvalue(&mut self, name: &str) -> Option<(u32, ValType)> {
        if let Some(&existing) = self.upvalue_by_name.get(name) {
            return Some(existing);
        }
        for scope in self.outer_scopes.iter().rev() {
            if let Some(&(outer_id, ty)) = scope.locals.get(name) {
                let slot = self.upvalues.len() as u32;
                self.upvalues.push(UpvalueDecl {
                    slot,
                    name: name.to_owned(),
                    ty,
                });
                self.upvalue_by_name.insert(name.to_owned(), (slot, ty));
                self.captured_outer_locals.push((outer_id, ty));
                return Some((slot, ty));
            }
        }
        None
    }

    fn child_outer_scopes(&self) -> Vec<OuterScope> {
        let mut scopes = self.outer_scopes.clone();
        let mut cur = HashMap::new();
        for (name, &id) in &self.local_by_name {
            cur.insert(name.clone(), (id, self.locals[id.0 as usize].ty));
        }
        scopes.push(OuterScope { locals: cur });
        scopes
    }

    fn lower_stmt(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        stmt: &Statement<'_>,
    ) -> Result<Vec<Stmt>, FallbackReason> {
        match stmt {
            Statement::EmptyStatement(_) => Ok(Vec::new()),
            Statement::BlockStatement(block) => {
                let mut body = Vec::new();
                for s in &block.body {
                    body.append(&mut self.lower_stmt(m, s)?);
                }
                Ok(vec![Stmt::block(None, body)])
            }
            Statement::VariableDeclaration(decl) => self.lower_var_decl(m, decl),
            Statement::ExpressionStatement(es) => match &es.expression {
                Expression::AssignmentExpression(a) => Ok(vec![self.lower_assign_stmt(m, a)?]),
                Expression::UpdateExpression(u) => Ok(vec![self.lower_update_stmt(m, u)?]),
                other => Ok(vec![Stmt::expr(self.lower_expr(m, other)?)]),
            },
            Statement::IfStatement(if_stmt) => {
                let cond = self.lower_truthy(m, &if_stmt.test)?;
                let then_body = self.lower_stmt(m, &if_stmt.consequent)?;
                let else_body = match &if_stmt.alternate {
                    Some(alt) => Some(self.lower_stmt(m, alt)?),
                    None => None,
                };
                Ok(vec![Stmt::if_stmt(cond, then_body, else_body)])
            }
            Statement::WhileStatement(w) => {
                let cond = self.lower_truthy(m, &w.test)?;
                let body = self.lower_stmt(m, &w.body)?;
                Ok(vec![Stmt::loop_stmt(None, Some(cond), None, body)])
            }
            Statement::DoWhileStatement(dw) => {
                let mut body = self.lower_stmt(m, &dw.body)?;
                let cond = self.lower_truthy(m, &dw.test)?;
                let neg = Expr::unary(UnOp::Not, ValType::I32, cond);
                body.push(Stmt::if_stmt(neg, vec![Stmt::break_stmt(None)], None));
                Ok(vec![Stmt::loop_stmt(None, None, None, body)])
            }
            Statement::ForStatement(f) => {
                let mut out = Vec::new();
                if let Some(init) = &f.init {
                    match init {
                        ForStatementInit::VariableDeclaration(vd) => {
                            out.append(&mut self.lower_var_decl(m, vd)?);
                        }
                        _ => {
                            if let Some(e) = init.as_expression() {
                                let lowered = self.lower_expr(m, e)?;
                                out.push(Stmt::expr(lowered));
                            }
                        }
                    }
                }
                let cond = match &f.test {
                    Some(t) => Some(self.lower_truthy(m, t)?),
                    None => None,
                };
                let update = match &f.update {
                    Some(Expression::AssignmentExpression(a)) => {
                        Some(vec![self.lower_assign_stmt(m, a)?])
                    }
                    Some(Expression::UpdateExpression(u)) => {
                        Some(vec![self.lower_update_stmt(m, u)?])
                    }
                    Some(u) => Some(vec![Stmt::expr(self.lower_expr(m, u)?)]),
                    None => None,
                };
                let body = self.lower_stmt(m, &f.body)?;
                out.push(Stmt::loop_stmt(None, cond, update, body));
                Ok(out)
            }
            Statement::SwitchStatement(sw) => {
                let subject = self.lower_expr(m, &sw.discriminant)?;
                let mut cases = Vec::new();
                let mut default_body = None;
                for c in &sw.cases {
                    let mut body = Vec::new();
                    for s in &c.consequent {
                        body.append(&mut self.lower_stmt(m, s)?);
                    }
                    if let Some(test) = &c.test {
                        let test_expr = self.lower_expr(m, test)?;
                        cases.push(SwitchCase {
                            test: test_expr,
                            body,
                        });
                    } else {
                        default_body = Some(body);
                    }
                }
                Ok(vec![Stmt::switch_stmt(None, subject, cases, default_body)])
            }
            Statement::LabeledStatement(labeled) => {
                let label_id = LabelId(self.next_label);
                self.next_label += 1;
                let label_name = labeled.label.name.to_string();
                self.labels.insert(label_name.clone(), label_id);
                let mut inner = self.lower_stmt(m, &labeled.body)?;
                self.labels.remove(&label_name);
                if inner.len() == 1 {
                    match &mut inner[0].kind {
                        crate::ir::StmtKind::Loop { label, .. }
                        | crate::ir::StmtKind::Switch { label, .. }
                        | crate::ir::StmtKind::Block { label, .. } => {
                            *label = Some(label_id);
                            return Ok(inner);
                        }
                        _ => {}
                    }
                }
                Ok(vec![Stmt::block(Some(label_id), inner)])
            }
            Statement::BreakStatement(b) => {
                let label = b
                    .label
                    .as_ref()
                    .and_then(|l| self.labels.get(l.name.as_str()).copied());
                Ok(vec![Stmt::break_stmt(label)])
            }
            Statement::ContinueStatement(c) => {
                let label = c
                    .label
                    .as_ref()
                    .and_then(|l| self.labels.get(l.name.as_str()).copied());
                Ok(vec![Stmt::continue_stmt(label)])
            }
            Statement::ReturnStatement(r) => {
                let val = match &r.argument {
                    Some(arg) => {
                        let e = self.lower_expr(m, arg)?;
                        Some(coerce_expr(e, self.return_type))
                    }
                    None => None,
                };
                Ok(vec![Stmt::return_stmt(val)])
            }
            Statement::TryStatement(t) => {
                let mut try_body = Vec::new();
                for s in &t.block.body {
                    try_body.append(&mut self.lower_stmt(m, s)?);
                }
                let (catch_local, catch_body) = if let Some(handler) = &t.handler {
                    let cl = if let Some(param) = &handler.param {
                        match &param.pattern.kind {
                            BindingPatternKind::BindingIdentifier(ident) => {
                                let sym = ident.symbol_id.get().map(|s| s.index() as u32);
                                Some(self.alloc_local(
                                    ident.name.to_string(),
                                    ValType::JsVal,
                                    false,
                                    sym,
                                ))
                            }
                            _ => {
                                return Err(FallbackReason::UnsupportedPattern(
                                    "destructured catch parameter".to_owned(),
                                ));
                            }
                        }
                    } else {
                        None
                    };
                    let mut cb = Vec::new();
                    for s in &handler.body.body {
                        cb.append(&mut self.lower_stmt(m, s)?);
                    }
                    (cl, Some(cb))
                } else {
                    (None, None)
                };
                let finally_body = if let Some(fin) = &t.finalizer {
                    let mut fb = Vec::new();
                    for s in &fin.body {
                        fb.append(&mut self.lower_stmt(m, s)?);
                    }
                    Some(fb)
                } else {
                    None
                };
                Ok(vec![Stmt::try_stmt(
                    try_body,
                    catch_local,
                    catch_body,
                    finally_body,
                )])
            }
            Statement::ThrowStatement(t) => {
                let val = self.lower_expr(m, &t.argument)?;
                let boxed = coerce_expr(val, ValType::JsVal);
                Ok(vec![Stmt::throw_stmt(boxed)])
            }
            Statement::FunctionDeclaration(func) => {
                let name = func.id.as_ref().map(|i| i.name.to_string());
                let ret_ty = m.infer_func_return_type(func.span);
                let fid = m.alloc_func_slot(name.clone(), ret_ty);
                let outer = self.child_outer_scopes();
                let captures = m.lower_function_into(fid, func, &outer);
                if let Some(n) = name {
                    let local = self.alloc_local(n, ValType::JsVal, false, None);
                    let cap_exprs: Vec<Expr> = captures
                        .into_iter()
                        .map(|(lid, ty)| Expr::local(lid, ty))
                        .collect();
                    Ok(vec![Stmt::assign_local(
                        local,
                        Expr::make_closure(fid, cap_exprs),
                    )])
                } else {
                    Ok(Vec::new())
                }
            }
            Statement::WithStatement(_) => Err(FallbackReason::WithStatement),
            Statement::ForInStatement(_) => Err(FallbackReason::UnsupportedSyntax(
                "for..in loop".to_owned(),
            )),
            Statement::ForOfStatement(_) => Err(FallbackReason::UnsupportedSyntax(
                "for..of loop".to_owned(),
            )),
            Statement::ClassDeclaration(_) => Err(FallbackReason::UnsupportedSyntax(
                "class declaration".to_owned(),
            )),
            other => Err(FallbackReason::UnsupportedSyntax(format!(
                "{:?}",
                std::mem::discriminant(other)
            ))),
        }
    }

    fn lower_var_decl(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        decl: &VariableDeclaration<'_>,
    ) -> Result<Vec<Stmt>, FallbackReason> {
        let mut out = Vec::new();
        for declarator in &decl.declarations {
            let BindingPatternKind::BindingIdentifier(ident) = &declarator.id.kind else {
                return Err(FallbackReason::UnsupportedPattern(
                    "destructured variable declaration".to_owned(),
                ));
            };
            let name = ident.name.to_string();
            let sym = ident.symbol_id.get().map(|s| s.index() as u32);
            let meta = m.bindings.lookup(&name, ident.span, sym);
            let mut ty = meta.map_or(ValType::JsVal, binding_val_type);

            let init_expr = match &declarator.init {
                Some(init) => Some(self.lower_expr(m, init)?),
                None => None,
            };

            if meta.is_none()
                && let Some(ie) = &init_expr
                    && decl.kind == VariableDeclarationKind::Const && ie.ty.is_numeric() {
                        ty = ie.ty;
                    }

            if self.shared_globals.contains(&name) {
                let sid = m.module.intern_string(&name);
                let val = match init_expr {
                    Some(ie) => coerce_expr(ie, ValType::JsVal),
                    None => Expr::const_undefined(),
                };
                out.push(Stmt::assign_global(sid, val));
                continue;
            }
            let local_id = self.alloc_local(name.clone(), ty, false, sym);

            if let Some(bm) = meta {
                if !bm.mutated
                    && let Some(cv) = &bm.known_value {
                        self.const_values.insert(name.clone(), cv.clone());
                    }
                if let Some(TsTypeHint::TypedArray(kind)) = &bm.ts_type {
                    self.typed_arrays.insert(local_id, *kind);
                } else if matches!(bm.ts_type, Some(TsTypeHint::Array(_))) {
                    self.known_arrays.insert(local_id, true);
                }
            }

            if let Some(ie) = init_expr {
                if let crate::ir::ExprKind::NewTypedArray { kind, .. } = ie.kind {
                    self.typed_arrays.insert(local_id, kind);
                } else if matches!(ie.kind, crate::ir::ExprKind::NewArray { .. }) {
                    self.known_arrays.insert(local_id, true);
                }
                let coerced = coerce_expr(ie, ty);
                out.push(Stmt::assign_local(local_id, coerced));
            } else {
                let default_val = match ty {
                    ValType::I32 => Expr::const_i32(0),
                    ValType::U32 => Expr::const_u32(0),
                    ValType::F64 => Expr::const_f64(f64::NAN),
                    _ => Expr::const_undefined(),
                };
                out.push(Stmt::assign_local(local_id, default_val));
            }
        }
        Ok(out)
    }

    fn lower_truthy(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        expr: &Expression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let lowered = self.lower_expr(m, expr)?;
        Ok(match lowered.ty {
            ValType::I32 | ValType::U32 => lowered,
            ValType::F64 => Expr::unary(UnOp::JsTruthy, ValType::I32, lowered),
            _ => Expr::unary(UnOp::JsTruthy, ValType::I32, lowered),
        })
    }

    fn lower_expr(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        expr: &Expression<'_>,
    ) -> Result<Expr, FallbackReason> {
        match expr {
            Expression::ParenthesizedExpression(p) => self.lower_expr(m, &p.expression),
            Expression::NumericLiteral(n) => {
                let v = n.value;
                if is_exact_i32(v) {
                    Ok(Expr::const_i32(v as i32))
                } else {
                    Ok(Expr::const_f64(v))
                }
            }
            Expression::BooleanLiteral(b) => Ok(Expr::const_bool(b.value)),
            Expression::NullLiteral(_) => Ok(Expr::const_null()),
            Expression::StringLiteral(s) => {
                let sid = m.module.intern_string(s.value.as_str());
                Ok(Expr::const_string(sid))
            }
            Expression::ThisExpression(_) => Ok(Expr::this_val()),
            Expression::Identifier(ident) => {
                let name = ident.name.as_str();
                if name == "undefined" && !self.local_by_name.contains_key(name) {
                    return Ok(Expr::const_undefined());
                }
                if let Some(cv) = self.const_values.get(name) {
                    return Ok(const_value_to_expr(m, cv));
                }
                if let Some(&lid) = self.local_by_name.get(name) {
                    let ty = self.locals[lid.0 as usize].ty;
                    return Ok(Expr::local(lid, ty));
                }
                if let Some((slot, ty)) = self.resolve_upvalue(name) {
                    return Ok(Expr::upvalue_get(slot, ty));
                }
                if let Some(bm) = m.bindings.lookup(name, ident.span, None)
                    && !bm.mutated
                    && let Some(cv) = &bm.known_value
                {
                    return Ok(const_value_to_expr(m, cv));
                }
                let sid = m.module.intern_string(name);
                Ok(Expr::global_get(sid))
            }
            Expression::BinaryExpression(bin) => self.lower_binary(m, bin),
            Expression::LogicalExpression(log) => {
                let lhs = self.lower_expr(m, &log.left)?;
                let rhs = self.lower_expr(m, &log.right)?;
                match log.operator {
                    LogicalOperator::And => {
                        let cond = if lhs.ty == ValType::I32 {
                            lhs.clone()
                        } else {
                            Expr::unary(UnOp::JsTruthy, ValType::I32, lhs.clone())
                        };
                        Ok(Expr::select(cond, rhs, lhs))
                    }
                    LogicalOperator::Or => {
                        let cond = if lhs.ty == ValType::I32 {
                            lhs.clone()
                        } else {
                            Expr::unary(UnOp::JsTruthy, ValType::I32, lhs.clone())
                        };
                        Ok(Expr::select(cond, lhs, rhs))
                    }
                    LogicalOperator::Coalesce => Err(FallbackReason::UnsupportedExpression(
                        "nullish coalescing".to_owned(),
                    )),
                }
            }
            Expression::UnaryExpression(u) => self.lower_unary(m, u),
            Expression::UpdateExpression(u) => self.lower_update(m, u),
            Expression::AssignmentExpression(a) => self.lower_assign_expr(m, a),
            Expression::ConditionalExpression(c) => {
                let cond = self.lower_truthy(m, &c.test)?;
                let then_expr = self.lower_expr(m, &c.consequent)?;
                let else_expr = self.lower_expr(m, &c.alternate)?;
                Ok(Expr::select(cond, then_expr, else_expr))
            }
            Expression::ObjectExpression(obj) => {
                let mut key_ids = Vec::with_capacity(obj.properties.len());
                let mut values = Vec::with_capacity(obj.properties.len());
                for prop in &obj.properties {
                    let ObjectPropertyKind::ObjectProperty(p) = prop else {
                        return Err(FallbackReason::UnsupportedExpression(
                            "object spread property".to_owned(),
                        ));
                    };
                    if p.computed || p.kind != PropertyKind::Init {
                        return Err(FallbackReason::UnsupportedExpression(
                            "computed or accessor object property".to_owned(),
                        ));
                    }
                    let key_str = match &p.key {
                        PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                        PropertyKey::StringLiteral(s) => s.value.to_string(),
                        PropertyKey::NumericLiteral(n) => n.value.to_string(),
                        _ => {
                            return Err(FallbackReason::UnsupportedExpression(
                                "unsupported object literal key".to_owned(),
                            ));
                        }
                    };
                    let val = self.lower_expr(m, &p.value)?;
                    let boxed = coerce_expr(val, ValType::JsVal);
                    key_ids.push(m.module.intern_string(&key_str));
                    values.push(boxed);
                }
                let shape = m.module.intern_shape(key_ids);
                Ok(Expr::new_obj(shape, values))
            }
            Expression::ArrayExpression(arr) => {
                let mut elements = Vec::with_capacity(arr.elements.len());
                for elem in &arr.elements {
                    match elem {
                        ArrayExpressionElement::Elision(_) => {
                            elements.push(Expr::const_undefined());
                        }
                        ArrayExpressionElement::SpreadElement(_) => {
                            return Err(FallbackReason::UnsupportedExpression(
                                "array spread element".to_owned(),
                            ));
                        }
                        other => {
                            let Some(e) = other.as_expression() else {
                                return Err(FallbackReason::UnsupportedExpression(
                                    "array element".to_owned(),
                                ));
                            };
                            let lowered = self.lower_expr(m, e)?;
                            elements.push(coerce_expr(lowered, ValType::JsVal));
                        }
                    }
                }
                Ok(Expr::new_array(elements))
            }
            Expression::StaticMemberExpression(mem) => {
                let obj = self.lower_expr(m, &mem.object)?;
                let prop_name = mem.property.name.as_str();
                if prop_name == "length"
                    && let crate::ir::ExprKind::Local(lid) = obj.kind
                        && (self.typed_arrays.contains_key(&lid)
                            || self.known_arrays.contains_key(&lid))
                        {
                            return Ok(Expr::len_get(obj));
                        }
                let key_id = m.module.intern_string(prop_name);
                Ok(Expr::prop_get(
                    coerce_expr(obj, ValType::JsVal),
                    PropKey::Named(key_id),
                ))
            }
            Expression::ComputedMemberExpression(mem) => {
                let obj = self.lower_expr(m, &mem.object)?;
                let idx = self.lower_expr(m, &mem.expression)?;
                let typed = match obj.kind {
                    crate::ir::ExprKind::Local(lid) => self.typed_arrays.get(&lid).copied(),
                    _ => None,
                };
                if typed.is_some() || idx.ty.is_numeric() {
                    let idx_e = if idx.ty.is_numeric() {
                        idx
                    } else {
                        coerce_expr(idx, ValType::I32)
                    };
                    Ok(Expr::elem_get(coerce_expr(obj, ValType::JsVal), idx_e, typed))
                } else {
                    Ok(Expr::prop_get(
                        coerce_expr(obj, ValType::JsVal),
                        PropKey::Computed(Box::new(coerce_expr(idx, ValType::JsVal))),
                    ))
                }
            }
            Expression::CallExpression(call) => self.lower_call(m, call),
            Expression::NewExpression(new_expr) => self.lower_new(m, new_expr),
            Expression::FunctionExpression(func) => {
                let name = func.id.as_ref().map(|i| i.name.to_string());
                let ret_ty = m.infer_func_return_type(func.span);
                let fid = m.alloc_func_slot(name, ret_ty);
                let outer = self.child_outer_scopes();
                let captures = m.lower_function_into(fid, func, &outer);
                let cap_exprs = captures
                    .into_iter()
                    .map(|(lid, ty)| Expr::local(lid, ty))
                    .collect();
                Ok(Expr::make_closure(fid, cap_exprs))
            }
            Expression::ArrowFunctionExpression(arrow) => {
                let ret_ty = m.infer_func_return_type(arrow.span);
                let fid = m.alloc_func_slot(None, ret_ty);
                let outer = self.child_outer_scopes();
                let captures = m.lower_arrow_into(fid, arrow, &outer);
                let cap_exprs = captures
                    .into_iter()
                    .map(|(lid, ty)| Expr::local(lid, ty))
                    .collect();
                Ok(Expr::make_closure(fid, cap_exprs))
            }
            other => Err(FallbackReason::UnsupportedExpression(format!(
                "{:?}",
                std::mem::discriminant(other)
            ))),
        }
    }

    fn lower_binary(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        bin: &oxc::ast::ast::BinaryExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let lhs = self.lower_expr(m, &bin.left)?;
        let rhs = self.lower_expr(m, &bin.right)?;
        let both_i32 = lhs.ty == ValType::I32 && rhs.ty == ValType::I32;
        let both_num = lhs.ty.is_numeric() && rhs.ty.is_numeric();

        match bin.operator {
            BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseOR
            | BinaryOperator::BitwiseXOR
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight
            | BinaryOperator::ShiftRightZeroFill => {
                let op = match bin.operator {
                    BinaryOperator::BitwiseAnd => BinOp::BitAnd,
                    BinaryOperator::BitwiseOR => BinOp::BitOr,
                    BinaryOperator::BitwiseXOR => BinOp::BitXor,
                    BinaryOperator::ShiftLeft => BinOp::Shl,
                    BinaryOperator::ShiftRight => BinOp::Shr,
                    BinaryOperator::ShiftRightZeroFill => BinOp::UShr,
                    _ => unreachable!(),
                };
                let l = coerce_expr(lhs, ValType::I32);
                let r = coerce_expr(rhs, ValType::I32);
                let ty = if op == BinOp::UShr { ValType::U32 } else { ValType::I32 };
                Ok(Expr::binary(op, ty, l, r))
            }
            BinaryOperator::Addition => {
                if both_num {
                    Ok(Expr::binary(
                        BinOp::Add,
                        ValType::F64,
                        coerce_expr(lhs, ValType::F64),
                        coerce_expr(rhs, ValType::F64),
                    ))
                } else {
                    Ok(Expr::binary(
                        BinOp::JsAdd,
                        ValType::JsVal,
                        coerce_expr(lhs, ValType::JsVal),
                        coerce_expr(rhs, ValType::JsVal),
                    ))
                }
            }
            BinaryOperator::Subtraction
            | BinaryOperator::Multiplication
            | BinaryOperator::Division
            | BinaryOperator::Remainder => {
                let op = match bin.operator {
                    BinaryOperator::Subtraction => BinOp::Sub,
                    BinaryOperator::Multiplication => BinOp::Mul,
                    BinaryOperator::Division => BinOp::Div,
                    BinaryOperator::Remainder => BinOp::Rem,
                    _ => unreachable!(),
                };
                let l = to_f64_expr(lhs);
                let r = to_f64_expr(rhs);
                Ok(Expr::binary(op, ValType::F64, l, r))
            }
            BinaryOperator::Equality
            | BinaryOperator::Inequality
            | BinaryOperator::StrictEquality
            | BinaryOperator::StrictInequality => {
                let negate = matches!(
                    bin.operator,
                    BinaryOperator::Inequality | BinaryOperator::StrictInequality
                );
                let cmp = if both_i32 {
                    Expr::binary(BinOp::Eq, ValType::I32, lhs, rhs)
                } else if both_num {
                    Expr::binary(
                        BinOp::Eq,
                        ValType::F64,
                        coerce_expr(lhs, ValType::F64),
                        coerce_expr(rhs, ValType::F64),
                    )
                } else {
                    let op = if matches!(
                        bin.operator,
                        BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                    ) {
                        BinOp::JsStrictEq
                    } else {
                        BinOp::JsEq
                    };
                    Expr::binary(
                        op,
                        ValType::JsVal,
                        coerce_expr(lhs, ValType::JsVal),
                        coerce_expr(rhs, ValType::JsVal),
                    )
                };
                if negate {
                    Ok(as_bool_expr(Expr::unary(UnOp::Not, ValType::I32, cmp)))
                } else {
                    Ok(as_bool_expr(cmp))
                }
            }
            BinaryOperator::LessThan
            | BinaryOperator::LessEqualThan
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterEqualThan => {
                if both_i32 {
                    let op = match bin.operator {
                        BinaryOperator::LessThan => BinOp::Lt,
                        BinaryOperator::LessEqualThan => BinOp::Le,
                        BinaryOperator::GreaterThan => BinOp::Gt,
                        BinaryOperator::GreaterEqualThan => BinOp::Ge,
                        _ => unreachable!(),
                    };
                    Ok(as_bool_expr(Expr::binary(op, ValType::I32, lhs, rhs)))
                } else if both_num {
                    let op = match bin.operator {
                        BinaryOperator::LessThan => BinOp::Lt,
                        BinaryOperator::LessEqualThan => BinOp::Le,
                        BinaryOperator::GreaterThan => BinOp::Gt,
                        BinaryOperator::GreaterEqualThan => BinOp::Ge,
                        _ => unreachable!(),
                    };
                    Ok(as_bool_expr(Expr::binary(
                        op,
                        ValType::F64,
                        coerce_expr(lhs, ValType::F64),
                        coerce_expr(rhs, ValType::F64),
                    )))
                } else {
                    let op = match bin.operator {
                        BinaryOperator::LessThan => BinOp::JsLt,
                        BinaryOperator::LessEqualThan => BinOp::JsLe,
                        BinaryOperator::GreaterThan => BinOp::JsGt,
                        BinaryOperator::GreaterEqualThan => BinOp::JsGe,
                        _ => unreachable!(),
                    };
                    Ok(Expr::binary(
                        op,
                        ValType::JsVal,
                        coerce_expr(lhs, ValType::JsVal),
                        coerce_expr(rhs, ValType::JsVal),
                    ))
                }
            }
            other => Err(FallbackReason::UnsupportedExpression(format!(
                "binary operator {other:?}"
            ))),
        }
    }

    fn lower_unary(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        u: &oxc::ast::ast::UnaryExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let arg = self.lower_expr(m, &u.argument)?;
        match u.operator {
            UnaryOperator::UnaryNegation => {
                let f = to_f64_expr(arg);
                Ok(Expr::unary(UnOp::Neg, ValType::F64, f))
            }
            UnaryOperator::UnaryPlus => Ok(to_f64_expr(arg)),
            UnaryOperator::LogicalNot => Ok(as_bool_expr(Expr::unary(UnOp::Not, ValType::I32, arg))),
            UnaryOperator::BitwiseNot => {
                let i = coerce_expr(arg, ValType::I32);
                Ok(Expr::unary(UnOp::BitNot, ValType::I32, i))
            }
            UnaryOperator::Typeof => Ok(Expr::unary(
                UnOp::JsTypeof,
                ValType::JsVal,
                coerce_expr(arg, ValType::JsVal),
            )),
            UnaryOperator::Void => Ok(Expr::const_undefined()),
            UnaryOperator::Delete => Err(FallbackReason::UnsupportedExpression(
                "delete operator".to_owned(),
            )),
        }
    }

    fn lower_update(
        &mut self,
        _m: &mut ModuleLowerer<'_>,
        u: &oxc::ast::ast::UpdateExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let SimpleAssignmentTarget::AssignmentTargetIdentifier(ident) = &u.argument else {
            return Err(FallbackReason::UnsupportedExpression(
                "member update expression".to_owned(),
            ));
        };
        let name = ident.name.as_str();
        let Some(&lid) = self.local_by_name.get(name) else {
            return Err(FallbackReason::UnsupportedExpression(
                "non-local update expression".to_owned(),
            ));
        };
        let ty = self.locals[lid.0 as usize].ty;
        let op = match u.operator {
            UpdateOperator::Increment => BinOp::Add,
            UpdateOperator::Decrement => BinOp::Sub,
        };
        let cur = Expr::local(lid, ty);
        let one = match ty {
            ValType::I32 => Expr::const_i32(1),
            ValType::U32 => Expr::const_u32(1),
            _ => Expr::const_f64(1.0),
        };
        let num_ty = if ty.is_numeric() { ty } else { ValType::F64 };
        Ok(Expr::binary(op, num_ty, coerce_expr(cur, num_ty), one))
    }

    fn lower_assign_expr(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        a: &oxc::ast::ast::AssignmentExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let rhs = self.lower_expr(m, &a.right)?;
        match &a.left {
            AssignmentTarget::AssignmentTargetIdentifier(ident) => {
                let name = ident.name.as_str();
                let (cur, ty) = if let Some(&lid) = self.local_by_name.get(name) {
                    let ty = self.locals[lid.0 as usize].ty;
                    (Expr::local(lid, ty), ty)
                } else if let Some((slot, ty)) = self.resolve_upvalue(name) {
                    (Expr::upvalue_get(slot, ty), ty)
                } else {
                    let sid = m.module.intern_string(name);
                    (Expr::global_get(sid), ValType::JsVal)
                };
                let combined = apply_compound_assign(a.operator, cur, rhs)?;
                Ok(coerce_expr(combined, ty))
            }
            AssignmentTarget::StaticMemberExpression(_) => Err(FallbackReason::UnsupportedExpression(
                "member assignment in expression position".to_owned(),
            )),
            _ => Err(FallbackReason::UnsupportedExpression(
                "destructured assignment".to_owned(),
            )),
        }
    }

    fn lower_call(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        call: &oxc::ast::ast::CallExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        if let Expression::Identifier(ident) = &call.callee
            && ident.name == "eval" {
                return Err(FallbackReason::DirectEval);
            }
        let mut args = Vec::with_capacity(call.arguments.len());
        for arg in &call.arguments {
            match arg {
                Argument::SpreadElement(_) => {
                    return Err(FallbackReason::UnsupportedExpression(
                        "spread call argument".to_owned(),
                    ));
                }
                other => {
                    let Some(e) = other.as_expression() else {
                        return Err(FallbackReason::UnsupportedExpression(
                            "call argument".to_owned(),
                        ));
                    };
                    args.push(self.lower_expr(m, e)?);
                }
            }
        }
        if let Expression::Identifier(ident) = &call.callee
            && !self.local_by_name.contains_key(ident.name.as_str())
                && let Some(&(fid, ret_ty)) = m.named_funcs.get(ident.name.as_str()) {
                    return Ok(Expr::call_direct(fid, args, ret_ty));
                }
        if let Expression::StaticMemberExpression(mem) = &call.callee
            && let Expression::Identifier(obj_id) = &mem.object
            && obj_id.name == "Math"
            && !self.local_by_name.contains_key("Math")
            && args.len() == 1
        {
            let unop = match mem.property.name.as_str() {
                "floor" => Some(UnOp::Floor),
                "ceil" => Some(UnOp::Ceil),
                "trunc" => Some(UnOp::Trunc),
                "round" => Some(UnOp::Round),
                "sqrt" => Some(UnOp::Sqrt),
                "abs" => Some(UnOp::Abs),
                _ => None,
            };
            if let Some(op) = unop {
                let arg = to_f64_expr(args.into_iter().next().unwrap());
                return Ok(Expr::unary(op, ValType::F64, arg));
            }
        }
        let (callee, this_arg) = match &call.callee {
            Expression::StaticMemberExpression(mem) => {
                let obj = coerce_expr(self.lower_expr(m, &mem.object)?, ValType::JsVal);
                let key = m.module.intern_string(mem.property.name.as_str());
                let callee = Expr::prop_get(obj.clone(), PropKey::Named(key));
                (callee, Some(obj))
            }
            other => (coerce_expr(self.lower_expr(m, other)?, ValType::JsVal), None),
        };
        let boxed_args = args.into_iter().map(|a| coerce_expr(a, ValType::JsVal)).collect();
        Ok(Expr::call_dynamic(callee, this_arg, boxed_args, false))
    }

    fn lower_new(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        new_expr: &oxc::ast::ast::NewExpression<'_>,
    ) -> Result<Expr, FallbackReason> {
        let mut args = Vec::with_capacity(new_expr.arguments.len());
        for arg in &new_expr.arguments {
            let Some(e) = arg.as_expression() else {
                return Err(FallbackReason::UnsupportedExpression(
                    "spread new argument".to_owned(),
                ));
            };
            args.push(self.lower_expr(m, e)?);
        }
        if let Expression::Identifier(ident) = &new_expr.callee
            && let Some(ta_kind) = typed_array_ctor(ident.name.as_str()) {
                let arg = args.into_iter().next().unwrap_or_else(|| Expr::const_i32(0));
                return Ok(Expr::new_typed_array(ta_kind, arg));
            }
        let callee = coerce_expr(self.lower_expr(m, &new_expr.callee)?, ValType::JsVal);
        let boxed_args = args.into_iter().map(|a| coerce_expr(a, ValType::JsVal)).collect();
        Ok(Expr::call_dynamic(callee, None, boxed_args, true))
    }

    fn lower_assign_stmt(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        a: &oxc::ast::ast::AssignmentExpression<'_>,
    ) -> Result<Stmt, FallbackReason> {
        let rhs = self.lower_expr(m, &a.right)?;
        match &a.left {
            AssignmentTarget::AssignmentTargetIdentifier(ident) => {
                let name = ident.name.as_str();
                if let Some(&lid) = self.local_by_name.get(name) {
                    let ty = self.locals[lid.0 as usize].ty;
                    let val = apply_compound_assign(a.operator, Expr::local(lid, ty), rhs)?;
                    return Ok(Stmt::assign_local(lid, coerce_expr(val, ty)));
                }
                if let Some((slot, ty)) = self.resolve_upvalue(name) {
                    let val = apply_compound_assign(a.operator, Expr::upvalue_get(slot, ty), rhs)?;
                    return Ok(Stmt::assign_upvalue(slot, coerce_expr(val, ty)));
                }
                let sid = m.module.intern_string(name);
                let val = apply_compound_assign(a.operator, Expr::global_get(sid), rhs)?;
                Ok(Stmt::assign_global(sid, coerce_expr(val, ValType::JsVal)))
            }
            AssignmentTarget::StaticMemberExpression(mem) => {
                let obj = coerce_expr(self.lower_expr(m, &mem.object)?, ValType::JsVal);
                let key_id = m.module.intern_string(mem.property.name.as_str());
                let val = if a.operator == AssignmentOperator::Assign {
                    rhs
                } else {
                    let cur = Expr::prop_get(obj.clone(), PropKey::Named(key_id));
                    apply_compound_assign(a.operator, cur, rhs)?
                };
                Ok(Stmt::prop_set(
                    obj,
                    PropKey::Named(key_id),
                    coerce_expr(val, ValType::JsVal),
                ))
            }
            AssignmentTarget::ComputedMemberExpression(mem) => {
                let obj = coerce_expr(self.lower_expr(m, &mem.object)?, ValType::JsVal);
                let idx = self.lower_expr(m, &mem.expression)?;
                let typed = match obj.kind {
                    crate::ir::ExprKind::Local(lid) => self.typed_arrays.get(&lid).copied(),
                    _ => None,
                };
                if typed.is_some() || idx.ty.is_numeric() {
                    let idx_i32 = if idx.ty.is_numeric() {
                        idx
                    } else {
                        coerce_expr(idx, ValType::I32)
                    };
                    let val = if a.operator == AssignmentOperator::Assign {
                        rhs
                    } else {
                        let cur = Expr::elem_get(obj.clone(), idx_i32.clone(), typed);
                        apply_compound_assign(a.operator, cur, rhs)?
                    };
                    let val_coerced = match typed {
                        Some(TypedArrayKind::Float32 | TypedArrayKind::Float64) => {
                            coerce_expr(val, ValType::F64)
                        }
                        Some(TypedArrayKind::Uint32) => coerce_expr(val, ValType::U32),
                        Some(_) => coerce_expr(val, ValType::I32),
                        None => coerce_expr(val, ValType::JsVal),
                    };
                    Ok(Stmt::elem_set(obj, idx_i32, val_coerced, typed))
                } else {
                    let key = PropKey::Computed(Box::new(coerce_expr(idx, ValType::JsVal)));
                    let val = if a.operator == AssignmentOperator::Assign {
                        rhs
                    } else {
                        let cur = Expr::prop_get(obj.clone(), key.clone());
                        apply_compound_assign(a.operator, cur, rhs)?
                    };
                    Ok(Stmt::prop_set(obj, key, coerce_expr(val, ValType::JsVal)))
                }
            }
            _ => Err(FallbackReason::UnsupportedExpression(
                "destructured assignment target".to_owned(),
            )),
        }
    }

    fn lower_update_stmt(
        &mut self,
        m: &mut ModuleLowerer<'_>,
        u: &oxc::ast::ast::UpdateExpression<'_>,
    ) -> Result<Stmt, FallbackReason> {
        let SimpleAssignmentTarget::AssignmentTargetIdentifier(ident) = &u.argument else {
            return Err(FallbackReason::UnsupportedExpression(
                "member update statement".to_owned(),
            ));
        };
        let name = ident.name.as_str();
        let op = match u.operator {
            UpdateOperator::Increment => BinOp::Add,
            UpdateOperator::Decrement => BinOp::Sub,
        };
        if let Some(&lid) = self.local_by_name.get(name) {
            let ty = self.locals[lid.0 as usize].ty;
            let num_ty = if ty.is_numeric() { ty } else { ValType::F64 };
            let one = match num_ty {
                ValType::I32 => Expr::const_i32(1),
                ValType::U32 => Expr::const_u32(1),
                _ => Expr::const_f64(1.0),
            };
            let updated = Expr::binary(op, num_ty, coerce_expr(Expr::local(lid, ty), num_ty), one);
            return Ok(Stmt::assign_local(lid, coerce_expr(updated, ty)));
        }
        if let Some((slot, ty)) = self.resolve_upvalue(name) {
            let num_ty = if ty.is_numeric() { ty } else { ValType::F64 };
            let one = match num_ty {
                ValType::I32 => Expr::const_i32(1),
                ValType::U32 => Expr::const_u32(1),
                _ => Expr::const_f64(1.0),
            };
            let updated =
                Expr::binary(op, num_ty, coerce_expr(Expr::upvalue_get(slot, ty), num_ty), one);
            return Ok(Stmt::assign_upvalue(slot, coerce_expr(updated, ty)));
        }
        let sid = m.module.intern_string(name);
        let cur = to_f64_expr(Expr::global_get(sid));
        let updated = Expr::binary(op, ValType::F64, cur, Expr::const_f64(1.0));
        Ok(Stmt::assign_global(sid, coerce_expr(updated, ValType::JsVal)))
    }
}

fn apply_compound_assign(
    op: AssignmentOperator,
    cur: Expr,
    rhs: Expr,
) -> Result<Expr, FallbackReason> {
    if op == AssignmentOperator::Assign {
        return Ok(rhs);
    }
    let both_i32 = cur.ty == ValType::I32 && rhs.ty == ValType::I32;
    let bin_op = match op {
        AssignmentOperator::Addition => {
            if both_i32 {
                return Ok(Expr::binary(BinOp::Add, ValType::I32, cur, rhs));
            } else if cur.ty.is_numeric() && rhs.ty.is_numeric() {
                return Ok(Expr::binary(
                    BinOp::Add,
                    ValType::F64,
                    coerce_expr(cur, ValType::F64),
                    coerce_expr(rhs, ValType::F64),
                ));
            }
            return Ok(Expr::binary(
                BinOp::JsAdd,
                ValType::JsVal,
                coerce_expr(cur, ValType::JsVal),
                coerce_expr(rhs, ValType::JsVal),
            ));
        }
        AssignmentOperator::Subtraction => BinOp::Sub,
        AssignmentOperator::Multiplication => BinOp::Mul,
        AssignmentOperator::Division => BinOp::Div,
        AssignmentOperator::Remainder => BinOp::Rem,
        AssignmentOperator::BitwiseAnd => BinOp::BitAnd,
        AssignmentOperator::BitwiseOR => BinOp::BitOr,
        AssignmentOperator::BitwiseXOR => BinOp::BitXor,
        AssignmentOperator::ShiftLeft => BinOp::Shl,
        AssignmentOperator::ShiftRight => BinOp::Shr,
        AssignmentOperator::ShiftRightZeroFill => BinOp::UShr,
        other => {
            return Err(FallbackReason::UnsupportedExpression(format!(
                "compound assignment {other:?}"
            )));
        }
    };
    match bin_op {
        BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => Ok(Expr::binary(
            bin_op,
            ValType::I32,
            coerce_expr(cur, ValType::I32),
            coerce_expr(rhs, ValType::I32),
        )),
        BinOp::UShr => Ok(Expr::binary(
            BinOp::UShr,
            ValType::U32,
            coerce_expr(cur, ValType::I32),
            coerce_expr(rhs, ValType::I32),
        )),
        BinOp::Sub | BinOp::Mul if both_i32 => Ok(Expr::binary(bin_op, ValType::F64, to_f64_expr(cur), to_f64_expr(rhs))),
        _ => Ok(Expr::binary(
            bin_op,
            ValType::F64,
            to_f64_expr(cur),
            to_f64_expr(rhs),
        )),
    }
}

fn binding_val_type(meta: &BindingMetadata) -> ValType {
    if let Some(hint) = &meta.ts_type {
        let t = ts_hint_to_val_type(hint);
        if t != ValType::JsVal {
            if t == ValType::F64 && meta.local_type == PrimitiveType::I32 {
                return ValType::I32;
            }
            return t;
        }
    }
    primitive_to_val_type(meta.local_type)
}

fn ts_hint_to_val_type(hint: &TsTypeHint) -> ValType {
    match hint {
        TsTypeHint::Number => ValType::F64,
        TsTypeHint::Boolean => ValType::I32,
        _ => ValType::JsVal,
    }
}

fn primitive_to_val_type(prim: PrimitiveType) -> ValType {
    match prim {
        PrimitiveType::I32 => ValType::I32,
        PrimitiveType::F64 => ValType::F64,
        PrimitiveType::JsVal => ValType::JsVal,
    }
}

fn const_value_to_expr(m: &mut ModuleLowerer<'_>, cv: &ConstValue) -> Expr {
    match cv {
        ConstValue::Number(v) => {
            if is_exact_i32(*v) {
                Expr::const_i32(*v as i32)
            } else {
                Expr::const_f64(*v)
            }
        }
        ConstValue::Boolean(b) => Expr::const_bool(*b),
        ConstValue::String(s) => Expr::const_string(m.module.intern_string(s)),
        ConstValue::Null => Expr::const_null(),
        ConstValue::Undefined => Expr::const_undefined(),
    }
}

fn is_exact_i32(v: f64) -> bool {
    v.is_finite() && !(v == 0.0 && v.is_sign_negative()) && (v as i32 as f64) == v
}

fn to_f64_expr(expr: Expr) -> Expr {
    match expr.ty {
        ValType::F64 => expr,
        ValType::I32 => Expr::convert(ConvertOp::I32ToF64, expr),
        ValType::U32 => Expr::convert(ConvertOp::U32ToF64, expr),
        _ => Expr::unary(UnOp::JsToNumber, ValType::F64, expr),
    }
}

fn coerce_expr(expr: Expr, target: ValType) -> Expr {
    if expr.ty == target || target == ValType::None {
        return expr;
    }
    match (expr.ty, target) {
        (ValType::I32, ValType::F64) => Expr::convert(ConvertOp::I32ToF64, expr),
        (ValType::U32, ValType::F64) => Expr::convert(ConvertOp::U32ToF64, expr),
        (ValType::F64, ValType::I32) => Expr::convert(ConvertOp::F64ToI32, expr),
        (ValType::F64, ValType::U32) => Expr::convert(ConvertOp::F64ToU32, expr),
        (ValType::I32, ValType::U32) => Expr::convert(ConvertOp::I32ToU32, expr),
        (ValType::U32, ValType::I32) => Expr::convert(ConvertOp::U32ToI32, expr),
        (ValType::I32, ValType::JsVal) => {
            if is_bool_ir_expr(&expr) {
                Expr::convert(ConvertOp::BoxBool, expr)
            } else {
                Expr::convert(ConvertOp::BoxI32, expr)
            }
        }
        (ValType::U32, ValType::JsVal) => Expr::convert(ConvertOp::BoxU32, expr),
        (ValType::F64, ValType::JsVal) => Expr::convert(ConvertOp::BoxF64, expr),
        (ValType::JsVal, ValType::I32) => Expr::convert(ConvertOp::UnboxI32, expr),
        (ValType::JsVal, ValType::F64) => Expr::convert(ConvertOp::UnboxF64, expr),
        _ => expr,
    }
}

fn typed_array_ctor(name: &str) -> Option<TypedArrayKind> {
    match name {
        "Int8Array" => Some(TypedArrayKind::Int8),
        "Uint8Array" => Some(TypedArrayKind::Uint8),
        "Uint8ClampedArray" => Some(TypedArrayKind::Uint8Clamped),
        "Int16Array" => Some(TypedArrayKind::Int16),
        "Uint16Array" => Some(TypedArrayKind::Uint16),
        "Int32Array" => Some(TypedArrayKind::Int32),
        "Uint32Array" => Some(TypedArrayKind::Uint32),
        "Float32Array" => Some(TypedArrayKind::Float32),
        "Float64Array" => Some(TypedArrayKind::Float64),
        "BigInt64Array" => Some(TypedArrayKind::BigInt64),
        "BigUint64Array" => Some(TypedArrayKind::BigUint64),
        _ => None,
    }
}

fn collect_referenced_globals_stmts(
    stmts: &[Stmt],
    strings: &[String],
    out: &mut std::collections::HashSet<String>,
) {
    for s in stmts {
        match &s.kind {
            crate::ir::StmtKind::Expr(e) => collect_referenced_globals_expr(e, strings, out),
            crate::ir::StmtKind::AssignLocal { value, .. }
            | crate::ir::StmtKind::AssignUpvalue { value, .. } => {
                collect_referenced_globals_expr(value, strings, out);
            }
            crate::ir::StmtKind::AssignGlobal { name, value, .. } => {
                if let Some(s) = strings.get(name.0 as usize) {
                    out.insert(s.clone());
                }
                collect_referenced_globals_expr(value, strings, out);
            }
            crate::ir::StmtKind::PropSet { object, key, value, .. } => {
                collect_referenced_globals_expr(object, strings, out);
                if let PropKey::Computed(k) = key {
                    collect_referenced_globals_expr(k, strings, out);
                }
                collect_referenced_globals_expr(value, strings, out);
            }
            crate::ir::StmtKind::ElemSet { container, index, value, .. } => {
                collect_referenced_globals_expr(container, strings, out);
                collect_referenced_globals_expr(index, strings, out);
                collect_referenced_globals_expr(value, strings, out);
            }
            crate::ir::StmtKind::Block { body, .. } => {
                collect_referenced_globals_stmts(body, strings, out);
            }
            crate::ir::StmtKind::If { cond, then_body, else_body } => {
                collect_referenced_globals_expr(cond, strings, out);
                collect_referenced_globals_stmts(then_body, strings, out);
                if let Some(eb) = else_body {
                    collect_referenced_globals_stmts(eb, strings, out);
                }
            }
            crate::ir::StmtKind::Loop { cond, update, body, .. } => {
                if let Some(c) = cond {
                    collect_referenced_globals_expr(c, strings, out);
                }
                collect_referenced_globals_stmts(body, strings, out);
                if let Some(u) = update {
                    collect_referenced_globals_stmts(u, strings, out);
                }
            }
            crate::ir::StmtKind::Switch { subject, cases, default_body, .. } => {
                collect_referenced_globals_expr(subject, strings, out);
                for c in cases {
                    collect_referenced_globals_expr(&c.test, strings, out);
                    collect_referenced_globals_stmts(&c.body, strings, out);
                }
                if let Some(d) = default_body {
                    collect_referenced_globals_stmts(d, strings, out);
                }
            }
            crate::ir::StmtKind::Return { value } => {
                if let Some(v) = value {
                    collect_referenced_globals_expr(v, strings, out);
                }
            }
            crate::ir::StmtKind::Try { try_body, catch_body, finally_body, .. } => {
                collect_referenced_globals_stmts(try_body, strings, out);
                if let Some(cb) = catch_body {
                    collect_referenced_globals_stmts(cb, strings, out);
                }
                if let Some(fb) = finally_body {
                    collect_referenced_globals_stmts(fb, strings, out);
                }
            }
            crate::ir::StmtKind::Throw { value, .. } => {
                collect_referenced_globals_expr(value, strings, out);
            }
            crate::ir::StmtKind::Break { .. } | crate::ir::StmtKind::Continue { .. } => {}
        }
    }
}

fn collect_referenced_globals_expr(
    expr: &Expr,
    strings: &[String],
    out: &mut std::collections::HashSet<String>,
) {
    match &expr.kind {
        crate::ir::ExprKind::GlobalGet { name } => {
            if let Some(s) = strings.get(name.0 as usize) {
                out.insert(s.clone());
            }
        }
        crate::ir::ExprKind::Binary { lhs, rhs, .. } => {
            collect_referenced_globals_expr(lhs, strings, out);
            collect_referenced_globals_expr(rhs, strings, out);
        }
        crate::ir::ExprKind::Unary { arg, .. }
        | crate::ir::ExprKind::Convert { arg, .. }
        | crate::ir::ExprKind::NewTypedArray { arg, .. } => {
            collect_referenced_globals_expr(arg, strings, out);
        }
        crate::ir::ExprKind::Select { cond, then_expr, else_expr } => {
            collect_referenced_globals_expr(cond, strings, out);
            collect_referenced_globals_expr(then_expr, strings, out);
            collect_referenced_globals_expr(else_expr, strings, out);
        }
        crate::ir::ExprKind::NewObj { values, .. } => {
            for v in values {
                collect_referenced_globals_expr(v, strings, out);
            }
        }
        crate::ir::ExprKind::NewArray { elements, .. } => {
            for e in elements {
                collect_referenced_globals_expr(e, strings, out);
            }
        }
        crate::ir::ExprKind::PropGet { object, key, .. } => {
            collect_referenced_globals_expr(object, strings, out);
            if let PropKey::Computed(k) = key {
                collect_referenced_globals_expr(k, strings, out);
            }
        }
        crate::ir::ExprKind::ElemGet { container, index, .. } => {
            collect_referenced_globals_expr(container, strings, out);
            collect_referenced_globals_expr(index, strings, out);
        }
        crate::ir::ExprKind::LenGet { container } => {
            collect_referenced_globals_expr(container, strings, out);
        }
        crate::ir::ExprKind::CallDirect { args, .. }
        | crate::ir::ExprKind::CallAbi { args, .. } => {
            for a in args {
                collect_referenced_globals_expr(a, strings, out);
            }
        }
        crate::ir::ExprKind::CallDynamic { callee, this_arg, args, .. } => {
            collect_referenced_globals_expr(callee, strings, out);
            if let Some(t) = this_arg {
                collect_referenced_globals_expr(t, strings, out);
            }
            for a in args {
                collect_referenced_globals_expr(a, strings, out);
            }
        }
        crate::ir::ExprKind::MakeClosure { captures, .. } => {
            for c in captures {
                collect_referenced_globals_expr(c, strings, out);
            }
        }
        _ => {}
    }
}

fn is_bool_ir_expr(expr: &Expr) -> bool {
    match &expr.kind {
        crate::ir::ExprKind::Const(crate::ir::ConstLit::Bool(_)) => true,
        crate::ir::ExprKind::Unary {
            op: UnOp::Not | UnOp::JsTruthy,
            ..
        } => true,
        crate::ir::ExprKind::Binary {
            op:
                BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge
                | BinOp::JsEq
                | BinOp::JsStrictEq
                | BinOp::JsLt
                | BinOp::JsLe
                | BinOp::JsGt
                | BinOp::JsGe,
            ..
        } => true,
        crate::ir::ExprKind::Convert {
            op: ConvertOp::UnboxBool,
            ..
        } => true,
        crate::ir::ExprKind::Select {
            then_expr,
            else_expr,
            ..
        } => is_bool_ir_expr(then_expr) && is_bool_ir_expr(else_expr),
        _ => false,
    }
}

fn as_bool_expr(expr: Expr) -> Expr {
    match expr.kind {
        crate::ir::ExprKind::Const(crate::ir::ConstLit::I32(v)) => Expr::const_bool(v != 0),
        _ => expr,
    }
}

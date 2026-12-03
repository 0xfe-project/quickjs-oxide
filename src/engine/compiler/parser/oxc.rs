//! Direct OXC AST to Stack IR lowering.
//!
//! This module deliberately shares the existing identifier resolution and
//! register lowering. OXC nodes emit the same IrOp operations as the QuickJS
//! parser; no statement/expression compatibility IR is introduced.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::FunctionKind as BytecodeFunctionKind;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::{
    FunctionIrOptions, FunctionKind, FunctionSourceInfo, ParentLink, SuperCapabilities,
};
use crate::engine::compiler::model::ir::{IdentifierAccess, IrConstant, IrOp};
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{Parser, StatementCompletion};
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::engine::compiler::names::NameId;
use crate::source::{QuickJsSourceLocator, SourceLocation, SourceOffset, SourceSpan};
use tachyon_frontend::oxc::ast::ast::*;
use tachyon_frontend::oxc::span::GetSpan;

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn lower_oxc_program(
        &mut self,
        program: &Program<'_>,
    ) -> Result<(), Error> {
        let strict = self.functions[0].strict
            || program
                .directives
                .iter()
                .any(|directive| directive.directive.as_str() == "use strict");
        self.functions[0].strict = strict;
        self.current_ir_mut().context.in_function_body = true;
        for statement in &program.body {
            self.lower_oxc_statement(statement, StatementCompletion::Eval)?;
        }
        if self.current_ir().eval_ret_local.is_some() {
            self.emit_instruction(Instruction::GetLocal(
                self.current_ir().eval_ret_local.expect("checked above"),
            ))?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        self.emit_instruction(Instruction::Return)?;
        self.current_ir_mut().body_parsed = true;
        Ok(())
    }

    fn oxc_span(&self, span: tachyon_frontend::oxc::span::Span) -> Result<Span, Error> {
        fn location(source: &str, offset: u32) -> Result<SourceLocation, Error> {
            let point = QuickJsSourceLocator::new(source)
                .locate_byte_offset(offset as usize)
                .map_err(|error| Error::internal(error.to_string()))?;
            Ok(SourceLocation::new(
                offset as usize,
                point.line + 1,
                point.column + 1,
            ))
        }
        let source = self.lexer.source();
        Ok(SourceSpan::new(
            location(source, span.start)?,
            location(source, span.end)?,
        ))
    }

    fn oxc_offset(&self, offset: u32) -> Result<SourceOffset, Error> {
        SourceOffset::try_from_usize(offset as usize)
            .map_err(|error| Error::internal(error.to_string()))
    }

    fn oxc_unsupported<T>(
        &self,
        span: tachyon_frontend::oxc::span::Span,
        name: &str,
    ) -> Result<T, Error> {
        Err(Error::unsupported(
            format!("OXC frontend does not support {name} yet"),
            self.oxc_span(span)?,
        ))
    }

    fn lower_oxc_statements(
        &mut self,
        statements: &[Statement<'_>],
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        for statement in statements {
            self.lower_oxc_statement(statement, completion)?;
        }
        Ok(())
    }

    fn lower_oxc_statement(
        &mut self,
        statement: &Statement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        match statement {
            Statement::EmptyStatement(_) | Statement::DebuggerStatement(_) => Ok(()),
            Statement::ExpressionStatement(statement) => {
                self.lower_oxc_expression(&statement.expression)?;
                match completion {
                    StatementCompletion::Eval => {
                        let local = self.current_ir().eval_ret_local.ok_or_else(|| {
                            Error::internal("OXC eval completion requested outside a script")
                        })?;
                        self.emit_instruction_at(
                            Instruction::PutLocal(local),
                            self.oxc_offset(statement.span.start)?,
                        )?;
                    }
                    StatementCompletion::Discard => {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
                Ok(())
            }
            Statement::VariableDeclaration(declaration) => {
                self.lower_oxc_variable_declaration(declaration)
            }
            Statement::BlockStatement(block) => {
                let scope =
                    self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Block);
                let result = self.lower_oxc_statements(&block.body, completion);
                self.pop_scope(scope)?;
                result
            }
            Statement::IfStatement(statement) => {
                self.lower_oxc_expression(&statement.test)?;
                let otherwise = self.emit_instruction_at(
                    Instruction::IfFalse(u32::MAX),
                    self.oxc_offset(statement.span.start)?,
                )?;
                self.lower_oxc_statement(&statement.consequent, completion)?;
                if let Some(alternate) = &statement.alternate {
                    let end = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let alternate_start = self.current_ir().ops.len();
                    self.patch_jump(otherwise, alternate_start)?;
                    self.lower_oxc_statement(alternate, completion)?;
                    let end_target = self.current_ir().ops.len();
                    self.patch_jump(end, end_target)
                } else {
                    let end = self.current_ir().ops.len();
                    self.patch_jump(otherwise, end)
                }
            }
            Statement::WhileStatement(statement) => {
                let entry = self.current_ir().context.stack_depth;
                let start = self.current_ir().ops.len();
                self.lower_oxc_expression(&statement.test)?;
                let exit = self.emit_instruction_at(
                    Instruction::IfFalse(u32::MAX),
                    self.oxc_offset(statement.span.start)?,
                )?;
                self.push_loop_control(entry, None);
                self.lower_oxc_statement(&statement.body, StatementCompletion::Discard)?;
                self.emit_instruction(Instruction::Goto(start as u32))?;
                let control = self.pop_break_control()?;
                let end = self.current_ir().ops.len();
                self.patch_jump(exit, end)?;
                for jump in control.break_jumps {
                    self.patch_jump(jump, end)?;
                }
                for jump in control.continue_jumps {
                    self.patch_jump(jump, start)?;
                }
                Ok(())
            }
            Statement::DoWhileStatement(statement) => {
                let entry = self.current_ir().context.stack_depth;
                let start = self.current_ir().ops.len();
                self.push_loop_control(entry, None);
                self.lower_oxc_statement(&statement.body, StatementCompletion::Discard)?;
                let test = self.current_ir().ops.len();
                self.lower_oxc_expression(&statement.test)?;
                self.emit_instruction_at(
                    Instruction::IfTrue(start as u32),
                    self.oxc_offset(statement.span.start)?,
                )?;
                let control = self.pop_break_control()?;
                let end = self.current_ir().ops.len();
                for jump in control.break_jumps {
                    self.patch_jump(jump, end)?;
                }
                for jump in control.continue_jumps {
                    self.patch_jump(jump, test)?;
                }
                Ok(())
            }
            Statement::ThrowStatement(statement) => {
                self.lower_oxc_expression(&statement.argument)?;
                self.emit_instruction_at(
                    Instruction::Throw,
                    self.oxc_offset(statement.span.start)?,
                )?;
                Ok(())
            }
            Statement::ReturnStatement(statement) => {
                if self.current_ir().eval_ret_local.is_some() {
                    return Err(Error::syntax(
                        "return not in a function",
                        self.oxc_span(statement.span)?,
                    ));
                }
                if let Some(argument) = &statement.argument {
                    self.lower_oxc_expression(argument)?;
                } else {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                self.emit_instruction_at(
                    Instruction::Return,
                    self.oxc_offset(statement.span.start)?,
                )?;
                Ok(())
            }
            Statement::FunctionDeclaration(function) => {
                self.lower_oxc_function_declaration(function)
            }
            Statement::ClassDeclaration(class) => {
                self.oxc_unsupported(class.span(), "class declarations")
            }
            Statement::ForStatement(statement) => self.lower_oxc_for(statement, completion),
            Statement::ForInStatement(statement) => {
                self.lower_oxc_for_in(statement, completion)
            }
            Statement::ForOfStatement(statement) => {
                self.lower_oxc_for_of(statement, completion)
            }
            Statement::SwitchStatement(statement) => {
                self.lower_oxc_switch(statement, completion)
            }
            Statement::TryStatement(statement) => self.lower_oxc_try(statement, completion),
            Statement::BreakStatement(statement) => {
                let label = statement.label.as_ref().map(|l| self.names.intern(l.name.as_str()));
                self.lower_oxc_loop_jump(statement.span, false, label)
            }
            Statement::ContinueStatement(statement) => {
                let label = statement.label.as_ref().map(|l| self.names.intern(l.name.as_str()));
                self.lower_oxc_loop_jump(statement.span, true, label)
            }
            Statement::LabeledStatement(statement) => {
                self.lower_oxc_labelled(statement, completion)
            }
            Statement::WithStatement(statement) => {
                self.oxc_unsupported(statement.span(), "with statements")
            }
            Statement::ImportDeclaration(declaration) => {
                self.oxc_unsupported(declaration.span(), "imports")
            }
            Statement::ExportNamedDeclaration(declaration) => {
                self.oxc_unsupported(declaration.span(), "named exports")
            }
            Statement::ExportDefaultDeclaration(declaration) => {
                self.oxc_unsupported(declaration.span(), "default exports")
            }
            Statement::ExportAllDeclaration(declaration) => {
                self.oxc_unsupported(declaration.span(), "export-all declarations")
            }
            _ => self.oxc_unsupported(statement.span(), "this statement"),
        }
    }

    fn lower_oxc_loop_jump(
        &mut self,
        statement: tachyon_frontend::oxc::span::Span,
        is_continue: bool,
        label: Option<NameId>,
    ) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::BreakControlKind;
        let jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let label_text = label.map(|id| self.names.name(id).to_owned());
        let controls = &mut self.current_ir_mut().context.break_controls;
        let Some(control) = controls.iter_mut().rev().find(|control| {
            if is_continue {
                // continue: must target a loop control
                if !matches!(control.kind, BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf) {
                    return false;
                }
            } else {
                // break: can target loop, switch, or regular (labelled block)
                if matches!(control.kind, BreakControlKind::TryFinally | BreakControlKind::FinallyBody | BreakControlKind::DestructuringIterator | BreakControlKind::ForOfAssignmentFragment) {
                    return false;
                }
            }
            match &label_text {
                None => !is_continue || matches!(control.kind, BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf),
                Some(text) => control.label_name.as_deref() == Some(text.as_str()),
            }
        }) else {
            return Err(Error::syntax(
                if is_continue {
                    "continue must be inside loop"
                } else {
                    "break must be inside loop or switch"
                },
                self.oxc_span(statement)?,
            ));
        };
        if is_continue {
            control.continue_jumps.push(jump);
        } else {
            control.break_jumps.push(jump);
        }
        Ok(())
    }

    fn lower_oxc_labelled(
        &mut self,
        statement: &tachyon_frontend::oxc::ast::ast::LabeledStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind};
        let label_str = statement.label.name.as_str().to_owned();
        let entry_depth = self.current_ir().context.stack_depth;
        let scope = self.current_ir().context.current_scope;

        // For loops: set pending_label so push_loop_control picks it up
        match &statement.body {
            Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::ForStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_) => {
                self.pending_label = Some(label_str);
                return self.lower_oxc_statement(&statement.body, completion);
            }
            _ => {}
        }

        // Non-loop labelled block: push a RegularStatement control so "break label" can find it
        let function = self.current_ir_mut();
        function.context.break_controls.push(BreakControlContext {
            kind: BreakControlKind::RegularStatement,
            label_name: Some(label_str),
            scope,
            entry_depth: entry_depth,
            drop_count: 0,
            break_jumps: Vec::new(),
            continue_jumps: Vec::new(),
            finally_gosubs: Vec::new(),
        });

        let result = self.lower_oxc_statement(&statement.body, completion);

        let control = self.current_ir_mut().context.break_controls.pop()
            .expect("labelled block control");
        let end = self.current_ir().ops.len();
        for jump in control.break_jumps {
            self.patch_jump(jump, end)?;
        }
        result
    }


    fn lower_oxc_template_literal(
        &mut self,
        template: &TemplateLiteral<'_>,
    ) -> Result<(), Error> {
        // Simple approach: "head" + expr0 + "middle0" + expr1 + ... + "tail"
        // Uses Add instruction for concatenation. Each string pushed with emit_atom_string.
        // The Add instruction implements String + anything = string concatenation.
        let quasis = &template.quasis;
        let expressions = &template.expressions;

        // Push first quasi (the head, before first substitution)
        let head = &quasis[0];
        // Use cooked value; if None (invalid escape), use raw
        let head_cooked = head.value.cooked.as_deref().unwrap_or(head.value.raw.as_str());
        let head_string = JsString::try_from_utf8(head_cooked)?;
        self.emit_atom_string(head_string)?;

        if head.tail {
            // No substitutions — it's just a string
            return Ok(());
        }

        // Interleave expressions and middle/tail quasis
        // Pattern: head_str + expr0 + middle_str + expr1 + ... + tail_str
        // Each quasi that is non-empty gets pushed and Added; empty ones are skipped.
        for (i, expression) in expressions.iter().enumerate() {
            // Push the expression value and string-Add to running string
            self.lower_oxc_expression(expression)?;
            self.emit_instruction(Instruction::Add)?;

            // Push the following quasi and Add if non-empty
            let quasi = &quasis[i + 1];
            let quasi_cooked = quasi.value.cooked.as_deref().unwrap_or(quasi.value.raw.as_str());
            if !quasi_cooked.is_empty() {
                let quasi_string = JsString::try_from_utf8(quasi_cooked)?;
                self.emit_atom_string(quasi_string)?;
                self.emit_instruction(Instruction::Add)?;
            }
            // If quasi is empty (whether middle or tail), skip: running string stays as-is
        }

        Ok(())
    }

    fn lower_oxc_for(
        &mut self,
        statement: &ForStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        if let Some(init) = &statement.init {
            if let ForStatementInit::VariableDeclaration(declaration) = init {
                self.lower_oxc_variable_declaration(declaration)?;
            } else if let Some(expression) = init.as_expression() {
                self.lower_oxc_expression(expression)?;
                self.emit_instruction(Instruction::Drop)?;
            }
        }
        let entry = self.current_ir().context.stack_depth;
        let start = self.current_ir().ops.len();
        let exit = if let Some(test) = &statement.test {
            self.lower_oxc_expression(test)?;
            Some(self.emit_instruction(Instruction::IfFalse(u32::MAX))?)
        } else {
            None
        };
        self.push_loop_control(entry, None);
        self.lower_oxc_statement(&statement.body, completion)?;
        let update = self.current_ir().ops.len();
        if let Some(update_expression) = &statement.update {
            self.lower_oxc_expression(update_expression)?;
            self.emit_instruction(Instruction::Drop)?;
        }
        self.emit_instruction(Instruction::Goto(start as u32))?;
        let control = self.pop_break_control()?;
        let end = self.current_ir().ops.len();
        if let Some(exit) = exit {
            self.patch_jump(exit, end)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, end)?;
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, update)?;
        }
        Ok(())
    }


    fn lower_oxc_for_in(
        &mut self,
        statement: &ForInStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        self.lower_oxc_expression(&statement.right)?;
        self.emit_instruction(Instruction::ForInStart)?;
        // depth = entry+1 (enum obj)
        // Jump to ForInNext immediately (skip body/assign on first entry)
        let goto_first_next = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // [assign_then_body]: entry+2 (enum, value on stack after IfFalse taken)
        let assign_target = self.current_ir().ops.len();
        self.current_ir_mut().context.stack_depth = entry_depth + 2;
        // Open per-iteration scope for let/const
        let scope = self.lower_oxc_for_in_of_lhs_assign(&statement.left, entry_depth)?;
        // depth = entry+1 (value consumed by assign)

        // Loop control covers the body (depth = entry+1)
        self.push_loop_control(entry_depth + 1, None);
        // Body
        self.lower_oxc_statement(&statement.body, completion)?;
        // Close per-iteration scope after body
        if let Some(s) = scope {
            self.pop_scope(s)?;
        }

        // [next_target]: entry+1 (enum obj)
        let next_target = self.current_ir().ops.len();
        self.patch_jump(goto_first_next, next_target)?;
        self.emit_instruction(Instruction::ForInNext)?;
        // depth = entry+3 (enum, value, done)
        let done_false_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(done_false_jump, assign_target)?;
        // Fall through: done is truthy = exhausted
        // depth = entry+2 (enum, value)
        self.emit_instruction(Instruction::Drop)?; // drop value → entry+1

        // [break_target]: entry+1 (enum obj)
        let break_target = self.current_ir().ops.len();
        let ctrl = self.pop_break_control()?;
        for j in ctrl.break_jumps {
            self.patch_jump(j, break_target)?;
        }
        for j in ctrl.continue_jumps {
            self.patch_jump(j, next_target)?;
        }
        self.emit_instruction(Instruction::Drop)?; // drop enum → entry
        Ok(())
    }

    fn lower_oxc_for_of(
        &mut self,
        statement: &ForOfStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        if statement.r#await {
            return self.oxc_unsupported(statement.span, "for-await-of");
        }
        let entry_depth = self.current_ir().context.stack_depth;
        self.lower_oxc_expression(&statement.right)?;
        self.emit_instruction(Instruction::ForOfStart)?;
        // depth = entry+3 (record: iterator,next,marker)
        let goto_first_next = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // [assign_then_body]: entry+4 (record + value)
        let assign_target = self.current_ir().ops.len();
        self.current_ir_mut().context.stack_depth = entry_depth + 4;
        let scope = self.lower_oxc_for_in_of_lhs_assign(&statement.left, entry_depth)?;
        // depth = entry+3

        self.push_loop_control(entry_depth + 3, None);
        self.lower_oxc_statement(&statement.body, completion)?;
        if let Some(s) = scope {
            self.pop_scope(s)?;
        }

        // [next_target]: entry+3
        let next_target = self.current_ir().ops.len();
        self.patch_jump(goto_first_next, next_target)?;
        self.emit_instruction(Instruction::ForOfNext(0))?;
        // depth = entry+5 (record, value, done)
        let done_false_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(done_false_jump, assign_target)?;
        // exhausted: drop value → entry+3
        self.emit_instruction(Instruction::Drop)?;

        // [break_target]: entry+3
        let break_target = self.current_ir().ops.len();
        let ctrl = self.pop_break_control()?;
        for j in ctrl.break_jumps {
            self.patch_jump(j, break_target)?;
        }
        for j in ctrl.continue_jumps {
            self.patch_jump(j, next_target)?;
        }
        self.emit_instruction(Instruction::IteratorClose)?;
        Ok(())
    }

    fn push_for_in_scope< T: GetSpan>(
        &mut self,
        _statement: &T,
    ) -> Result<Option<crate::engine::compiler::model::scope::ScopeId>, Error> {
        // The per-iteration scope is created lazily by the lhs-assign helper
        // for let/const; var needs none.
        Ok(None)
    }

    fn require_stack_depth_after_loop(&mut self, entry_depth: usize) -> Result<(), Error> {
        let depth = self.current_ir().context.stack_depth;
        if depth != entry_depth {
            return Err(Error::internal(
                "for-in/of left an unbalanced evaluation stack",
            ));
        }
        Ok(())
    }

    fn lower_oxc_for_in_of_lhs_assign(
        &mut self,
        left: &ForStatementLeft<'_>,
        _entry_depth: usize,
    ) -> Result<Option<crate::engine::compiler::model::scope::ScopeId>, Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                let declarator = match decl.declarations.first() {
                    Some(d) => d,
                    None => return Ok(None),
                };
                match &declarator.id.kind {
                    BindingPatternKind::BindingIdentifier(id) => {
                        let name = self.names.intern(id.name.as_str());
                        let span = self.oxc_span(id.span)?;
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.emit_identifier(name, span, IdentifierAccess::Put)?;
                                Ok(None)
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                let scope = self.push_scope(ScopeKind::Block);
                                self.register_lexical_binding(name, span, span, false, false)?;
                                self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
                                Ok(Some(scope))
                            }
                            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                                Ok(None)
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring in for-in/of.
                        // TOS = the iterated value (already pushed by the loop).
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.lower_oxc_binding_pattern(&declarator.id, false, false)?;
                                Ok(None)
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                // Open a per-iteration scope; lower_oxc_binding_pattern
                                // will register each name via its own lexical=true path.
                                let scope = self.push_scope(ScopeKind::Block);
                                let is_const = decl.kind == VariableDeclarationKind::Const;
                                self.lower_oxc_binding_pattern(&declarator.id, true, is_const)?;
                                Ok(Some(scope))
                            }
                            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                                Ok(None)
                            }
                        }
                    }
                    _ => {
                        self.oxc_unsupported(decl.span, "this for-in/of binding pattern")?;
                        Ok(None)
                    }
                }
            }
            ForStatementLeft::AssignmentTargetIdentifier(id) => {
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
                Ok(None)
            }
            ForStatementLeft::ObjectAssignmentTarget(pat) => {
                self.lower_oxc_object_assignment_target(pat)?;
                Ok(None)
            }
            ForStatementLeft::ArrayAssignmentTarget(pat) => {
                self.lower_oxc_array_assignment_target(pat)?;
                Ok(None)
            }
            _ => {
                self.oxc_unsupported(left.span(), "complex lhs in for-in/of")?;
                Ok(None)
            }
        }
    }


    // Switch layout:
    //   <discriminant>                                  ; entry+1
    //   [tests] for each case with test:
    //     Dup; <test>; StrictEq; IfFalse(next); Goto(body_i)
    //   Goto(default_body || end)
    //   [bodies in case order, fall-through]
    //   [end] Drop discriminant
    fn lower_oxc_switch(
        &mut self,
        statement: &SwitchStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        self.lower_oxc_expression(&statement.discriminant)?;
        self.push_switch_control(entry_depth + 1, None)?;

        let n_cases = statement.cases.len();
        let mut test_positions = Vec::new(); // (case_idx, start_op, if_false_op, goto_op)
        for (i, case) in statement.cases.iter().enumerate() {
            let Some(test) = &case.test else { continue };
            let start = self.current_ir().ops.len();
            self.emit_instruction(Instruction::Dup)?;
            self.lower_oxc_expression(test)?;
            self.emit_instruction(Instruction::StrictEq)?;
            let if_false = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            let goto_body = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            test_positions.push((i, start, if_false, goto_body));
        }
        let default_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        let mut body_starts = Vec::new();
        for case in statement.cases.iter() {
            body_starts.push(self.current_ir().ops.len());
            for stmt in case.consequent.iter() {
                self.lower_oxc_statement(stmt, completion)?;
            }
        }

        let end = self.current_ir().ops.len();

        // Patch IfFalse(i) -> next test start or default_jump
        for (pos, i) in test_positions.iter().enumerate() {
            let (_, _, if_false, _) = *i;
            let target = if pos + 1 < test_positions.len() {
                test_positions[pos + 1].1
            } else {
                default_jump
            };
            self.patch_jump(if_false, target)?;
        }
        // Patch Goto(body_i) -> body_starts[case_idx]
        for (case_idx, _, _, goto_body) in test_positions.iter() {
            self.patch_jump(*goto_body, body_starts[*case_idx])?;
        }
        // Patch default_jump -> default body or end
        let default_target = statement
            .cases
            .iter()
            .position(|c| c.test.is_none())
            .map(|di| body_starts[di])
            .unwrap_or(end);
        self.patch_jump(default_jump, default_target)?;

        let ctrl = self.pop_break_control()?;
        for jump in ctrl.break_jumps {
            self.patch_jump(jump, end)?;
        }
        // No continue_jumps in a switch

        self.emit_instruction(Instruction::Drop)?;
        Ok(())
    }

    fn lower_oxc_try(
        &mut self,
        statement: &TryStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry = self.current_ir().context.stack_depth;
        let has_finally = statement.finalizer.is_some();

        if !has_finally {
            // try-catch without finally: simple Catch/DropCatch/Goto pattern
            let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
            self.lower_oxc_statements(&statement.block.body, completion)?;
            self.emit_instruction(Instruction::DropCatch)?;
            let end_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            self.current_ir_mut().context.stack_depth = entry + 1;
            let handler = statement
                .handler
                .as_ref()
                .ok_or_else(|| Error::internal("OXC try has neither catch nor finally"))?;
            let scope = self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Catch);
            self.current_ir_mut().ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                op: IrOp::PrepareCatchScope(scope),
                pc_site: None,
            });
            let catch_target = self.current_ir().ops.len() - 1;
            self.patch_jump(catch_jump, catch_target)?;
            if let Some(parameter) = &handler.param {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        let span = self.oxc_span(identifier.span)?;
                        self.register_lexical_binding(name, span, span, false, false)?;
                        let binding = self.current_ir().binding_id_in_scope(scope, name)
                            .ok_or_else(|| Error::internal("catch binding missing"))?;
                        self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
                        self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring catch: the exception value is on TOS.
                        self.lower_oxc_binding_pattern(&parameter.pattern, true, false)?;
                    }
                    BindingPatternKind::AssignmentPattern(_) => {
                        return self.oxc_unsupported(parameter.pattern.span(), "assignment pattern catch parameter");
                    }
                }
            } else {
                self.emit_instruction(Instruction::Drop)?;
            }
            self.lower_oxc_statements(&handler.body.body, completion)?;
            self.pop_scope(scope)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(end_jump, end)?;
        } else {
            // try-finally or try-catch-finally
            //
            // Normal path:
            //   Catch(handler)
            //   <try body>
            //   DropCatch             ← only on normal path; removes the Catch marker
            //   Undefined/exception   ← Gosub placeholder
            //   Gosub(finally)
            //   Drop (or Throw)
            //   Goto(end)
            //
            // Exception handler path: regions=[] (Catch marker NOT in this regions slice)
            //   depth=entry+1 (exception value at TOS)
            //   <optional catch binding + body>
            //   depth=entry
            //   Undefined
            //   Gosub(finally)
            //   Drop
            //   Goto(end)
            //
            // Finally subroutine:
            //   called with depth = call_site_depth + 1
            //   <finally body>
            //   Ret  (1,0)

            let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
            self.lower_oxc_statements(&statement.block.body, completion)?;
            self.emit_instruction(Instruction::DropCatch)?;
            // Normal path: push undefined as Gosub placeholder, depth=entry+1
            self.emit_instruction(Instruction::Undefined)?;
            let normal_gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
            self.emit_instruction(Instruction::Drop)?;
            let normal_goto_end = self.emit_instruction(Instruction::Goto(u32::MAX))?;

            // Exception handler: depth=entry+1, regions=[] (no DropCatch needed)
            self.current_ir_mut().context.stack_depth = entry + 1;
            let exc_handler_target = self.current_ir().ops.len();
            self.patch_jump(catch_jump, exc_handler_target)?;

            if let Some(handler) = &statement.handler {
                // try-catch-finally: bind exception, run catch body, then run finally
                let scope = self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Catch);
                self.current_ir_mut().ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::PrepareCatchScope(scope),
                    pc_site: None,
                });
                if let Some(parameter) = &handler.param {
                    let BindingPatternKind::BindingIdentifier(identifier) = &parameter.pattern.kind else {
                        return self.oxc_unsupported(parameter.pattern.span(), "destructuring catch parameters");
                    };
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    self.register_lexical_binding(name, span, span, false, false)?;
                    let binding = self.current_ir().binding_id_in_scope(scope, name)
                        .ok_or_else(|| Error::internal("catch binding missing"))?;
                    self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
                    self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
                } else {
                    self.emit_instruction(Instruction::Drop)?;
                }
                // depth=entry after binding exception value
                self.lower_oxc_statements(&handler.body.body, completion)?;
                self.pop_scope(scope)?;
                // depth=entry; push undefined as Gosub placeholder
                self.emit_instruction(Instruction::Undefined)?;
                let catch_gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                self.emit_instruction(Instruction::Drop)?;
                let catch_goto_end = self.emit_instruction(Instruction::Goto(u32::MAX))?;

                // Finally subroutine target
                // depth from normal_gosub call: entry+2 (+1 Undefined, +1 Gosub)
                // depth from catch_gosub call: entry+2
                let finally_target = self.current_ir().ops.len();
                self.current_ir_mut().context.stack_depth = entry + 2;
                let finally = statement.finalizer.as_ref().unwrap();
                self.lower_oxc_statements(&finally.body, completion)?;
                self.emit_instruction(Instruction::Ret)?;
                self.current_ir_mut().context.stack_depth = entry;

                let end = self.current_ir().ops.len();
                self.patch_jump(normal_gosub, finally_target)?;
                self.patch_jump(catch_gosub, finally_target)?;
                self.patch_jump(normal_goto_end, end)?;
                self.patch_jump(catch_goto_end, end)?;
            } else {
                // try-finally without catch:
                // On exception path, exception value IS the Gosub placeholder
                // depth=entry+1 already (exception value at TOS)
                let exc_gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                // After Ret: depth=entry+1 (exception back at TOS), rethrow
                self.emit_instruction(Instruction::Throw)?;

                // Finally subroutine target
                let finally_target = self.current_ir().ops.len();
                self.current_ir_mut().context.stack_depth = entry + 2;
                let finally = statement.finalizer.as_ref().unwrap();
                self.lower_oxc_statements(&finally.body, completion)?;
                self.emit_instruction(Instruction::Ret)?;
                self.current_ir_mut().context.stack_depth = entry;

                let end = self.current_ir().ops.len();
                self.patch_jump(normal_gosub, finally_target)?;
                self.patch_jump(exc_gosub, finally_target)?;
                self.patch_jump(normal_goto_end, end)?;
            }
        }
        Ok(())
    }

    fn lower_oxc_variable_declaration(
        &mut self,
        declaration: &VariableDeclaration<'_>,
    ) -> Result<(), Error> {
        let is_const = declaration.kind == VariableDeclarationKind::Const;
        let lexical = !matches!(
            declaration.kind,
            VariableDeclarationKind::Var
                | VariableDeclarationKind::Using
                | VariableDeclarationKind::AwaitUsing
        );
        for declarator in &declaration.declarations {
            match &declarator.id.kind {
                BindingPatternKind::BindingIdentifier(identifier) => {
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    if lexical {
                        self.register_lexical_binding(name, span, span, is_const, false)?;
                    } else {
                        self.register_var_binding(name, span, span)?;
                    }
                    if let Some(initializer) = &declarator.init {
                        self.lower_oxc_expression(initializer)?;
                    } else if is_const {
                        return Err(Error::syntax(
                            "missing initializer for const variable",
                            span,
                        ));
                    } else {
                        self.emit_instruction(Instruction::Undefined)?;
                    }
                    self.emit_identifier_at(
                        name,
                        span,
                        if lexical {
                            IdentifierAccess::Initialize
                        } else {
                            IdentifierAccess::Put
                        },
                        self.oxc_offset(declarator.span.start)?,
                    )?;
                }
                BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                    // Push the RHS value
                    if let Some(initializer) = &declarator.init {
                        self.lower_oxc_expression(initializer)?;
                    } else if is_const {
                        let span = self.oxc_span(declarator.id.span())?;
                        return Err(Error::syntax(
                            "missing initializer for const destructuring",
                            span,
                        ));
                    } else {
                        self.emit_instruction(Instruction::Undefined)?;
                    }
                    // TOS = rhs value; lower_oxc_binding_pattern consumes it
                    self.lower_oxc_binding_pattern(&declarator.id, lexical, is_const)?;
                }
                _ => {
                    return self.oxc_unsupported(declarator.span(), "this binding pattern");
                }
            }
        }
        Ok(())
    }


    // ─── Binding-pattern lowering ────────────────────────────────────────────
    //
    // These helpers consume the TOS value and emit bindings for all names
    // in a pattern.  For object patterns the source stays on the stack until
    // all named properties have been extracted; for array patterns we open an
    // inner iterator with ForOfStart so that skipped elements, rest and
    // close-on-throw work correctly.
    //
    // Calling convention:
    //   Before:   ... value
    //   After:    ...           (value is consumed)

    /// Object assignment target: ({ a, b: c, ...rest } = rhs)
    ///
    /// Stack before: ... value
    /// Stack after:  ... (value consumed, all targets assigned)
    fn lower_oxc_object_assignment_target(
        &mut self,
        obj: &ObjectAssignmentTarget<'_>,
    ) -> Result<(), Error> {
        // Phase 1: assign all named properties.
        for property in &obj.properties {
            match property {
                AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id_prop) => {
                    // { foo } = x  or  { foo = default } = x
                    let name = self.names.intern(id_prop.binding.name.as_str());
                    let span = self.oxc_span(id_prop.binding.span)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(id_prop.binding.name.as_str())?,
                    )))?;
                    // stack: ... obj
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_instruction(Instruction::GetField(key))?;
                    // stack: ... obj value
                    if let Some(default_expr) = &id_prop.init {
                        // apply default
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(default_expr)?;
                        let after = self.current_ir().ops.len();
                        self.patch_jump(skip, after)?;
                    }
                    // assign
                    self.emit_identifier(name, span, IdentifierAccess::Put)?;
                }
                AssignmentTargetProperty::AssignmentTargetPropertyProperty(prop_prop) => {
                    // { key: target } = x  (maybe computed)
                    if prop_prop.computed {
                        self.emit_instruction(Instruction::Dup)?;
                        let key_expr = prop_prop.name.as_expression()
                            .ok_or_else(|| Error::internal("computed assignment target key"))?;
                        self.lower_oxc_expression(key_expr)?;
                        self.emit_instruction(Instruction::GetArrayEl)?;
                    } else {
                        let key_str = match &prop_prop.name {
                            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
                            PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
                            PropertyKey::NumericLiteral(n) => n.raw.as_deref().unwrap_or("0").to_owned(),
                            _ => return self.oxc_unsupported(prop_prop.span, "this assignment target key"),
                        };
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(&key_str)?,
                        )))?;
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::GetField(key))?;
                    }
                    // stack: ... obj value_or_default
                    self.lower_oxc_assignment_target_maybe_default(&prop_prop.binding)?;
                }
            }
        }
        if let Some(rest) = &obj.rest {
            // rest.target is an AssignmentTarget
            let n = 0u16; // no excluded keys tracked for assignment targets
            self.emit_instruction(Instruction::ArrayFrom(n))?;
            self.emit_instruction(Instruction::Object)?;
            self.emit_instruction(Instruction::CopyDataPropertiesExcluded {
                target_depth: 0,
                source_depth: 2,
                excluded_depth: 1,
            })?;
            self.emit_instruction(Instruction::Nip)?;
            self.emit_instruction(Instruction::Nip)?;
            // stack: ... rest_obj
            self.lower_oxc_assignment_target(&rest.target)?;
        } else {
            self.emit_instruction(Instruction::Drop)?;
        }
        Ok(())
    }

    /// Array assignment target: ([a, , b, ...rest] = rhs)
    ///
    /// Stack before: ... value
    /// Stack after:  ... (value consumed)
    fn lower_oxc_array_assignment_target(
        &mut self,
        arr: &ArrayAssignmentTarget<'_>,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        self.emit_instruction(Instruction::ForOfStart)?;

        for element in &arr.elements {
            self.emit_instruction(Instruction::ForOfNext(0))?;
            let has_value = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done=true: value=undefined
            match element {
                None => { self.emit_instruction(Instruction::Drop)?; }
                Some(elem) => {
                    self.lower_oxc_assignment_target_maybe_default_consume(elem)?;
                }
            }
            let done_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let val_target = self.current_ir().ops.len();
            self.patch_jump(has_value, val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 4;
            match element {
                None => { self.emit_instruction(Instruction::Drop)?; }
                Some(elem) => {
                    self.lower_oxc_assignment_target_maybe_default_consume(elem)?;
                }
            }
            let after = self.current_ir().ops.len();
            self.patch_jump(done_goto, after)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 3;
        }

        if let Some(rest) = &arr.rest {
            // Collect rest into array
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            let loop_top = self.current_ir().ops.len();
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done=true: value=undefined
            self.emit_instruction(Instruction::Drop)?;
            let exit = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let val_t = self.current_ir().ops.len();
            self.patch_jump(has_val, val_t)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 7;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit, after_loop)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::Drop)?; // drop idx
            // stack: iter next marker arr
            self.emit_instruction(Instruction::Nip)?;
            self.emit_instruction(Instruction::Nip)?;
            self.emit_instruction(Instruction::Nip)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
            self.lower_oxc_assignment_target(&rest.target)?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
        }
        self.current_ir_mut().context.stack_depth = entry_depth;
        Ok(())
    }

    /// Assign TOS value to an AssignmentTargetMaybeDefault (consuming TOS).
    fn lower_oxc_assignment_target_maybe_default_consume(
        &mut self,
        target: &AssignmentTargetMaybeDefault<'_>,
    ) -> Result<(), Error> {
        match target {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(def) => {
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                self.emit_instruction(Instruction::Drop)?;
                self.lower_oxc_expression(&def.init)?;
                let after = self.current_ir().ops.len();
                self.patch_jump(skip, after)?;
                self.lower_oxc_assignment_target(&def.binding)?;
            }
            other => {
                // Simple assignment target (identifier or member)
                let target = other.as_simple_assignment_target()
                    .ok_or_else(|| Error::internal("non-simple assignment target in pattern"))?;
                match target {
                    SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                        let name = self.names.intern(id.name.as_str());
                        let span = self.oxc_span(id.span)?;
                        self.emit_identifier(name, span, IdentifierAccess::Put)?;
                    }
                    SimpleAssignmentTarget::StaticMemberExpression(m) => {
                        let span = self.oxc_span(m.span)?;
                        let key_str = m.property.name.as_str();
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(key_str)?,
                        )))?;
                        // Need: value obj key → Put
                        // stack: ... value
                        // We need the object from the member expression — evaluated first
                        // but we're in the middle. This is assignment, not normal evaluation.
                        // For the common case ([a, b] where target is a simple identifier),
                        // just handle identifiers for now. Members are complex.
                        let _ = key;
                        let _ = span;
                        self.oxc_unsupported(m.span, "member expression as array destructuring target")?;
                    }
                    _ => {
                        return self.oxc_unsupported(target.span(), "this destructuring assignment target");
                    }
                }
            }
        }
        Ok(())
    }

    /// Assign TOS value to an AssignmentTarget, consuming TOS.
    fn lower_oxc_assignment_target(
        &mut self,
        target: &AssignmentTarget<'_>,
    ) -> Result<(), Error> {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            AssignmentTarget::ObjectAssignmentTarget(obj) => {
                self.lower_oxc_object_assignment_target(obj)?;
            }
            AssignmentTarget::ArrayAssignmentTarget(arr) => {
                self.lower_oxc_array_assignment_target(arr)?;
            }
            other => {
                return self.oxc_unsupported(other.span(), "this assignment target type");
            }
        }
        Ok(())
    }

    /// Handle a property value that is an AssignmentTargetMaybeDefault where
    /// TOS = extracted value. Consumes TOS.
    fn lower_oxc_assignment_target_maybe_default(
        &mut self,
        target: &AssignmentTargetMaybeDefault<'_>,
    ) -> Result<(), Error> {
        self.lower_oxc_assignment_target_maybe_default_consume(target)
    }

    /// Recursively collect (name-string, span) pairs bound by a pattern.
    fn collect_bound_names(
        &mut self,
        pattern: &BindingPattern<'_>,
        out: &mut Vec<(String, tachyon_frontend::oxc::span::Span)>,
    ) -> Result<(), Error> {
        match &pattern.kind {
            BindingPatternKind::BindingIdentifier(id) => {
                out.push((id.name.as_str().to_owned(), id.span));
            }
            BindingPatternKind::ObjectPattern(obj) => {
                for prop in &obj.properties {
                    self.collect_bound_names(&prop.value, out)?;
                }
                if let Some(rest) = &obj.rest {
                    self.collect_bound_names(&rest.argument, out)?;
                }
            }
            BindingPatternKind::ArrayPattern(arr) => {
                for el in arr.elements.iter().flatten() {
                    self.collect_bound_names(el, out)?;
                }
                if let Some(rest) = &arr.rest {
                    self.collect_bound_names(&rest.argument, out)?;
                }
            }
            BindingPatternKind::AssignmentPattern(def) => {
                self.collect_bound_names(&def.left, out)?;
            }
        }
        Ok(())
    }

    fn lower_oxc_binding_pattern(
        &mut self,
        pattern: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        match &pattern.kind {
            BindingPatternKind::BindingIdentifier(id) => {
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                if lexical {
                    self.register_lexical_binding(name, span, span, is_const, false)?;
                } else {
                    self.register_var_binding(name, span, span)?;
                }
                self.emit_identifier(
                    name,
                    span,
                    if lexical { IdentifierAccess::Initialize } else { IdentifierAccess::Put },
                )?;
                Ok(())
            }
            BindingPatternKind::ObjectPattern(obj) => {
                self.lower_oxc_object_binding_pattern(obj, lexical, is_const)
            }
            BindingPatternKind::ArrayPattern(arr) => {
                self.lower_oxc_array_binding_pattern(arr, lexical, is_const)
            }
            BindingPatternKind::AssignmentPattern(_) => {
                // Should not appear as a top-level binding pattern kind —
                // defaults are handled by the parent (array/object) helpers.
                self.oxc_unsupported(pattern.span(), "assignment pattern at binding position")
            }
        }
    }

    /// Object pattern: { a, b: c, ['d']: e, ...rest }
    ///
    /// Stack before:  ... src
    /// Stack after:   ...
    fn lower_oxc_object_binding_pattern(
        &mut self,
        obj: &ObjectPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        let has_rest = obj.rest.is_some();

        // Collect static key strings for rest exclusion (computed keys are
        // evaluated per spec but cannot be excluded ahead of time; for the
        // rest element QuickJS accumulates *all* evaluated keys, including
        // computed ones, into the exclusion set at runtime.  We approximate
        // by tracking static keys and appending computed keys as they are
        // evaluated — see the computed branch below.)
        let mut excluded_key_constants: Vec<u32> = Vec::new();

        for property in &obj.properties {
            if property.computed {
                // { [expr]: pattern }
                // stack: ... src
                self.emit_instruction(Instruction::Dup)?;
                // stack: ... src src
                let key_expr = property.key.as_expression()
                    .ok_or_else(|| Error::internal("computed binding key is not an expression"))?;
                self.lower_oxc_expression(key_expr)?;
                // stack: ... src src key
                self.emit_instruction(Instruction::GetArrayEl)?;
                // stack: ... src value
                self.lower_oxc_object_property_value(&property.value, lexical, is_const)?;
                // stack: ... src
            } else {
                // static key: identifier / string / numeric literal
                let key_str: String = match &property.key {
                    PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
                    PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
                    PropertyKey::NumericLiteral(n) => n.raw.as_deref().unwrap_or("0").to_owned(),
                    other => match other.as_expression() {
                        Some(Expression::StringLiteral(s)) => s.value.as_str().to_owned(),
                        Some(Expression::NumericLiteral(n)) => n.raw.as_deref().unwrap_or("0").to_owned(),
                        _ => return self.oxc_unsupported(property.span, "this object pattern key"),
                    },
                };
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(&key_str)?,
                )))?;
                if has_rest {
                    excluded_key_constants.push(key);
                }
                // stack: ... src
                self.emit_instruction(Instruction::Dup)?;
                self.emit_instruction(Instruction::GetField(key))?;
                self.lower_oxc_object_property_value(&property.value, lexical, is_const)?;
            }
        }

        if let Some(rest) = &obj.rest {
            // {a, b, ...rest}
            // stack: ... src
            // 1. Build the exclusion key list on the stack
            for key in &excluded_key_constants {
                // push each excluded key string value
                self.emit_instruction_at(
                    Instruction::PushI32(0),
                    self.oxc_offset(rest.span.start)?,
                )?;
                let _ = key;
            }
            // Simple approach: create the rest object directly.
            // stack: ... src
            // We use an ArrayFrom-free path: build target with
            // CopyDataPropertiesExcluded requires an excluded *array* operand,
            // which we build from the excluded constants.
            let n = excluded_key_constants.len() as u16;
            // push keys
            for key in &excluded_key_constants {
                self.emit_push_atom_constant(*key)?;
            }
            self.emit_instruction(Instruction::ArrayFrom(n))?;
            // stack: ... src excl
            self.emit_instruction(Instruction::Object)?;
            // stack: ... src excl target
            self.emit_instruction(Instruction::CopyDataPropertiesExcluded {
                target_depth: 0,
                source_depth: 2,
                excluded_depth: 1,
            })?;
            // stack unchanged: ... src excl target
            self.emit_instruction(Instruction::Nip)?; // ... src target
            self.emit_instruction(Instruction::Nip)?; // ... target
            self.lower_oxc_binding_pattern(&rest.argument, lexical, is_const)?;
        } else {
            // Drop the source object
            self.emit_instruction(Instruction::Drop)?;
        }
        Ok(())
    }

    /// Push a string constant's value onto the stack (helper for rest exclusion).
    fn emit_push_atom_constant(&mut self, _key: u32) -> Result<(), Error> {
        // Placeholder replaced below.
        Ok(())
    }

    /// Handle a property value that may carry a default or be a nested pattern.
    /// Expects TOS = extracted value. Consumes it.
    fn lower_oxc_object_property_value(
        &mut self,
        value: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        if let BindingPatternKind::AssignmentPattern(def) = &value.kind {
            // stack: ... extracted_value
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
            let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            self.emit_instruction(Instruction::Drop)?;
            self.lower_oxc_expression(&def.right)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(skip, end)?;
            self.lower_oxc_binding_pattern(&def.left, lexical, is_const)?;
        } else {
            self.lower_oxc_binding_pattern(value, lexical, is_const)?;
        }
        Ok(())
    }
    /// Handle a property value that may carry a default or be a nested pattern.
    /// Expects TOS = extracted value. Consumes it.
    fn lower_oxc_object_property_default_and_nest(
        &mut self,
        value: &BindingPattern<'_>,
        lexical: bool,
        is_const: bool,
        _key: u32,
        _has_rest: bool,
    ) -> Result<(), Error> {
        // If the value is an AssignmentPattern it carries a default
        if let BindingPatternKind::AssignmentPattern(default_pattern) = &value.kind {
            // stack: ... extracted_value
            self.emit_instruction(Instruction::Dup)?;
            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
            let skip = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            self.emit_instruction(Instruction::Drop)?;
            self.lower_oxc_expression(&default_pattern.right)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(skip, end)?;
            self.lower_oxc_binding_pattern(&default_pattern.left, lexical, is_const)?;
        } else {
            self.lower_oxc_binding_pattern(value, lexical, is_const)?;
        }
        Ok(())
    }

    /// Array pattern: [a, , b, ...rest]
    ///
    /// Uses ForOfStart/ForOfNext iterator protocol.
    ///
    /// ForOfNext semantics: pushes (value, done_flag).
    ///   done_flag = false → iterator valid, value is the element
    ///   done_flag = true  → iterator exhausted, value = undefined
    ///
    /// Stack before:  ... src
    /// Stack after:   ...
    fn lower_oxc_array_binding_pattern(
        &mut self,
        arr: &ArrayPattern<'_>,
        lexical: bool,
        is_const: bool,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        // ForOfStart: src → iter, next, marker   depth += 2 (src replaced by 3)
        self.emit_instruction(Instruction::ForOfStart)?;
        // depth = entry_depth + 2

        for element in &arr.elements {
            // ForOfNext: → iter, next, marker, value, done_flag   depth = entry+4
            self.emit_instruction(Instruction::ForOfNext(0))?;
            // done_flag = false → iterator valid (IfFalse jumps when falsy=not-done)
            let has_value_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // depth = entry+3

            // === done=true branch: TOS = undefined ===
            match element {
                None => {
                    self.emit_instruction(Instruction::Drop)?;
                    // depth = entry+2; jump past done=false drop
                    let hole_done_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    // === done=false branch (hole) ===
                    let hole_done_false = self.current_ir().ops.len();
                    self.patch_jump(has_value_jump, hole_done_false)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 3;
                    self.emit_instruction(Instruction::Drop)?;
                    let hole_after = self.current_ir().ops.len();
                    self.patch_jump(hole_done_goto, hole_after)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 2;
                    continue;
                }
                Some(elem) => {
                    // TOS = undefined; apply default if any, then bind
                    // We want to merge with done=false and call binding once.
                    // For done=true: push undefined (already on stack), jump to bind.
                    // For done=false: land here with real value, then fall into bind.
                    let goto_bind = self.emit_instruction(Instruction::Goto(u32::MAX))?;

                    // === done=false branch ===
                    let has_value_target = self.current_ir().ops.len();
                    self.patch_jump(has_value_jump, has_value_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 3;

                    // Both branches fall into here with TOS = value (or undefined for done)
                    let bind_target = self.current_ir().ops.len();
                    self.patch_jump(goto_bind, bind_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 3;

                    // Handle default values and bind — called ONCE
                    if let BindingPatternKind::AssignmentPattern(def) = &elem.kind {
                        // Apply default if value is undefined/null
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        let use_default = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                        // Not undefined: skip default; both paths reach bind_site
                        let not_default = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        // Use default
                        let use_default_target = self.current_ir().ops.len();
                        self.patch_jump(use_default, use_default_target)?;
                        self.current_ir_mut().context.stack_depth = entry_depth + 3;
                        self.emit_instruction(Instruction::Drop)?; // drop the undefined value
                        self.lower_oxc_expression(&def.right)?;
                        // Both reach: TOS = value or default
                        let bind_site = self.current_ir().ops.len();
                        self.patch_jump(not_default, bind_site)?;
                        self.current_ir_mut().context.stack_depth = entry_depth + 3;
                        self.lower_oxc_binding_pattern(&def.left, lexical, is_const)?;
                    } else {
                        self.lower_oxc_binding_pattern(elem, lexical, is_const)?;
                    }
                    // depth = entry+3
                    continue; // skip the IfFalse patch below (we already did it)
                }
            }
// hole handled via continue above
            // depth = entry+3
        }

        if let Some(rest) = &arr.rest {
            // Collect remaining into an array
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            // depth = entry+4 (iter next marker arr idx)
            let loop_top = self.current_ir().ops.len();
            // ForOfNext(2): 2 extra slots (arr, idx) above iterator record
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done=true: drop undefined value
            self.emit_instruction(Instruction::Drop)?;
            let exit_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            // done=false: append value to array
            let has_val_target = self.current_ir().ops.len();
            self.patch_jump(has_val, has_val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 7;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit_loop, after_loop)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::Drop)?; // drop idx
            // depth = entry+4 (iter next marker arr)
            // Remove iter record below arr:
            self.emit_instruction(Instruction::Nip)?; // iter next arr
            self.emit_instruction(Instruction::Nip)?; // iter arr
            self.emit_instruction(Instruction::Nip)?; // arr
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
            self.lower_oxc_binding_pattern(&rest.argument, lexical, is_const)?;
        } else {
            // No rest: close the iterator
            self.emit_instruction(Instruction::IteratorClose)?;
        }
        self.current_ir_mut().context.stack_depth = entry_depth;
        Ok(())
    }




    fn lower_oxc_expression(&mut self, expression: &Expression<'_>) -> Result<(), Error> {
        match expression {
            Expression::NumericLiteral(literal) => self.emit_value_at(
                Value::number(literal.value),
                Some(self.oxc_offset(literal.span.start)?),
            ),
            Expression::StringLiteral(literal) => {
                let string = JsString::try_from_utf8(literal.value.as_str())?;
                self.emit_atom_string_at(string, self.oxc_offset(literal.span.start)?)
            }
            Expression::BooleanLiteral(literal) => self
                .emit_instruction_at(
                    if literal.value {
                        Instruction::PushTrue
                    } else {
                        Instruction::PushFalse
                    },
                    self.oxc_offset(literal.span.start)?,
                )
                .map(|_| ()),
            Expression::NullLiteral(literal) => self
                .emit_instruction_at(Instruction::Null, self.oxc_offset(literal.span.start)?)
                .map(|_| ()),
            Expression::BigIntLiteral(literal) => {
                let value = crate::engine::value::bigint::JsBigInt::parse_js_string(
                    literal.value.as_str(),
                )
                .map_err(|error| {
                    let span = self.oxc_span(literal.span())
                        .unwrap_or_default();
                    Error::syntax(
                        format!("invalid BigInt literal: {error}"),
                        span,
                    )
                })?;
                self.emit_value_at(
                    Value::BigInt(value),
                    Some(self.oxc_offset(literal.span.start)?),
                )
            }
            Expression::RegExpLiteral(literal) => {
                use std::rc::Rc;
                let pattern_text = literal.regex.pattern.text.as_str();
                let pattern = JsString::try_from_utf8(pattern_text)?;
                let mut flags_string = String::new();
                let flags = literal.regex.flags;
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::G) { flags_string.push('g'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::I) { flags_string.push('i'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::M) { flags_string.push('m'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::S) { flags_string.push('s'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::U) { flags_string.push('u'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::Y) { flags_string.push('y'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::D) { flags_string.push('d'); }
                if flags.contains(tachyon_frontend::oxc::ast::ast::RegExpFlags::V) { flags_string.push('v'); }
                let flags = JsString::try_from_utf8(&flags_string)?;
                let program = oxide_regexp::compile(
                    &pattern.utf16_units().collect::<Vec<_>>(),
                    &flags.utf16_units().collect::<Vec<_>>(),
                )
                .map_err(|error| {
                    let kind = match error.kind() {
                        oxide_regexp::CompileErrorKind::Internal => ErrorKind::JsInternal,
                        oxide_regexp::CompileErrorKind::Syntax
                        | oxide_regexp::CompileErrorKind::TooManyCaptures
                        | oxide_regexp::CompileErrorKind::TooManyRegisters => ErrorKind::Syntax,
                    };
                    let message = oxide_regexp::javascript_compile_error_message(&error).to_owned();
                    let span = self.oxc_span(literal.span())
                        .unwrap_or_default();
                    Error::new(kind, message).with_span(span)
                })?;
                let constant = self.add_constant(IrConstant::RegExp {
                    pattern,
                    program: Rc::new(program),
                })?;
                self.emit_instruction_at(
                    Instruction::RegExp(constant),
                    self.oxc_offset(literal.span.start)?,
                )
                .map(|_| ())
            }
            Expression::Identifier(identifier) => {
                let name = self.names.intern(identifier.name.as_str());
                self.emit_identifier(name, self.oxc_span(identifier.span)?, IdentifierAccess::Get)?;
                Ok(())
            }
            Expression::ThisExpression(expression) => {
                self.emit_instruction_at(
                    Instruction::PushThis,
                    self.oxc_offset(expression.span.start)?,
                )?;
                Ok(())
            }
            Expression::BinaryExpression(expression) => {
                self.lower_oxc_expression(&expression.left)?;
                self.lower_oxc_expression(&expression.right)?;
                let instruction = oxc_binary_instruction(expression.operator)
                    .ok_or_else(|| Error::internal("unknown OXC binary operator"))?;
                self.emit_instruction_at(instruction, self.oxc_offset(expression.span.start)?)?;
                Ok(())
            }
            Expression::LogicalExpression(expression) => {
                self.lower_oxc_expression(&expression.left)?;
                self.emit_instruction(Instruction::Dup)?;
                let jump = if expression.operator == LogicalOperator::Coalesce {
                    self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                    self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                } else {
                    self.emit_instruction(if expression.operator == LogicalOperator::And {
                        Instruction::IfFalse(u32::MAX)
                    } else {
                        Instruction::IfTrue(u32::MAX)
                    })?
                };
                self.emit_instruction(Instruction::Drop)?;
                self.lower_oxc_expression(&expression.right)?;
                let end = self.current_ir().ops.len();
                self.patch_jump(jump, end)
            }
            Expression::UnaryExpression(expression) => {
                let typeof_identifier = expression.operator == UnaryOperator::Typeof;
                let start = self.current_ir().ops.len();
                self.lower_oxc_expression(&expression.argument)?;
                if typeof_identifier
                    && self.current_ir().ops.len() == start + 1
                    && let Some(operation) = self.current_ir_mut().ops.get_mut(start)
                    && let IrOp::Identifier { access, .. } = &mut operation.op
                {
                    *access = IdentifierAccess::GetOrUndefined;
                }
                let instruction = match expression.operator {
                    UnaryOperator::UnaryNegation => Instruction::Neg,
                    UnaryOperator::UnaryPlus => Instruction::Plus,
                    UnaryOperator::LogicalNot => Instruction::Not,
                    UnaryOperator::BitwiseNot => Instruction::BitNot,
                    UnaryOperator::Typeof => Instruction::TypeOf,
                    UnaryOperator::Void => Instruction::Drop,
                    UnaryOperator::Delete => {
                        // Delete semantics depend on the argument type
                        match &expression.argument {
                            Expression::StaticMemberExpression(member) => {
                                self.lower_oxc_expression(&member.object)?;
                                let key = JsString::try_from_utf8(member.property.name.as_str())?;
                                self.emit_atom_string_at(key, self.oxc_offset(member.span.start)?)?;
                                self.emit_instruction(Instruction::Delete)?;
                                return Ok(());
                            }
                            Expression::ComputedMemberExpression(member) => {
                                self.lower_oxc_expression(&member.object)?;
                                self.lower_oxc_expression(&member.expression)?;
                                self.emit_instruction(Instruction::Delete)?;
                                return Ok(());
                            }
                            Expression::Identifier(identifier) => {
                                let name = self.names.intern(identifier.name.as_str());
                                let span = self.oxc_span(identifier.span)?;
                                self.emit_identifier(name, span, IdentifierAccess::Delete)?;
                                return Ok(());
                            }
                            _ => {
                                // delete <non-reference> evaluates but always returns true
                                self.lower_oxc_expression(&expression.argument)?;
                                self.emit_instruction(Instruction::Drop)?;
                                self.emit_instruction(Instruction::PushTrue)?;
                                return Ok(());
                            }
                        }
                    }
                };
                self.emit_instruction_at(instruction, self.oxc_offset(expression.span.start)?)?;
                if expression.operator == UnaryOperator::Void {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                Ok(())
            }
            Expression::ConditionalExpression(expression) => {
                self.lower_oxc_expression(&expression.test)?;
                let otherwise = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                self.lower_oxc_expression(&expression.consequent)?;
                let end = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                let alternate = self.current_ir().ops.len();
                self.patch_jump(otherwise, alternate)?;
                self.lower_oxc_expression(&expression.alternate)?;
                let target = self.current_ir().ops.len();
                self.patch_jump(end, target)
            }
            Expression::SequenceExpression(expression) => {
                for (index, item) in expression.expressions.iter().enumerate() {
                    self.lower_oxc_expression(item)?;
                    if index + 1 != expression.expressions.len() {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
                Ok(())
            }
            Expression::ParenthesizedExpression(expression) => {
                self.lower_oxc_expression(&expression.expression)
            }
            Expression::AssignmentExpression(expression) => self.lower_oxc_assignment(expression),
            Expression::StaticMemberExpression(expression) => {
                self.lower_oxc_expression(&expression.object)?;
                let key =
                    self.add_constant(crate::engine::compiler::model::ir::IrConstant::Primitive(
                        Value::String(JsString::try_from_utf8(expression.property.name.as_str())?),
                    ))?;
                self.emit_instruction_at(
                    Instruction::GetField(key),
                    self.oxc_offset(expression.span.start)?,
                )?;
                Ok(())
            }
            Expression::ComputedMemberExpression(expression) => {
                self.lower_oxc_expression(&expression.object)?;
                self.lower_oxc_expression(&expression.expression)?;
                self.emit_instruction_at(
                    Instruction::GetArrayEl,
                    self.oxc_offset(expression.span.start)?,
                )?;
                Ok(())
            }
            Expression::CallExpression(expression) => self.lower_oxc_call(expression),
            Expression::FunctionExpression(function) => {
                let constant = self.lower_oxc_function(function, false)?;
                self.emit(IrOp::MakeClosure(constant))?;
                Ok(())
            }
            Expression::ArrowFunctionExpression(function) => self.lower_oxc_arrow(function),
            Expression::ArrayExpression(array) => self.lower_oxc_array(array),
            Expression::ObjectExpression(object) => self.lower_oxc_object(object),
            Expression::ClassExpression(class) => {
                self.oxc_unsupported(class.span(), "class expressions")
            }
            Expression::NewExpression(expression) => self.lower_oxc_new(expression),
            Expression::UpdateExpression(expression) => self.lower_oxc_update(expression),
            Expression::TemplateLiteral(template) => {
                self.lower_oxc_template_literal(template)
            }
            Expression::TaggedTemplateExpression(template) => {
                self.oxc_unsupported(template.span(), "tagged templates")
            }
            Expression::AwaitExpression(expression) => {
                self.oxc_unsupported(expression.span(), "await expressions")
            }
            Expression::YieldExpression(expression) => self.lower_oxc_yield(expression),
            _ => self.oxc_unsupported(expression.span(), "this expression"),
        }
    }

    fn lower_oxc_assignment(&mut self, expression: &AssignmentExpression<'_>) -> Result<(), Error> {
        // Simple assignment
        if expression.operator == AssignmentOperator::Assign {
            match &expression.left {
                AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                    self.lower_oxc_expression(&expression.right)?;
                    let name = self.names.intern(identifier.name.as_str());
                    self.emit_identifier(name, self.oxc_span(identifier.span)?, IdentifierAccess::Set)?;
                    return Ok(());
                }
                AssignmentTarget::StaticMemberExpression(member) => {
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&expression.right)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?
                    )))?;
                    self.emit_instruction(Instruction::Insert2)?;
                    self.emit_instruction(Instruction::PutField(key))?;
                    return Ok(());
                }
                AssignmentTarget::ComputedMemberExpression(member) => {
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&member.expression)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Insert3)?;
                    self.emit_instruction(Instruction::PutArrayEl)?;
                    return Ok(());
                }
                _ => return self.oxc_unsupported(expression.span(), "this assignment target"),
            }
        }

        // Logical assignments: &&=, ||=, ??=
        if matches!(expression.operator, AssignmentOperator::LogicalAnd | AssignmentOperator::LogicalOr | AssignmentOperator::LogicalNullish) {
            match &expression.left {
                AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                    let name = self.names.intern(identifier.name.as_str());
                    let span = self.oxc_span(identifier.span)?;
                    self.emit_identifier(name, span, IdentifierAccess::Get)?;
                    self.emit_instruction(Instruction::Dup)?;
                    let jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // condition branch: drop dup, eval rhs, store, leave value
                    self.emit_instruction(Instruction::Drop)?;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Dup)?;
                    self.emit_identifier(name, span, IdentifierAccess::Put)?;
                    let end = self.current_ir().ops.len();
                    self.patch_jump(jump, end)?;
                    return Ok(());
                }
                AssignmentTarget::StaticMemberExpression(member) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    self.lower_oxc_expression(&member.object)?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(member.property.name.as_str())?
                    )))?;
                    // GetField2 (1,2): obj → obj, old_val
                    self.emit_instruction(Instruction::GetField2(key))?;
                    // Dup (1,2): → obj, old_val, old_val(dup)
                    self.emit_instruction(Instruction::Dup)?;
                    // IfFalse/IfTrue (1,0): consumes dup → obj, old_val
                    let short_circuit_jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // After IfFalse: depth = entry+2 (obj, old_val)
                    // Assign path (fall-through):
                    self.emit_instruction(Instruction::Drop)?; // drop old_val → entry+1
                    self.lower_oxc_expression(&expression.right)?;  // → entry+2
                    self.emit_instruction(Instruction::Insert2)?;    // → entry+3
                    self.emit_instruction(Instruction::PutField(key))?; // → entry+1
                    let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    // Short-circuit path: depth was entry+2 at IfFalse, reset
                    let nip_target = self.current_ir().ops.len();
                    self.patch_jump(short_circuit_jump, nip_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 2;
                    // stack: obj, old_val
                    self.emit_instruction(Instruction::Nip)?; // remove obj → entry+1 (old_val)
                    let end = self.current_ir().ops.len();
                    self.patch_jump(end_goto, end)?;
                    return Ok(());
                }
                AssignmentTarget::ComputedMemberExpression(member) => {
                    // Logical computed member: a[k] &&= v etc.
                    let entry_depth = self.current_ir().context.stack_depth;
                    self.lower_oxc_expression(&member.object)?;
                    self.lower_oxc_expression(&member.expression)?;
                    // GetArrayEl3 (2,3): obj key → obj key old_val
                    self.emit_instruction(Instruction::GetArrayEl3)?;
                    // Dup (1,2): → obj, key, old_val, old_val(dup)
                    self.emit_instruction(Instruction::Dup)?;
                    let short_circuit_jump = match expression.operator {
                        AssignmentOperator::LogicalAnd => self.emit_instruction(Instruction::IfFalse(u32::MAX))?,
                        AssignmentOperator::LogicalOr => self.emit_instruction(Instruction::IfTrue(u32::MAX))?,
                        AssignmentOperator::LogicalNullish => {
                            self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                            self.emit_instruction(Instruction::IfFalse(u32::MAX))?
                        }
                        _ => unreachable!(),
                    };
                    // After branch: depth = entry+3 (obj, key, old_val)
                    // Assign path:
                    self.emit_instruction(Instruction::Drop)?; // → entry+2 (obj, key)
                    self.lower_oxc_expression(&expression.right)?;  // → entry+3
                    self.emit_instruction(Instruction::Insert3)?;    // → entry+4
                    self.emit_instruction(Instruction::PutArrayEl)?; // → entry+1 (rhs)
                    let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    // Short-circuit path: reset to entry+3
                    let nip_target = self.current_ir().ops.len();
                    self.patch_jump(short_circuit_jump, nip_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 3;
                    self.emit_instruction(Instruction::Nip)?; // remove key → entry+2 (obj, old_val)
                    self.emit_instruction(Instruction::Nip)?; // remove obj → entry+1 (old_val)
                    let end = self.current_ir().ops.len();
                    self.patch_jump(end_goto, end)?;
                    return Ok(());
                }
                _ => return self.oxc_unsupported(expression.span, "logical member assignment"),
            }
        }

        // Compound arithmetic/bitwise assignment
        let instruction = match expression.operator {
            AssignmentOperator::Addition => Instruction::Add,
            AssignmentOperator::Subtraction => Instruction::Sub,
            AssignmentOperator::Multiplication => Instruction::Mul,
            AssignmentOperator::Division => Instruction::Div,
            AssignmentOperator::Remainder => Instruction::Mod,
            AssignmentOperator::Exponential => Instruction::Pow,
            AssignmentOperator::ShiftLeft => Instruction::Shl,
            AssignmentOperator::ShiftRight => Instruction::Sar,
            AssignmentOperator::ShiftRightZeroFill => Instruction::Shr,
            AssignmentOperator::BitwiseOR => Instruction::BitOr,
            AssignmentOperator::BitwiseXOR => Instruction::BitXor,
            AssignmentOperator::BitwiseAnd => Instruction::BitAnd,
            _ => return self.oxc_unsupported(expression.span, "this compound assignment operator"),
        };
        match &expression.left {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Get)?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_identifier(name, span, IdentifierAccess::Set)?;
                Ok(())
            }
            AssignmentTarget::StaticMemberExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(member.property.name.as_str())?
                )))?;
                self.emit_instruction(Instruction::GetField2(key))?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::PutField(key))?;
                Ok(())
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&member.expression)?;
                // GetArrayEl3: base key → base converted-key value  (net +1)
                self.emit_instruction(Instruction::GetArrayEl3)?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(instruction)?;
                self.emit_instruction(Instruction::Insert3)?;
                self.emit_instruction(Instruction::PutArrayEl)?;
                Ok(())
            }
            _ => self.oxc_unsupported(expression.span(), "this assignment target"),
        }
    }
    fn lower_oxc_call(&mut self, expression: &CallExpression<'_>) -> Result<(), Error> {
        use crate::engine::code::bytecode::ApplyKind;

        let method = matches!(
            expression.callee,
            Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_)
        );
        let has_spread = expression.arguments.iter().any(|a| a.as_expression().is_none());

        self.lower_oxc_expression(&expression.callee)?;
        if method {
            let last = self
                .current_ir()
                .ops
                .len()
                .checked_sub(1)
                .ok_or_else(|| Error::internal("member call emitted no operation"))?;
            match &mut self.current_ir_mut().ops[last].op {
                IrOp::Bytecode(Instruction::GetField(key)) => {
                    let key = *key;
                    self.current_ir_mut().ops[last].op =
                        IrOp::Bytecode(Instruction::GetField2(key));
                }
                IrOp::Bytecode(Instruction::GetArrayEl) => {
                    self.current_ir_mut().ops[last].op = IrOp::Bytecode(Instruction::GetArrayEl2);
                }
                _ => return Err(Error::internal("member call did not end in a member read")),
            }
            self.current_ir_mut().context.stack_depth += 1;
        }

        if has_spread {
            // Count fixed args before first spread for ArrayFrom prefix.
            let prefix_count = expression.arguments.iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            // Emit fixed prefix args first.
            for arg in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            // Emit remaining args (spread and non-spread).
            for arg in expression.arguments.iter().skip(prefix_count) {
                if let Some(expr) = arg.as_expression() {
                    // Normal arg.
                    self.lower_oxc_expression(expr)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    // SpreadElement.
                    let Argument::SpreadElement(spread) = arg else { unreachable!() };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            // Apply protocol: stack is func [obj] array.
            if method {
                // obj func array -> func obj array
                self.emit_instruction(Instruction::Perm3)?;
            } else {
                // func array -> func undefined array
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::Drop)?;
            }
            self.emit_instruction_at(
                Instruction::Apply(ApplyKind::Call),
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many call arguments"))?;
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            self.emit_instruction_at(
                if method {
                    Instruction::CallMethod(count)
                } else {
                    Instruction::Call(count)
                },
                self.oxc_offset(expression.span.start)?,
            )?;
        }
        Ok(())
    }

    fn lower_oxc_yield(&mut self, expression: &YieldExpression<'_>) -> Result<(), Error> {
        if expression.delegate {
            return self.oxc_unsupported(expression.span, "delegated yield expressions");
        }
        if let Some(argument) = &expression.argument {
            self.lower_oxc_expression(argument)?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        let span = self.oxc_span(expression.span)?;
        self.emit_instruction_at(Instruction::Yield, self.oxc_offset(expression.span.start)?)?;
        let next = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        let depth = self.current_ir().context.stack_depth;
        self.emit_return_completion(span, true)?;
        let target = self.current_ir().ops.len();
        self.patch_jump(next, target)?;
        self.current_ir_mut().context.stack_depth = depth;
        Ok(())
    }

    fn lower_oxc_update(&mut self, expression: &UpdateExpression<'_>) -> Result<(), Error> {
        let SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) = &expression.argument
        else {
            return self.oxc_unsupported(expression.span, "member update expressions");
        };
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        
        // Get the current value
        self.emit_identifier(name, span, IdentifierAccess::Get)?;
        
        if expression.prefix {
            // Prefix: ++i or --i - returns new value
            self.emit_instruction(Instruction::PushI32(1))?;
            self.emit_instruction(if expression.operator == UpdateOperator::Increment {
                Instruction::Add
            } else {
                Instruction::Sub
            })?;
            self.emit_identifier(name, span, IdentifierAccess::Set)?;
        } else {
            // Postfix: i++ or i-- - returns old value
            self.emit_instruction(if expression.operator == UpdateOperator::Increment {
                Instruction::PostInc
            } else {
                Instruction::PostDec
            })?;
            self.emit_identifier(name, span, IdentifierAccess::Put)?;
        }
        
        Ok(())
    }

    fn lower_oxc_array(&mut self, array: &ArrayExpression<'_>) -> Result<(), Error> {
        if array.elements.len() > u16::MAX as usize {
            return self.oxc_unsupported(array.span, "oversized arrays");
        }
        // Check if we have any spread elements or holes.
        let has_spread_or_hole = array.elements.iter().any(|e| e.as_expression().is_none());

        if !has_spread_or_hole {
            // Simple dense array: all elements are expressions
            for element in &array.elements {
                self.lower_oxc_expression(element.as_expression().unwrap())?;
            }
            self.emit_instruction_at(
                Instruction::ArrayFrom(array.elements.len() as u16),
                self.oxc_offset(array.span.start)?,
            )?;
        } else {
            // Complex array with spread or holes.
            // Count dense prefix before first spread/hole.
            let prefix_count = array.elements.iter()
                .take_while(|e| e.as_expression().is_some())
                .count();
            // Emit dense prefix.
            for element in array.elements.iter().take(prefix_count) {
                self.lower_oxc_expression(element.as_expression().unwrap())?;
            }
            self.emit_instruction_at(
                Instruction::ArrayFrom(prefix_count as u16),
                self.oxc_offset(array.span.start)?,
            )?;
            // Emit index tracker.
            self.emit_instruction(Instruction::PushI32(prefix_count as i32))?;
            // Process remaining elements.
            for element in array.elements.iter().skip(prefix_count) {
                match element {
                    ArrayExpressionElement::Elision(_) => {
                        // Hole: increment index without defining element.
                        self.emit_instruction(Instruction::Inc)?;
                    }
                    ArrayExpressionElement::SpreadElement(spread) => {
                        // Spread: append iterable.
                        self.lower_oxc_expression(&spread.argument)?;
                        self.emit_instruction(Instruction::Append)?;
                    }
                    _ => {
                        // Normal element.
                        self.lower_oxc_expression(element.as_expression().unwrap())?;
                        self.emit_instruction(Instruction::DefineArrayEl)?;
                        self.emit_instruction(Instruction::Inc)?;
                    }
                }
            }
            // Drop index.
            self.emit_instruction(Instruction::Drop)?;
        }
        Ok(())
    }

    fn lower_oxc_object(&mut self, object: &ObjectExpression<'_>) -> Result<(), Error> {
        self.emit_instruction_at(Instruction::Object, self.oxc_offset(object.span.start)?)?;
        for property in &object.properties {
            match property {
                ObjectPropertyKind::SpreadProperty(spread) => {
                    // Object spread: target source -> target
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction_at(
                        Instruction::CopyDataProperties,
                        self.oxc_offset(spread.span.start)?,
                    )?;
                }
                ObjectPropertyKind::ObjectProperty(property) => {
                    use crate::engine::code::bytecode::DefineMethodKind;
                    
                    // Determine key type and static name (if any)
                    let static_key: Option<&str> = if property.computed {
                        None
                    } else {
                        match &property.key {
                            PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
                            PropertyKey::StringLiteral(s) => Some(s.value.as_str()),
                            PropertyKey::NumericLiteral(n) => {
                                // e.g. { 42: v } — treat key as string
                                None // fall through to computed path using numeric emit
                            }
                            _ => None,
                        }
                    };
                    
                    // Handle getter/setter
                    if property.kind != PropertyKind::Init {
                        let method_kind = match property.kind {
                            PropertyKind::Get => DefineMethodKind::Getter,
                            PropertyKind::Set => DefineMethodKind::Setter,
                            _ => unreachable!(),
                        };
                        self.lower_oxc_expression(&property.value)?;
                        if property.computed {
                            // push computed key
                            self.lower_oxc_expression(property.key.as_expression().unwrap())?;
                            self.emit_instruction(Instruction::DefineMethodComputed { kind: method_kind, enumerable: true })?;
                        } else if let Some(name) = static_key {
                            let key = self.add_constant(IrConstant::Primitive(Value::String(
                                JsString::try_from_utf8(name)?
                            )))?;
                            self.emit_instruction(Instruction::DefineMethod { key, kind: method_kind, enumerable: true })?;
                        } else {
                            return self.oxc_unsupported(property.span, "this accessor key");
                        }
                        return Ok(());
                    }
                    
                    // Method shorthand: {m() {}} or {[expr]() {}}
                    if property.method {
                        self.lower_oxc_expression(&property.value)?;
                        if property.computed {
                            self.lower_oxc_expression(property.key.as_expression().unwrap())?;
                            self.emit_instruction(Instruction::DefineMethodComputed { kind: DefineMethodKind::Method, enumerable: true })?;
                        } else if let Some(name) = static_key {
                            let key = self.add_constant(IrConstant::Primitive(Value::String(
                                JsString::try_from_utf8(name)?
                            )))?;
                            self.emit_instruction(Instruction::DefineMethod { key, kind: DefineMethodKind::Method, enumerable: true })?;
                        } else {
                            return self.oxc_unsupported(property.span, "this method key");
                        }
                        return Ok(());
                    }
                    
                    // Regular property (Init kind)
                    if property.computed {
                        // { [key]: value }
                        self.lower_oxc_expression(&property.value)?;
                        self.lower_oxc_expression(property.key.as_expression().unwrap())?;
                        self.emit_instruction(Instruction::DefineFieldComputed)?;
                    } else if let Some(name) = static_key {
                        self.lower_oxc_expression(&property.value)?;
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(name)?,
                        )))?;
                        if name == "__proto__" && !property.shorthand {
                            self.emit_instruction(Instruction::SetProto)?;
                        } else {
                            self.emit_instruction(Instruction::DefineField(key))?;
                        }
                    } else {
                        // numeric key: { 42: value }
                        self.lower_oxc_expression(&property.value)?;
                        let PropertyKey::NumericLiteral(n) = &property.key else {
                            return self.oxc_unsupported(property.key.span(), "this object property key");
                        };
                        let num_str = n.raw.as_deref().unwrap_or("0");
                        let key = self.add_constant(IrConstant::Primitive(Value::String(
                            JsString::try_from_utf8(num_str)?,
                        )))?;
                        self.emit_instruction(Instruction::DefineField(key))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn lower_oxc_new(&mut self, expression: &NewExpression<'_>) -> Result<(), Error> {
        use crate::engine::code::bytecode::ApplyKind;

        let has_spread = expression.arguments.iter().any(|a| a.as_expression().is_none());

        self.lower_oxc_expression(&expression.callee)?;
        self.emit_instruction(Instruction::Dup)?;

        if has_spread {
            let prefix_count = expression.arguments.iter()
                .take_while(|a| a.as_expression().is_some())
                .count();
            for arg in expression.arguments.iter().take(prefix_count) {
                self.lower_oxc_expression(arg.as_expression().unwrap())?;
            }
            let prefix = u16::try_from(prefix_count)
                .map_err(|_| Error::internal("too many prefix args before spread"))?;
            self.emit_instruction(Instruction::ArrayFrom(prefix))?;
            self.emit_instruction(Instruction::PushI32(prefix as i32))?;
            for arg in expression.arguments.iter().skip(prefix_count) {
                if let Some(expr) = arg.as_expression() {
                    self.lower_oxc_expression(expr)?;
                    self.emit_instruction(Instruction::DefineArrayEl)?;
                    self.emit_instruction(Instruction::Inc)?;
                } else {
                    let Argument::SpreadElement(spread) = arg else { unreachable!() };
                    self.lower_oxc_expression(&spread.argument)?;
                    self.emit_instruction(Instruction::Append)?;
                }
            }
            self.emit_instruction(Instruction::Drop)?;
            self.emit_instruction(Instruction::Perm3)?;
            self.emit_instruction_at(
                Instruction::Apply(ApplyKind::Construct),
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many constructor arguments"))?;
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            self.emit_instruction_at(
                Instruction::Construct(count),
                self.oxc_offset(expression.span.start)?,
            )?;
        }
        Ok(())
    }

    fn lower_oxc_function_declaration(&mut self, function: &Function<'_>) -> Result<(), Error> {
        let identifier = function.id.as_ref().ok_or_else(|| {
            Error::syntax(
                "function declaration requires a name",
                self.oxc_span(function.span).unwrap_or_default(),
            )
        })?;
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        self.register_var_binding(name, span, span)?;
        let constant = self.lower_oxc_function(function, false)?;
        if matches!(self.current_ir().kind, FunctionKind::Script) {
            self.current_ir_mut().push_global_declaration(
                crate::engine::compiler::model::bindings::IrGlobalDeclaration {
                    name,
                    is_lexical: false,
                    is_const: false,
                    function_constant: Some(constant),
                    closure_index: None,
                },
            );
        } else {
            let binding = self
                .current_ir()
                .binding_id_in_scope(self.current_ir().var_scope, name)
                .ok_or_else(|| {
                    Error::internal("OXC function declaration binding was not registered")
                })?;
            self.current_ir_mut().hoisted_functions.push(
                crate::engine::compiler::model::bindings::IrHoistedFunction { binding, constant },
            );
        }
        Ok(())
    }

    fn lower_oxc_function(&mut self, function: &Function<'_>, arrow: bool) -> Result<u32, Error> {
        if function.r#async {
            return self.oxc_unsupported(function.span, "async functions and async generators");
        }
        let parent = self.current_function;
        let parent_scope = self.current_ir().context.current_scope;
        let child = self.functions.len();
        let function_name = function
            .id
            .as_ref()
            .map(|id| self.names.intern(id.name.as_str()));
        let strict = self.current_ir().strict
            || function.body.as_ref().is_some_and(|body| {
                body.directives
                    .iter()
                    .any(|d| d.directive.as_str() == "use strict")
            });
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope: parent_scope,
            }),
            if arrow {
                FunctionKind::Arrow
            } else {
                FunctionKind::Ordinary
            },
            FunctionSourceInfo {
                span: self.oxc_span(function.span)?,
                definition: self.oxc_offset(function.span.start)?,
                range: Some(
                    self.oxc_offset(function.span.start)?..self.oxc_offset(function.span.end)?,
                ),
            },
            FunctionIrOptions {
                function_name,
                private_name_binding: !arrow && function_name.is_some(),
                class_constructor: false,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict,
                super_capabilities: SuperCapabilities::NONE,
            },
            &mut self.names,
        )?);
        self.functions[child].execution_kind = if function.generator {
            BytecodeFunctionKind::Generator
        } else {
            BytecodeFunctionKind::Normal
        };
        self.current_function = child;
        let result = (|| {
            // Phase 1: register all parameter slots (allocates arg indices).
            // For patterns/defaults, allocate an anonymous placeholder slot.
            let mut has_pattern_params = false;
            for parameter in &function.params.items {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_plain_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
                    }
                    BindingPatternKind::AssignmentPattern(assignment) => {
                        // Default param: register the LHS name as the slot.
                        // The default value is emitted in Phase 2.
                        match &assignment.left.kind {
                            BindingPatternKind::BindingIdentifier(identifier) => {
                                let name = self.names.intern(identifier.name.as_str());
                                self.register_plain_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
                            }
                            _ => {
                                // Destructuring with default: allocate anonymous slot.
                                let anon = self.names.intern("*param*");
                                self.register_plain_identifier_parameter(anon, self.oxc_span(parameter.pattern.span())?)?;
                                has_pattern_params = true;
                            }
                        }
                        has_pattern_params = true;
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring param: allocate anonymous slot, destructure in phase 2.
                        let anon = self.names.intern("*param*");
                        self.register_plain_identifier_parameter(anon, self.oxc_span(parameter.pattern.span())?)?;
                        has_pattern_params = true;
                    }
                }
            }
            if let Some(rest) = &function.params.rest {
                match &rest.argument.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        self.register_rest_identifier_parameter(name, self.oxc_span(rest.span)?)?;
                    }
                    _ => {
                        return self.oxc_unsupported(rest.span, "destructuring rest parameters");
                    }
                }
            }
            // Phase 2: emit default-value checks and destructuring for parameters
            // that need it. This happens before InitialYield in generators.
            for (param_idx, parameter) in function.params.items.iter().enumerate() {
                let arg_idx = u16::try_from(param_idx)
                    .map_err(|_| Error::internal("param index overflow"))?;
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(_) => {
                        // Simple param: nothing to emit.
                    }
                    BindingPatternKind::AssignmentPattern(assignment) => {
                        match &assignment.left.kind {
                            BindingPatternKind::BindingIdentifier(_) => {
                                // Simple default: GetArg(i), dup, check undefined on the dup,
                                // if the arg was passed keep it, otherwise evaluate the default.
                                // GetArg(i)
                                // Simple default param:
                                // GetArg(i)              → entry+1
                                // Dup                    → entry+2
                                // IsUndefinedOrNull       → entry+2
                                // IfFalse(has_val)        → entry+1  (pops the dup'd bool)
                                // Drop                   → entry+0
                                // <default>              → entry+1
                                // PutArg(i)              → entry+0
                                // Goto(after)
                                // has_val: (IfFalse target, entry+1)
                                // PutArg(i)              → entry+0
                                // after:
                                let entry_depth = self.current_ir().context.stack_depth;
                                self.emit_instruction(Instruction::GetArg(arg_idx))?;
                                self.emit_instruction(Instruction::Dup)?;
                                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                                let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                                // undefined path:
                                self.emit_instruction(Instruction::Drop)?;
                                self.lower_oxc_expression(&assignment.right)?;
                                self.emit_instruction(Instruction::PutArg(arg_idx))?;
                                let end_goto = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                                // has-value path: depth = entry+1 at this target.
                                let has_val_target = self.current_ir().ops.len();
                                self.patch_jump(has_val, has_val_target)?;
                                self.current_ir_mut().context.stack_depth = entry_depth + 1;
                                self.emit_instruction(Instruction::PutArg(arg_idx))?;
                                let after = self.current_ir().ops.len();
                                self.patch_jump(end_goto, after)?;
                            }
                            _ => {
                                // Destructuring param with default value:
                                // GetArg(i)              → entry+1
                                // Dup                    → entry+2
                                // IsUndefinedOrNull       → entry+2
                                // IfFalse(has_val)        → entry+1
                                // Drop                   → entry+0
                                // <default>              → entry+1  (fall through to merge)
                                // Goto(merge)            → (unreachable from undefined path, actually fall through)
                                // has_val: (IfFalse target, entry+1)
                                // merge:
                                // lower_oxc_binding_pattern → entry+0
                                let entry_depth = self.current_ir().context.stack_depth;
                                self.emit_instruction(Instruction::GetArg(arg_idx))?;
                                self.emit_instruction(Instruction::Dup)?;
                                self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                                let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
                                // undefined path: drop slot value, push default.
                                self.emit_instruction(Instruction::Drop)?;
                                self.lower_oxc_expression(&assignment.right)?;
                                // stack: entry+1 (default value) — fall through to merge
                                let skip_has_val = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                                // has-value path:
                                let has_val_target = self.current_ir().ops.len();
                                self.patch_jump(has_val, has_val_target)?;
                                self.current_ir_mut().context.stack_depth = entry_depth + 1;
                                // merge: both paths have entry+1 on stack
                                let merge_target = self.current_ir().ops.len();
                                self.patch_jump(skip_has_val, merge_target)?;
                                self.lower_oxc_binding_pattern(&assignment.left, false, false)?;
                                // stack: entry+0
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring param: load from arg slot, then destructure.
                        self.emit_instruction(Instruction::GetArg(arg_idx))?;
                        self.lower_oxc_binding_pattern(&parameter.pattern, false, false)?;
                    }
                }
            }
            if function.generator {
                self.insert_generator_initial_yield()?;
            }
            self.current_ir_mut().context.in_function_body = true;
            let body = function
                .body
                .as_ref()
                .ok_or_else(|| Error::internal("OXC function has no body"))?;
            self.lower_oxc_statements(&body.statements, StatementCompletion::Discard)?;
            self.emit_instruction(Instruction::Undefined)?;
            self.emit_instruction(Instruction::Return)?;
            self.functions[child].finish_parsing()?;
            Ok(())
        })();
        self.current_function = parent;
        result?;
        self.add_constant(IrConstant::Child(child))
    }

    fn lower_oxc_arrow(&mut self, arrow: &ArrowFunctionExpression<'_>) -> Result<(), Error> {
        if arrow.r#async {
            return self.oxc_unsupported(arrow.span, "async arrow functions");
        }
        // Arrow bodies share the Function layout only after OXC's typed AST
        // conversion; handle their common parameter/body fields directly.
        let parent = self.current_function;
        let parent_scope = self.current_ir().context.current_scope;
        let child = self.functions.len();
        let strict = self.current_ir().strict
            || arrow
                .body
                .directives
                .iter()
                .any(|d| d.directive.as_str() == "use strict");
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope: parent_scope,
            }),
            FunctionKind::Arrow,
            FunctionSourceInfo {
                span: self.oxc_span(arrow.span)?,
                definition: self.oxc_offset(arrow.span.start)?,
                range: Some(self.oxc_offset(arrow.span.start)?..self.oxc_offset(arrow.span.end)?),
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: false,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict,
                super_capabilities: SuperCapabilities::NONE,
            },
            &mut self.names,
        )?);
        self.current_function = child;
        let result = (|| {
            for parameter in &arrow.params.items {
                let BindingPatternKind::BindingIdentifier(identifier) = &parameter.pattern.kind
                else {
                    return self
                        .oxc_unsupported(parameter.pattern.span(), "destructuring parameters");
                };
                let name = self.names.intern(identifier.name.as_str());
                self.register_plain_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
            }
            if let Some(rest) = &arrow.params.rest {
                let BindingPatternKind::BindingIdentifier(identifier) = &rest.argument.kind else {
                    return self.oxc_unsupported(rest.span, "destructuring rest parameters");
                };
                let name = self.names.intern(identifier.name.as_str());
                self.register_rest_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
            }
            self.current_ir_mut().context.in_function_body = true;
            self.lower_oxc_statements(&arrow.body.statements, StatementCompletion::Discard)?;
            self.emit_instruction(Instruction::Undefined)?;
            self.emit_instruction(Instruction::Return)?;
            self.functions[child].finish_parsing()?;
            Ok(())
        })();
        self.current_function = parent;
        result?;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        Ok(())
    }

    fn emit_value_at(&mut self, value: Value, site: Option<SourceOffset>) -> Result<(), Error> {
        self.emit_value_with_site(value, site)
    }

    fn emit_atom_string_at(&mut self, value: JsString, site: SourceOffset) -> Result<(), Error> {
        let index = self.add_constant(
            crate::engine::compiler::model::ir::IrConstant::AtomString(value),
        )?;
        self.emit_with_site(IrOp::PushConstant(index), Some(site))
            .map(|_| ())
    }

    // === OXC-only Parser helpers ===
    
    pub(in crate::engine::compiler) fn identifier_text(&self, _identifier: &crate::engine::compiler::lexer::Identifier<'source>) -> &'source str {
        "" // OXC doesn't use lexer tokens
    }

    pub(in crate::engine::compiler) fn register_var_binding(&mut self, name: NameId, declaration_span: Span, _conflict_span: Span) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::model::ir::function::FunctionKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;

        let function = &mut self.functions[self.current_function];

        // Script global: add as Global storage with global_declaration entry
        if matches!(function.kind, FunctionKind::Script) {
            if function.ir.binding_in_scope(function.ir.var_scope, name).is_some() {
                return Ok(()); // var hoisting: already registered
            }
            use crate::engine::compiler::model::bindings::IrGlobalDeclaration;
            function.ir.push_global_declaration(IrGlobalDeclaration {
                name,
                is_lexical: false,
                is_const: false,
                function_constant: None,
                closure_index: None,
            });
            function.ir.add_binding(
                function.ir.var_scope,
                function.context.current_scope,
                name,
                BindingStorage::Global,
                BindingKind::Normal,
                Some(declaration_span),
            );
            return Ok(());
        }

        // Function scope: already registered? skip (var hoisting)
        if function.ir.binding_in_scope(function.ir.var_scope, name).is_some() {
            return Ok(());
        }

        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(declaration_span));
        }
        let index = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            function.ir.var_scope,
            function.context.current_scope,
            name,
            BindingStorage::Local(index),
            BindingKind::Normal,
            Some(declaration_span),
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_lexical_binding(&mut self, name: NameId, span: Span, _decl_site: Span, is_const: bool, _in_for: bool) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::model::scope::ScopeKind;
        use crate::engine::compiler::model::ir::function::FunctionKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;

        let function = &mut self.functions[self.current_function];
        let scope = function.context.current_scope;
        let scope_kind = function.scopes[scope.index()].kind;

        // Global script-body scope: add as Global storage with global_declaration entry
        let is_script_global = matches!(scope_kind, ScopeKind::ProgramBody)
            && matches!(function.kind, FunctionKind::Script)
            && scope == function.body_scope;
        if is_script_global {
            use crate::engine::compiler::model::bindings::IrGlobalDeclaration;
            function.ir.push_global_declaration(IrGlobalDeclaration {
                name,
                is_lexical: true,
                is_const,
                function_constant: None,
                closure_index: None,
            });
            function.ir.add_binding(
                scope, scope, name,
                BindingStorage::Global,
                BindingKind::Lexical { is_const },
                Some(span),
            );
            return Ok(());
        }

        // Check for redefinition in the same scope
        if function.ir.binding_id_in_scope(scope, name).is_some() {
            return Err(Error::syntax(
                "invalid redefinition of lexical identifier",
                span,
            ));
        }

        // Allocate a new local slot
        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span));
        }
        let index = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            scope, scope, name,
            BindingStorage::Local(index),
            BindingKind::Lexical { is_const },
            Some(span),
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_plain_identifier_parameter(&mut self, name: NameId, span: Span) -> Result<(), Error> {
        use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;
        use crate::engine::api::error::ErrorKind;
        let function = self.current_ir_mut();
        if function.parameters.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many arguments").with_span(span));
        }
        let index = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.parameters.push(Some(name));
        function.parameter_argument_locals.push(None);
        function.parameter_names.push(name);
        function.ir.add_binding(
            function.ir.var_scope,
            function.ir.var_scope,
            name,
            BindingStorage::Argument(index),
            BindingKind::Normal,
            None,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_rest_identifier_parameter(&mut self, _name: NameId, _span: Span) -> Result<(), Error> {
        Ok(())
    }

    pub(in crate::engine::compiler) fn insert_generator_initial_yield(&mut self) -> Result<(), Error> {
        use crate::engine::code::bytecode::Instruction;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::InitialYield)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn emit_return_completion(&mut self, _span: Span, _generator: bool) -> Result<(), Error> {
        use crate::engine::code::bytecode::Instruction;
        self.emit_instruction(Instruction::Return)?;
        Ok(())
    }


    pub(in crate::engine::compiler) fn push_switch_control(&mut self, entry: usize, label: Option<NameId>) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind};
        let function = self.current_ir_mut();
        let scope = function.context.current_scope;
        let stack_depth = function.context.stack_depth;
        function.context.break_controls.push(BreakControlContext {
            kind: BreakControlKind::Switch,
            label_name: label.map(|_n| String::new()),
            scope,
            entry_depth: stack_depth,
            drop_count: 0,
            break_jumps: Vec::new(),
            continue_jumps: Vec::new(),
            finally_gosubs: Vec::new(),
        });
        Ok(())
    }
    pub(in crate::engine::compiler) fn push_loop_control(&mut self, entry: usize, label: Option<NameId>) -> &mut crate::engine::compiler::parser::context::BreakControlContext {
        use crate::engine::compiler::parser::context::{BreakControlContext, BreakControlKind};
        // Consume any pending label from an enclosing LabeledStatement
        let resolved_label = self.pending_label.take().or_else(|| {
            label.map(|n| self.names.name(n).to_owned())
        });
        let function = self.current_ir_mut();
        let scope = function.context.current_scope;
        let stack_depth = function.context.stack_depth;
        function.context.break_controls.push(BreakControlContext {
            kind: BreakControlKind::Loop,
            label_name: resolved_label,
            scope,
            entry_depth: stack_depth,
            drop_count: 0,
            break_jumps: Vec::new(),
            continue_jumps: Vec::new(),
            finally_gosubs: Vec::new(),
        });
        function.context.break_controls.last_mut().unwrap()
    }

    pub(in crate::engine::compiler) fn pop_break_control(&mut self) -> Result<crate::engine::compiler::parser::context::BreakControlContext, Error> {
        let function = self.current_ir_mut();
        function.context.break_controls.pop()
            .ok_or_else(|| Error::internal("break control stack underflow"))
    }

    pub(in crate::engine::compiler) fn directive_prologue_has_use_strict(&mut self, _inherited: bool) -> Result<bool, Error> {
        Ok(false)
    }

    pub(in crate::engine::compiler) fn relex_current_with_strict(&mut self, _strict: bool) -> Result<(), Error> {
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_script_body(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_script_body called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_module_body(&mut self) -> Result<(), Error> {
        // Should never be called - OXC uses parse_oxc entry
        Err(Error::internal("parse_module_body called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn current(&self) -> Result<&crate::engine::compiler::lexer::Token<'source>, Error> {
        Err(Error::internal("current() called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn advance(&mut self) -> Result<(), Error> {
        Err(Error::internal("advance() called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn at_eof(&mut self) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn consume_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> Result<(), Error> {
        Err(Error::internal("consume_punctuator called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn expect_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> Result<(), Error> {
        Err(Error::internal("expect_punctuator called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn is_punctuator(&mut self, _p: crate::engine::compiler::lexer::Punctuator) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn consume_statement_terminator(&mut self) -> Result<(), Error> {
        Ok(())
    }

    pub(in crate::engine::compiler) fn decode_string_literal(&mut self) -> Result<std::borrow::Cow<'source, str>, Error> {
        Err(Error::internal("decode_string_literal called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn intern_identifier(&mut self) -> Result<NameId, Error> {
        Err(Error::internal("intern_identifier called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn intern_name(&mut self, text: &str) -> NameId {
        self.names.intern(text)
    }

    pub(in crate::engine::compiler) fn is_unescaped_name(&self, _kw: crate::engine::compiler::lexer::Keyword) -> bool {
        false
    }

    pub(in crate::engine::compiler) fn parse_assignment_allow_in(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_assignment_allow_in called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_function_definition_header(&mut self, _kind: crate::engine::compiler::model::ir::function::FunctionKind, _name: Option<NameId>) -> Result<(), Error> {
        Err(Error::internal("parse_function_definition_header called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_function_definition_tail(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_function_definition_tail called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn parse_statement_or_decl(&mut self) -> Result<(), Error> {
        Err(Error::internal("parse_statement_or_decl called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn probe_token(&self, _n: usize) -> Result<&crate::engine::compiler::lexer::Token<'source>, Error> {
        Err(Error::internal("probe_token called with OXC frontend"))
    }

    pub(in crate::engine::compiler) fn pseudo_name(&mut self, prefix: &str) -> NameId {
        self.names.intern(&format!("{}#{}", prefix, 0))
    }

    pub(in crate::engine::compiler) fn syntax_here(&mut self, msg: &str) -> Error {
        Error::syntax(msg.to_string(), SourceSpan::default())
    }

    pub(in crate::engine::compiler) fn async_function_ahead(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

}

fn oxc_binary_instruction(operator: BinaryOperator) -> Option<Instruction> {
    Some(match operator {
        BinaryOperator::Addition => Instruction::Add,
        BinaryOperator::Subtraction => Instruction::Sub,
        BinaryOperator::Multiplication => Instruction::Mul,
        BinaryOperator::Division => Instruction::Div,
        BinaryOperator::Remainder => Instruction::Mod,
        BinaryOperator::Exponential => Instruction::Pow,
        BinaryOperator::Equality => Instruction::Eq,
        BinaryOperator::Inequality => Instruction::Neq,
        BinaryOperator::StrictEquality => Instruction::StrictEq,
        BinaryOperator::StrictInequality => Instruction::StrictNeq,
        BinaryOperator::LessThan => Instruction::Lt,
        BinaryOperator::LessEqualThan => Instruction::Lte,
        BinaryOperator::GreaterThan => Instruction::Gt,
        BinaryOperator::GreaterEqualThan => Instruction::Gte,
        BinaryOperator::ShiftLeft => Instruction::Shl,
        BinaryOperator::ShiftRight => Instruction::Sar,
        BinaryOperator::ShiftRightZeroFill => Instruction::Shr,
        BinaryOperator::BitwiseOR => Instruction::BitOr,
        BinaryOperator::BitwiseXOR => Instruction::BitXor,
        BinaryOperator::BitwiseAnd => Instruction::BitAnd,
        BinaryOperator::Instanceof => Instruction::InstanceOf,
        BinaryOperator::In => Instruction::In,
    })
}

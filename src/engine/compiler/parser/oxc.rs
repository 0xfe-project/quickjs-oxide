//! Direct OXC AST to Stack IR lowering.
//!
//! This module deliberately shares the existing identifier resolution and
//! register lowering. OXC nodes emit the same IrOp operations as the QuickJS
//! parser; no statement/expression compatibility IR is introduced.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::code::oxide_regexp;
use crate::engine::code::bytecode::Instruction;
use crate::engine::code::function::metadata::FunctionKind as BytecodeFunctionKind;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::{
    FunctionIrOptions, FunctionKind, FunctionSourceInfo, ParentLink, SuperCapabilities,
};
use crate::engine::compiler::model::ir::{IdentifierAccess, IrConstant, IrOp};
use std::rc::Rc;
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{BreakControlKind, Parser, StatementCompletion};
use crate::engine::value::{JsString, PrimitiveValue as Value};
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
            Statement::ForInStatement(statement) => self.lower_oxc_for_in(statement, completion),
            Statement::ForOfStatement(statement) => self.lower_oxc_for_of(statement, completion),
            Statement::SwitchStatement(statement) => self.lower_oxc_switch(statement, completion),
            Statement::TryStatement(statement) => self.lower_oxc_try(statement, completion),
            Statement::BreakStatement(statement) => self.lower_oxc_loop_jump(statement.span, false),
            Statement::ContinueStatement(statement) => {
                self.lower_oxc_loop_jump(statement.span, true)
            }
            Statement::LabeledStatement(statement) => {
                self.oxc_unsupported(statement.span(), "labelled statements")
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
    ) -> Result<(), Error> {
        let jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let controls = &mut self.current_ir_mut().context.break_controls;
        let Some(control) = controls.iter_mut().rev().find(|control| {
            matches!(
                control.kind,
                crate::engine::compiler::parser::context::BreakControlKind::Loop
            )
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

    fn lower_oxc_try(
        &mut self,
        statement: &TryStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry = self.current_ir().context.stack_depth;

        // Case 1: try-finally (no catch handler)
        if statement.handler.is_none() {
            if let Some(finalizer) = &statement.finalizer {
                // Catch(finally) - catch everything and run finally
                let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
                // Try block
                self.lower_oxc_statements(&statement.block.body, completion)?;
                // Normal path: Gosub(finally)
                self.emit_instruction(Instruction::DropCatch)?;
                let gosub_normal = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                let end_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                // Exception path: catch -> finally -> rethrow
                self.current_ir_mut().context.stack_depth = entry + 1;
                let catch_target = self.current_ir().ops.len();
                self.patch_jump(catch_jump, catch_target)?;
                // Keep the exception, Gosub(finally), then Throw
                let gosub_exception = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                self.emit_instruction(Instruction::Throw)?;
                // Finally block
                let finally_target = self.current_ir().ops.len();
                self.patch_jump(gosub_normal, finally_target)?;
                self.patch_jump(gosub_exception, finally_target)?;
                self.lower_oxc_statements(&finalizer.body, completion)?;
                self.emit_instruction(Instruction::Ret)?;
                // End
                let end = self.current_ir().ops.len();
                self.patch_jump(end_jump, end)?;
                self.current_ir_mut().context.stack_depth = entry;
                return Ok(());
            } else {
                return Err(Error::internal("OXC try has neither catch nor finally"));
            }
        }

        // Case 2: try-catch (no finally)
        let handler = statement.handler.as_ref().unwrap();
        if statement.finalizer.is_none() {
            let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
            self.lower_oxc_statements(&statement.block.body, completion)?;
            self.emit_instruction(Instruction::DropCatch)?;
            let end_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            self.current_ir_mut().context.stack_depth = entry + 1;
            let scope = self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Catch);
            self.current_ir_mut()
                .ops
                .push(crate::engine::compiler::model::ir::SpannedIrOp {
                    op: IrOp::PrepareCatchScope(scope),
                    pc_site: None,
                });
            let catch_target = self.current_ir().ops.len() - 1;
            self.patch_jump(catch_jump, catch_target)?;
            if let Some(parameter) = &handler.param {
                let BindingPatternKind::BindingIdentifier(identifier) = &parameter.pattern.kind
                else {
                    return self
                        .oxc_unsupported(parameter.pattern.span(), "destructuring catch parameters");
                };
                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;
                self.register_lexical_binding(name, span, span, false, false)?;
                let binding = self
                    .current_ir()
                    .binding_id_in_scope(scope, name)
                    .ok_or_else(|| Error::internal("catch binding missing"))?;
                self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
                self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
            } else {
                self.emit_instruction(Instruction::Drop)?;
            }
            self.lower_oxc_statements(&handler.body.body, completion)?;
            self.pop_scope(scope)?;
            let end = self.current_ir().ops.len();
            self.patch_jump(end_jump, end)?;
            self.current_ir_mut().context.stack_depth = entry;
            return Ok(());
        }

        // Case 3: try-catch-finally
        let finalizer = statement.finalizer.as_ref().unwrap();
        let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
        // Try block
        self.lower_oxc_statements(&statement.block.body, completion)?;
        // Normal path: DropCatch -> Gosub(finally) -> Goto(end)
        self.emit_instruction(Instruction::DropCatch)?;
        let gosub_try = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
        let end_jump_try = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        // Catch block
        self.current_ir_mut().context.stack_depth = entry + 1;
        let scope = self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Catch);
        self.current_ir_mut()
            .ops
            .push(crate::engine::compiler::model::ir::SpannedIrOp {
                op: IrOp::PrepareCatchScope(scope),
                pc_site: None,
            });
        let catch_target = self.current_ir().ops.len() - 1;
        self.patch_jump(catch_jump, catch_target)?;
        if let Some(parameter) = &handler.param {
            let BindingPatternKind::BindingIdentifier(identifier) = &parameter.pattern.kind else {
                return self
                    .oxc_unsupported(parameter.pattern.span(), "destructuring catch parameters");
            };
            let name = self.names.intern(identifier.name.as_str());
            let span = self.oxc_span(identifier.span)?;
            self.register_lexical_binding(name, span, span, false, false)?;
            let binding = self
                .current_ir()
                .binding_id_in_scope(scope, name)
                .ok_or_else(|| Error::internal("catch binding missing"))?;
            self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
            self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
        } else {
            self.emit_instruction(Instruction::Drop)?;
        }
        self.lower_oxc_statements(&handler.body.body, completion)?;
        self.pop_scope(scope)?;
        // Catch path: Gosub(finally) -> Goto(end)
        let gosub_catch = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
        let end_jump_catch = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        // Finally block
        let finally_target = self.current_ir().ops.len();
        self.patch_jump(gosub_try, finally_target)?;
        self.patch_jump(gosub_catch, finally_target)?;
        self.lower_oxc_statements(&finalizer.body, completion)?;
        self.emit_instruction(Instruction::Ret)?;
        // End
        let end = self.current_ir().ops.len();
        self.patch_jump(end_jump_try, end)?;
        self.patch_jump(end_jump_catch, end)?;
        self.current_ir_mut().context.stack_depth = entry;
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
                    // Simple identifier binding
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
                BindingPatternKind::ArrayPattern(array_pattern) => {
                    // Array destructuring: let [a, b] = expr
                    let Some(initializer) = &declarator.init else {
                        return Err(Error::syntax(
                            "missing initializer for destructuring declaration",
                            self.oxc_span(declarator.span)?,
                        ));
                    };
                    
                    // Emit initializer and store in a temp local
                    self.lower_oxc_expression(initializer)?;
                    let temp_local = self.current_ir_mut().context.reserve_local()?;
                    self.emit_instruction(Instruction::PutLocal(temp_local))?;
                    
                    // Extract each element
                    for (index, element) in array_pattern.elements.iter().enumerate() {
                        let Some(element) = element else {
                            // Hole: skip this element
                            continue;
                        };
                        
                        match &element.kind {
                            BindingPatternKind::BindingIdentifier(identifier) => {
                                let name = self.names.intern(identifier.name.as_str());
                                let span = self.oxc_span(identifier.span)?;
                                
                                if lexical {
                                    self.register_lexical_binding(name, span, span, is_const, false)?;
                                } else {
                                    self.register_var_binding(name, span, span)?;
                                }
                                
                                // Get temp[index]
                                self.emit_instruction(Instruction::GetLocal(temp_local))?;
                                self.emit_value_at(Value::number(index as f64), None)?;
                                self.emit_instruction(Instruction::GetElement)?;
                                
                                // Assign to identifier
                                self.emit_identifier_at(
                                    name,
                                    span,
                                    if lexical {
                                        IdentifierAccess::Initialize
                                    } else {
                                        IdentifierAccess::Put
                                    },
                                    self.oxc_offset(element.span.start)?,
                                )?;
                            }
                            _ => {
                                return self.oxc_unsupported(
                                    element.span(),
                                    "nested destructuring in array pattern"
                                );
                            }
                        }
                    }
                    
                    // Drop temp local
                    self.emit_instruction(Instruction::GetLocal(temp_local))?;
                    self.emit_instruction(Instruction::Drop)?;
                    self.current_ir_mut().context.release_local(temp_local)?;
                }
                BindingPatternKind::ObjectPattern(object_pattern) => {
                    // Object destructuring: let {x, y} = expr
                    let Some(initializer) = &declarator.init else {
                        return Err(Error::syntax(
                            "missing initializer for destructuring declaration",
                            self.oxc_span(declarator.span)?,
                        ));
                    };
                    
                    // Emit initializer and store in a temp local
                    self.lower_oxc_expression(initializer)?;
                    let temp_local = self.current_ir_mut().context.reserve_local()?;
                    self.emit_instruction(Instruction::PutLocal(temp_local))?;
                    
                    // Extract each property
                    for property in &object_pattern.properties {
                        match property {
                            BindingProperty::BindingProperty(prop) => {
                                // Simple property: {x} or {x: alias}
                                let key_name = match &prop.key {
                                    PropertyKey::StaticIdentifier(ident) => {
                                        JsString::try_from_utf8(ident.name.as_str())?
                                    }
                                    _ => {
                                        return self.oxc_unsupported(
                                            prop.span,
                                            "computed property keys in object destructuring"
                                        );
                                    }
                                };
                                
                                let BindingPatternKind::BindingIdentifier(identifier) = &prop.value.kind else {
                                    return self.oxc_unsupported(
                                        prop.value.span(),
                                        "nested destructuring in object pattern"
                                    );
                                };
                                
                                let name = self.names.intern(identifier.name.as_str());
                                let span = self.oxc_span(identifier.span)?;
                                
                                if lexical {
                                    self.register_lexical_binding(name, span, span, is_const, false)?;
                                } else {
                                    self.register_var_binding(name, span, span)?;
                                }
                                
                                // Get temp.key
                                self.emit_instruction(Instruction::GetLocal(temp_local))?;
                                self.emit_atom_string_at(key_name, self.oxc_offset(prop.span.start)?)?;
                                self.emit_instruction(Instruction::GetElement)?;
                                
                                // Assign to identifier
                                self.emit_identifier_at(
                                    name,
                                    span,
                                    if lexical {
                                        IdentifierAccess::Initialize
                                    } else {
                                        IdentifierAccess::Put
                                    },
                                    self.oxc_offset(prop.value.span.start)?,
                                )?;
                            }
                            BindingProperty::BindingRestElement(_) => {
                                return self.oxc_unsupported(
                                    object_pattern.span,
                                    "rest properties in object destructuring"
                                );
                            }
                        }
                    }
                    
                    // Drop temp local
                    self.emit_instruction(Instruction::GetLocal(temp_local))?;
                    self.emit_instruction(Instruction::Drop)?;
                    self.current_ir_mut().context.release_local(temp_local)?;
                }
                _ => return self.oxc_unsupported(declarator.span(), "this binding pattern kind"),
            }
        }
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
                // BigInt literal: 123n
                // Parse as JsBigInt (strip trailing 'n')
                let raw = literal.raw.as_str();
                let number_str = raw.strip_suffix('n').unwrap_or(raw);
                
                let bigint = JsBigInt::parse_js_string(number_str)
                    .map_err(|_| {
                        self.report_error(
                            self.oxc_offset(literal.span().start).unwrap_or(0),
                            format!("invalid BigInt literal: {}", raw),
                        )
                    })?;
                
                self.emit_value(Value::BigInt(bigint))
            }
            Expression::RegExpLiteral(literal) => {
                // RegExp literal: /pattern/flags
                let pattern_str = literal.regex.pattern.as_str();
                let flags_str = literal.regex.flags.as_str();
                
                // Compile the RegExp
                let pattern = JsString::from_utf8(pattern_str.as_bytes());
                let program = oxide_regexp::compile(pattern_str, flags_str).map_err(|error| {
                    let kind = match error.kind {
                        oxide_regexp::CompileErrorKind::OutOfMemory => ErrorKind::OutOfMemory,
                        _ => ErrorKind::Syntax,
                    };
                    let message = oxide_regexp::javascript_compile_error_message(&error).to_owned();
                    self.report_error(
                        self.oxc_offset(literal.span().start).unwrap_or(0),
                        message,
                    )
                })?;
                
                let constant = self.add_constant(IrConstant::RegExp {
                    pattern,
                    program: Rc::new(program),
                })?;
                
                self.emit_instruction(Instruction::RegExp(constant))?;
                Ok(())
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
                // Handle delete operator specially
                if expression.operator == UnaryOperator::Delete {
                    match expression.argument.get_inner_expression() {
                        // delete obj.prop (static member)
                        Expression::StaticMemberExpression(member) => {
                            self.lower_oxc_expression(&member.object)?;
                            let key = self.add_constant(
                                crate::engine::compiler::model::ir::IrConstant::Primitive(
                                    Value::String(JsString::try_from_utf8(member.property.name.as_str())?),
                                )
                            )?;
                            self.emit_instruction(Instruction::PushConstant(key))?;
                            self.emit_instruction_at(Instruction::Delete, self.oxc_offset(expression.span.start)?)?;
                        }
                        // delete obj[key] (computed member)
                        Expression::ComputedMemberExpression(member) => {
                            self.lower_oxc_expression(&member.object)?;
                            self.lower_oxc_expression(&member.expression)?;
                            self.emit_instruction_at(Instruction::Delete, self.oxc_offset(expression.span.start)?)?;
                        }
                        // delete identifier
                        Expression::Identifier(_) => {
                            if self.current_ir().strict {
                                return Err(self.oxc_error(expression.span(), "cannot delete a direct reference in strict mode"));
                            }
                            let start = self.current_ir().ops.len();
                            self.lower_oxc_expression(&expression.argument)?;
                            if let Some(operation) = self.current_ir_mut().ops.get_mut(start)
                                && let IrOp::Identifier { access, .. } = &mut operation.op
                            {
                                *access = IdentifierAccess::Delete;
                            }
                        }
                        // delete <other-expression>: always returns true
                        _ => {
                            self.lower_oxc_expression(&expression.argument)?;
                            self.emit_instruction(Instruction::Drop)?;
                            self.emit_instruction(Instruction::PushTrue)?;
                        }
                    }
                    return Ok(());
                }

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
                    UnaryOperator::Delete => unreachable!("delete handled above"),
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
                // Template literal: `text${expr}text`
                // Compile as: quasis[0] + expressions[0] + quasis[1] + ...
                
                // Start with first quasi (always exists, may be empty)
                if template.quasis.is_empty() {
                    // Empty template: ``
                    return self.emit_value(Value::String(Rc::from("")));
                }
                
                // Emit first quasi
                let first_quasi = &template.quasis[0];
                self.emit_value(Value::String(Rc::from(first_quasi.value.raw.as_str())))?;
                
                // Interleave expressions and quasis
                for (i, expr) in template.expressions.iter().enumerate() {
                    // Emit expression
                    self.lower_oxc_expression(expr)?;
                    
                    // Convert to string and add
                    self.emit_instruction(Instruction::Plus)?;
                    
                    // Emit next quasi if exists
                    if i + 1 < template.quasis.len() {
                        let quasi = &template.quasis[i + 1];
                        self.emit_value(Value::String(Rc::from(quasi.value.raw.as_str())))?;
                        self.emit_instruction(Instruction::Plus)?;
                    }
                }
                
                Ok(())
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
        if expression.operator != AssignmentOperator::Assign {
            let AssignmentTarget::AssignmentTargetIdentifier(identifier) = &expression.left else {
                return self.oxc_unsupported(expression.span, "compound member assignment");
            };
            let name = self.names.intern(identifier.name.as_str());
            let span = self.oxc_span(identifier.span)?;
            self.emit_identifier(name, span, IdentifierAccess::Get)?;
            self.lower_oxc_expression(&expression.right)?;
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
                _ => return self.oxc_unsupported(expression.span, "logical assignment"),
            };
            self.emit_instruction(instruction)?;
            self.emit_identifier(name, span, IdentifierAccess::Set)?;
            return Ok(());
        }
        match &expression.left {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                self.lower_oxc_expression(&expression.right)?;
                let name = self.names.intern(identifier.name.as_str());
                self.emit_identifier(name, self.oxc_span(identifier.span)?, IdentifierAccess::Set)?;
                Ok(())
            }
            AssignmentTarget::StaticMemberExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&expression.right)?;
                let key =
                    self.add_constant(crate::engine::compiler::model::ir::IrConstant::Primitive(
                        Value::String(JsString::try_from_utf8(member.property.name.as_str())?),
                    ))?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::PutField(key))?;
                Ok(())
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&member.expression)?;
                self.lower_oxc_expression(&expression.right)?;
                self.emit_instruction(Instruction::Insert3)?;
                self.emit_instruction(Instruction::PutArrayEl)?;
                Ok(())
            }
            _ => self.oxc_unsupported(expression.span(), "this assignment target"),
        }
    }

    fn lower_oxc_call(&mut self, expression: &CallExpression<'_>) -> Result<(), Error> {
        // Check if there are any spread elements
        let has_spread = expression.arguments.iter().any(|arg| arg.is_spread());
        
        let method = matches!(
            expression.callee,
            Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_)
        );
        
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
            // Spread call: build an array with all arguments
            self.emit_instruction(Instruction::NewArray)?; // []
            self.emit_instruction(Instruction::PushI32(0))?; // [array, 0]
            
            for argument in &expression.arguments {
                match argument {
                    Argument::SpreadElement(spread) => {
                        // Append spread element to array
                        self.lower_oxc_expression(&spread.argument)?; // [array, idx, spread_value]
                        self.emit_instruction(Instruction::Append)?; // [array, new_idx]
                    }
                    Argument::Expression(expr) => {
                        // Define regular element
                        self.lower_oxc_expression(expr)?; // [array, idx, value]
                        self.emit_instruction(Instruction::DefineArrayEl)?; // [array, idx]
                        self.emit_instruction(Instruction::Inc)?; // [array, idx+1]
                    }
                    _ => return self.oxc_unsupported(expression.span(), "this argument type"),
                }
            }
            
            self.emit_instruction(Instruction::Drop)?; // [array] - drop the index
            
            // Now stack is [callee, (this if method), args_array]
            // For spread call, we need: [callee, this, args_array]
            if method {
                // Stack: [base, this, func, array]
                // QuickJS: obj func array -> func obj array
                self.emit_instruction(Instruction::Perm3)?;
            } else {
                // Stack: [func, array]
                // QuickJS: func array -> func undefined array
                self.emit_instruction(Instruction::Undefined)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::Drop)?;
            }
            
            self.emit_instruction_at(
                Instruction::Apply(crate::engine::code::bytecode::ApplyKind::Call),
                self.oxc_offset(expression.span.start)?,
            )?;
        } else {
            // Normal call: push all arguments
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many call arguments"))?;
            
            for argument in &expression.arguments {
                let Some(argument) = argument.as_expression() else {
                    return Err(Error::internal("unexpected non-expression argument in normal call"));
                };
                self.lower_oxc_expression(argument)?;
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
            // Prefix: ++i or --i
            // Returns the new value
            self.emit_instruction(Instruction::PushI32(1))?;
            self.emit_instruction(if expression.operator == UpdateOperator::Increment {
                Instruction::Add
            } else {
                Instruction::Sub
            })?;
            self.emit_identifier(name, span, IdentifierAccess::Set)?;
        } else {
            // Postfix: i++ or i--
            // Returns the old value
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
        if array.elements.len() > u16::MAX as usize
            || array
                .elements
                .iter()
                .any(|element| element.as_expression().is_none())
        {
            return self.oxc_unsupported(
                array.span,
                "sparse arrays, spread elements, or oversized arrays",
            );
        }
        for element in &array.elements {
            let expression = element.as_expression().expect("checked above");
            self.lower_oxc_expression(expression)?;
        }
        self.emit_instruction_at(
            Instruction::ArrayFrom(array.elements.len() as u16),
            self.oxc_offset(array.span.start)?,
        )?;
        Ok(())
    }

    fn lower_oxc_object(&mut self, object: &ObjectExpression<'_>) -> Result<(), Error> {
        self.emit_instruction_at(Instruction::Object, self.oxc_offset(object.span.start)?)?;
        for property in &object.properties {
            let ObjectPropertyKind::ObjectProperty(property) = property else {
                return self.oxc_unsupported(property.span(), "object spread properties");
            };
            if property.computed || property.method || property.kind != PropertyKind::Init {
                return self
                    .oxc_unsupported(property.span, "computed properties, methods, and accessors");
            }
            let name = match &property.key {
                PropertyKey::StaticIdentifier(identifier) => identifier.name.as_str(),
                PropertyKey::StringLiteral(identifier) => identifier.value.as_str(),
                _ => return self.oxc_unsupported(property.key.span(), "this object property key"),
            };
            self.lower_oxc_expression(&property.value)?;
            let key = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::try_from_utf8(name)?,
            )))?;
            if name == "__proto__" && !property.shorthand {
                self.emit_instruction(Instruction::SetProto)?;
            } else {
                self.emit_instruction(Instruction::DefineField(key))?;
            }
        }
        Ok(())
    }

    fn lower_oxc_new(&mut self, expression: &NewExpression<'_>) -> Result<(), Error> {
        let count = u16::try_from(expression.arguments.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many constructor arguments"))?;
        self.lower_oxc_expression(&expression.callee)?;
        self.emit_instruction(Instruction::Dup)?;
        for argument in &expression.arguments {
            let Some(argument) = argument.as_expression() else {
                return self.oxc_unsupported(expression.span, "spread constructor arguments");
            };
            self.lower_oxc_expression(argument)?;
        }
        self.emit_instruction_at(
            Instruction::Construct(count),
            self.oxc_offset(expression.span.start)?,
        )?;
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
            for parameter in &function.params.items {
                let BindingPatternKind::BindingIdentifier(identifier) = &parameter.pattern.kind
                else {
                    return self
                        .oxc_unsupported(parameter.pattern.span(), "destructuring parameters");
                };
                if parameter.pattern.optional {
                    return self.oxc_unsupported(parameter.pattern.span(), "optional parameters");
                }
                let name = self.names.intern(identifier.name.as_str());
                self.register_plain_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
            }
            if let Some(rest) = &function.params.rest {
                let BindingPatternKind::BindingIdentifier(identifier) = &rest.argument.kind else {
                    return self.oxc_unsupported(rest.span, "destructuring rest parameters");
                };
                let name = self.names.intern(identifier.name.as_str());
                self.register_rest_identifier_parameter(name, self.oxc_span(identifier.span)?)?;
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

impl<'source> Parser<'source> {
    // For-in statement lowering
    // Implements: for (let/const/var x in obj) { body }
    // Stack layout: [ ...entry | enumerator | value ]
    fn lower_oxc_for_in(
        &mut self,
        statement: &ForInStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        let outer_scope = self.current_ir().context.current_scope;

        // Jump to expression (right-hand side) first
        let expression_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let assignment_target = self.current_ir().ops.len();

        // Stack here: [ ...entry | enumerator | value ]
        self.current_ir_mut().context.stack_depth = entry_depth + 2;

        // Lower the assignment target (left-hand side)
        self.lower_oxc_for_in_assignment(&statement.left)?;
        self.require_stack_depth(entry_depth + 1, "for-in assignment target")?;

        let body_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // Expression target: evaluate the object being iterated
        let expression_target = self.current_ir().ops.len();
        self.patch_jump(expression_jump, expression_target)?;
        self.current_ir_mut().context.stack_depth = entry_depth;

        // Lower the right-hand side expression
        self.lower_oxc_expression(&statement.right)?;

        // Start for-in enumeration: pushes enumerator onto stack
        self.emit_instruction(Instruction::ForInStart)?;
        let record_depth = entry_depth + 1;
        self.require_stack_depth(record_depth, "for-in iterator start")?;

        let next_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // Body: execute loop body
        let body_target = self.current_ir().ops.len();
        self.patch_jump(body_jump, body_target)?;
        self.current_ir_mut().context.stack_depth = record_depth;

        // Push for-in control onto break/continue stack
        self.push_for_in_control(entry_depth, None, outer_scope)?;

        // Lower the loop body
        self.lower_oxc_statement(&statement.body, completion)?;
        self.require_stack_depth(record_depth, "for-in body")?;

        // Next iteration: get next property or finish
        let next_target = self.current_ir().ops.len();
        self.patch_jump(next_jump, next_target)?;
        self.emit_instruction(Instruction::ForInNext)?;

        // If more properties, jump back to assignment; otherwise exit
        let assignment_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(assignment_jump, assignment_target)?;

        // Exit: drop enumerator
        self.emit_instruction(Instruction::Drop)?;
        let break_target = self.current_ir().ops.len();
        self.emit_instruction(Instruction::Drop)?;
        self.require_stack_depth(entry_depth, "for-in close")?;

        // Patch control flow jumps
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::ForIn || control.drop_count != 1 {
            return Err(Error::internal("for-in control stack is unbalanced"));
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, next_target)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, break_target)?;
        }

        Ok(())
    }

    // For-of statement lowering
    // Implements: for (let/const/var x of iterable) { body }
    // Stack layout: [ ...entry | iter_record(3 slots) | value ]
    fn lower_oxc_for_of(
        &mut self,
        statement: &ForOfStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let entry_depth = self.current_ir().context.stack_depth;
        let outer_scope = self.current_ir().context.current_scope;
        let await_flag = statement.r#await; // for await (x of async_iter)

        if await_flag {
            return self.oxc_unsupported(statement.span(), "for-await-of statements");
        }

        // Jump to expression (right-hand side) first
        let expression_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let assignment_target = self.current_ir().ops.len();

        // Stack here: [ ...entry | iter_record(3) | value ]
        self.current_ir_mut().context.stack_depth = entry_depth + 4;

        // Lower the assignment target (left-hand side)
        self.lower_oxc_for_of_assignment(&statement.left)?;
        self.require_stack_depth(entry_depth + 3, "for-of assignment target")?;

        let body_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // Expression target: evaluate the iterable being iterated
        let expression_target = self.current_ir().ops.len();
        self.patch_jump(expression_jump, expression_target)?;
        self.current_ir_mut().context.stack_depth = entry_depth;

        // Lower the right-hand side expression
        self.lower_oxc_expression(&statement.right)?;

        // Start for-of iteration: pushes 3-slot iterator record onto stack
        self.emit_instruction(Instruction::ForOfStart)?;
        let record_depth = entry_depth + 3;
        self.require_stack_depth(record_depth, "for-of iterator start")?;

        let next_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        // Body: execute loop body
        let body_target = self.current_ir().ops.len();
        self.patch_jump(body_jump, body_target)?;
        self.current_ir_mut().context.stack_depth = record_depth;

        // Push for-of control onto break/continue stack
        self.push_for_of_control(entry_depth, None, outer_scope)?;

        // Lower the loop body
        self.lower_oxc_statement(&statement.body, completion)?;
        self.require_stack_depth(record_depth, "for-of body")?;

        // Next iteration: call iterator.next()
        let next_target = self.current_ir().ops.len();
        self.patch_jump(next_jump, next_target)?;
        self.emit_instruction(Instruction::ForOfNext(0))?;

        // If iterator not done, jump back to assignment; otherwise exit
        let assignment_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(assignment_jump, assignment_target)?;

        // Exit: close iterator and clean up
        self.emit_instruction(Instruction::Drop)?;
        let break_target = self.current_ir().ops.len();
        self.emit_instruction(Instruction::IteratorClose)?;
        self.require_stack_depth(entry_depth, "for-of close")?;

        // Patch control flow jumps
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::ForOf || control.drop_count != 3 {
            return Err(Error::internal("for-of control stack is unbalanced"));
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, next_target)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, break_target)?;
        }

        Ok(())
    }

    fn lower_oxc_for_of_assignment(&mut self, left: &ForStatementLeft<'_>) -> Result<(), Error> {
        // Same logic as for-in assignment
        match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                if decl.declarations.len() != 1 {
                    return Err(Error::syntax(
                        "for-of head must have exactly one binding",
                        self.oxc_span(decl.span).unwrap_or_default(),
                    ));
                }
                let declarator = &decl.declarations[0];
                let BindingPatternKind::BindingIdentifier(identifier) = &declarator.id.kind else {
                    return self.oxc_unsupported(declarator.id.span(), "destructuring in for-of");
                };

                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;

                if !matches!(decl.kind, VariableDeclarationKind::Var) {
                    let is_const = decl.kind == VariableDeclarationKind::Const;
                    self.register_lexical_binding(name, span, span, false, is_const)?;
                }

                self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
            }
            ForStatementLeft::AssignmentTargetIdentifier(ident) => {
                let name = self.names.intern(ident.name.as_str());
                let span = self.oxc_span(ident.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            _ => {
                // We've matched VariableDeclaration and AssignmentTargetIdentifier above.
                // Any other case is a complex form like computed property or destructuring.
                return self.oxc_unsupported(left.span(), "complex assignment targets in for-of");
            }
        }
        Ok(())
    }

    // Switch statement lowering
    // Implements: switch (discriminant) { case expr: statements; default: statements; }
    // Stack layout: [ ...entry | discriminant ]
    fn lower_oxc_switch(
        &mut self,
        statement: &SwitchStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        let outer_depth = self.current_ir().context.stack_depth;

        // Evaluate discriminant and keep it on stack
        self.lower_oxc_expression(&statement.discriminant)?;
        let switch_depth = outer_depth + 1;
        self.require_stack_depth(switch_depth, "switch discriminant")?;

        // Enter switch scope and push break control
        let scope = self.push_scope(crate::engine::compiler::model::scope::ScopeKind::Switch);
        self.push_break_control(BreakControlKind::Switch, None, switch_depth, 1);

        let mut pending_no_match: Option<usize> = None;
        let mut default_target: Option<usize> = None;

        // Iterate through cases: emit test chains, track body targets
        for case in &statement.cases {
            if let Some(test) = &case.test {
                // Regular case with test expression
                let previous_no_match = pending_no_match.take();
                let fallthrough_jump = if previous_no_match.is_some() {
                    Some(self.emit_instruction(Instruction::Goto(u32::MAX))?)
                } else {
                    None
                };

                let test_target = self.current_ir().ops.len();
                if let Some(previous_no_match) = previous_no_match {
                    self.patch_jump(previous_no_match, test_target)?;
                }

                // Support consecutive case labels without body (e.g., case 1: case 2: body)
                let mut matched_jumps = Vec::new();

                // This case's test
                self.emit_instruction(Instruction::Dup)?;
                self.lower_oxc_expression(test)?;
                self.emit_instruction(Instruction::StrictEq)?;

                // Check if next is also a case (fallthrough pattern)
                // Note: OXC structure doesn't have consecutive labels in same case,
                // but consequent can be empty for fallthrough
                if case.consequent.is_empty() {
                    // Empty consequent means fallthrough to next case
                    matched_jumps.push(self.emit_instruction(Instruction::IfTrue(u32::MAX))?);
                } else {
                    // Non-empty consequent: jump to body if matched
                    pending_no_match = Some(self.emit_instruction(Instruction::IfFalse(u32::MAX))?);
                    let body_target = self.current_ir().ops.len();
                    if let Some(fallthrough_jump) = fallthrough_jump {
                        self.patch_jump(fallthrough_jump, body_target)?;
                    }
                    for matched_jump in matched_jumps {
                        self.patch_jump(matched_jump, body_target)?;
                    }
                    self.require_stack_depth(switch_depth, "switch case tests")?;

                    // Emit case body
                    self.lower_oxc_statements(&case.consequent, completion)?;
                    self.require_stack_depth(switch_depth, "switch case body")?;
                }
            } else {
                // Default case
                if default_target.is_some() {
                    return Err(Error::syntax(
                        "duplicate default clause",
                        self.oxc_span(case.span).unwrap_or_default(),
                    ));
                }
                if pending_no_match.is_none() {
                    pending_no_match = Some(self.emit_instruction(Instruction::Goto(u32::MAX))?);
                }
                default_target = Some(self.current_ir().ops.len());

                // Emit default body
                self.lower_oxc_statements(&case.consequent, completion)?;
                self.require_stack_depth(switch_depth, "switch default body")?;
            }
        }

        // Patch final no-match jump to default or exit
        let no_match_target = default_target.unwrap_or(self.current_ir().ops.len());
        if let Some(pending_no_match) = pending_no_match {
            self.patch_jump(pending_no_match, no_match_target)?;
        }

        // Exit: drop discriminant and clean up
        let break_target = self.current_ir().ops.len();
        self.emit_instruction(Instruction::Drop)?;
        self.require_stack_depth(outer_depth, "switch tail")?;

        // Patch all break jumps
        let control = self.pop_break_control()?;
        if !control.continue_jumps.is_empty() {
            return Err(Error::internal("switch received a continue jump"));
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, break_target)?;
        }

        self.pop_scope(scope)?;
        Ok(())
    }

    fn lower_oxc_for_in_assignment(&mut self, left: &ForStatementLeft<'_>) -> Result<(), Error> {
        match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                // for (let/const/var x in obj)
                if decl.declarations.len() != 1 {
                    return Err(Error::syntax(
                        "for-in head must have exactly one binding",
                        self.oxc_span(decl.span).unwrap_or_default(),
                    ));
                }
                let declarator = &decl.declarations[0];
                let BindingPatternKind::BindingIdentifier(identifier) = &declarator.id.kind else {
                    return self.oxc_unsupported(declarator.id.span(), "destructuring in for-in");
                };

                let name = self.names.intern(identifier.name.as_str());
                let span = self.oxc_span(identifier.span)?;

                // Register the binding if it's lexical (let/const)
                if !matches!(decl.kind, VariableDeclarationKind::Var) {
                    let is_const = decl.kind == VariableDeclarationKind::Const;
                    self.register_lexical_binding(name, span, span, false, is_const)?;
                }

                // Emit assignment
                self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
            }
            ForStatementLeft::AssignmentTargetIdentifier(ident) => {
                // for (x in obj) where x is an existing variable
                let name = self.names.intern(ident.name.as_str());
                let span = self.oxc_span(ident.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            _ => {
                // We've matched VariableDeclaration and AssignmentTargetIdentifier above.
                // Any other case is a complex form like computed property or destructuring.
                return self.oxc_unsupported(left.span(), "complex assignment targets in for-in");
            }
        }
        Ok(())
    }
}


//! Direct OXC AST to Stack IR lowering.
//!
//! This module deliberately shares the existing identifier resolution and
//! register lowering. OXC nodes emit the same IrOp operations as the QuickJS
//! parser; no statement/expression compatibility IR is introduced.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::code::bytecode::{Instruction, IteratorCallKind};
use crate::engine::code::function::metadata::FunctionKind as BytecodeFunctionKind;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::{
    FunctionIrOptions, FunctionKind, FunctionSourceInfo, ParentLink, SuperCapabilities,
};
use crate::engine::compiler::model::ir::{CallArguments, IdentifierAccess, IrConstant, IrOp};
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::{
    BreakControlKind, ModuleDeclarationExport, Parser, StatementCompletion,
};
use crate::engine::compiler::module;
use crate::engine::code::module::{
    MODULE_DEFAULT_BINDING_NAME, ModuleExportTarget, ModuleImportAttribute,
    ModuleImportAttributes, ModuleImportName, ModuleRequest, ModuleRequestIndex, ModuleStarExport,
};
use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
use crate::engine::value::{JsString, PrimitiveValue as Value};
use crate::engine::compiler::names::NameId;
use crate::source::{QuickJsSourceLocator, SourceLocation, SourceOffset, SourceSpan};
use tachyon_frontend::oxc::ast::ast::*;
use tachyon_frontend::oxc::span::GetSpan;

/// Role a class member plays in the class-definition protocol. The next
/// `lower_oxc_function` call consumes it: class constructors must be created
/// with their flags before the member body is lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine::compiler) enum OxcClassFunctionRole {
    NotInClass,
    ClassMethod,
    BaseConstructor,
    DerivedConstructor,
    PrivateClassMethod,
}

impl Default for OxcClassFunctionRole {
    fn default() -> Self {
        Self::NotInClass
    }
}

/// Class aggregate-initializer bookkeeping, mirroring the old frontend's
/// ClassElementState. Initializer children are created lazily by the first
/// element that needs them.
#[derive(Clone, Debug, Default)]
struct OxcClassElementState {
    instance_initializer: Option<usize>,
    static_initializer: Option<usize>,
    instance_computed_count: usize,
    static_computed_count: usize,
}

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
        // Script and eval roots track the completion value through the
        // reserved cell; module roots (and any root without that cell) drop
        // expression values, matching QuickJS's module evaluation.
        let completion = if self.current_ir().eval_ret_local.is_some() {
            StatementCompletion::Eval
        } else {
            StatementCompletion::Discard
        };
        for statement in &program.body {
            self.lower_oxc_statement(statement, completion)?;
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
                let has_value = statement.argument.is_some();
                if let Some(argument) = &statement.argument {
                    self.lower_oxc_expression(argument)?;
                } else {
                    self.emit_instruction(Instruction::Undefined)?;
                }
                let span = self.oxc_span(statement.span)?;
                self.emit_return_completion(span, has_value)?;
                Ok(())
            }
            Statement::FunctionDeclaration(function) => {
                self.lower_oxc_function_declaration(function)
            }
            Statement::ClassDeclaration(class) => self.lower_oxc_class(class, false),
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
                if self.current_ir().strict {
                    return Err(Error::syntax(
                        "strict mode code cannot include a with statement",
                        self.oxc_span(statement.span)?,
                    ));
                }
                self.oxc_unsupported(statement.span(), "with statements")
            }
            Statement::ImportDeclaration(declaration) => {
                self.lower_oxc_import_declaration(declaration)
            }
            Statement::ExportNamedDeclaration(declaration) => {
                self.lower_oxc_export_named_declaration(declaration)
            }
            Statement::ExportDefaultDeclaration(declaration) => {
                self.lower_oxc_export_default_declaration(declaration)
            }
            Statement::ExportAllDeclaration(declaration) => {
                self.lower_oxc_export_all_declaration(declaration)
            }
            _ => self.oxc_unsupported(statement.span(), "this statement"),
        }
    }

    /// `import.meta`: the hidden module cell read. OXC produces
    /// MetaProperty nodes only for `import.meta`.
    fn lower_oxc_import_meta(&mut self, meta: &MetaProperty<'_>) -> Result<(), Error> {
        let span = self.oxc_span(meta.span)?;
        // import.meta resolves the module cell from any nesting depth, so the
        // guard tracks the compiled module, not the current function kind.
        if self.module.is_none() {
            return Err(Error::syntax(
                "import.meta is only valid in module code",
                span,
            ));
        }
        self.ensure_module_import_meta_binding()?;
        let scope = self.current_ir().context.current_scope;
        let span = self.current_ir_mut().operands.add_span(span)?;
        self.emit(IrOp::ImportMeta { span, scope })?;
        Ok(())
    }

    /// Module-body lexical registration, ported from the legacy
    /// `register_lexical_binding_in_scope` module branch: a declaration
    /// merges into an existing module binding only when that binding is a
    /// pure import cell (a module import followed by a declaration of the
    /// same name is a recorded collision, initialized by the link prelude).
    fn register_module_lexical_binding(
        &mut self,
        name: NameId,
        span: Span,
        is_const: bool,
    ) -> Result<(), Error> {
        if let Some(module_binding) = self
            .module
            .as_ref()
            .and_then(|module| module.binding_id(name))
        {
            let record = self
                .module
                .as_ref()
                .and_then(|module| module.binding(module_binding).ok())
                .ok_or_else(|| Error::internal("module lexical binding record is missing"))?;
            if record.declaration.is_some() || record.import.is_none() {
                return Err(Error::syntax(
                    "invalid redefinition of lexical identifier",
                    span,
                ));
            }
            let scope = self.current_ir().context.current_scope;
            let existing = self
                .current_ir()
                .binding_id_in_scope(scope, name)
                .ok_or_else(|| {
                    Error::internal("module import has no body-scope binding record")
                })?;
            if self.current_ir().bindings[existing.0].storage
                != BindingStorage::Module(module_binding)
            {
                return Err(Error::internal(
                    "module lexical collision resolved to different storage",
                ));
            }
            let binding = self
                .current_ir_mut()
                .bindings
                .get_mut(existing.0)
                .ok_or_else(|| Error::internal("module lexical binding moved"))?;
            binding.declaration_scope = scope;
            binding.declaration_span = Some(span);
            self.add_module_binding(
                name,
                module::ModuleDeclarationOrigin::Lexical { is_const },
            )?;
            self.export_module_declaration(name, module_binding, span)?;
            return Ok(());
        }
        let module_binding =
            self.add_module_binding(name, module::ModuleDeclarationOrigin::Lexical { is_const })?;
        let function = self.current_ir_mut();
        let scope = function.context.current_scope;
        function.ir.add_binding(
            scope,
            scope,
            name,
            BindingStorage::Module(module_binding),
            BindingKind::Lexical { is_const },
            Some(span),
        );
        self.export_module_declaration(name, module_binding, span)?;
        Ok(())
    }

    // === OXC module declaration lowering ===
    //
    // These functions drive the IrModule record restored in
    // `compiler::module`. The token parser's parse_module_* paths are their
    // semantic reference; spans come from OXC nodes instead of the lexer's
    // current-token positions.

    /// `import ...` / `import {...} from ...` declarations.
    fn lower_oxc_import_declaration(
        &mut self,
        declaration: &ImportDeclaration<'_>,
    ) -> Result<(), Error> {
        if declaration.phase.is_some() {
            return self.oxc_unsupported(declaration.span, "import phase specifiers");
        }
        if declaration.import_kind == ImportOrExportKind::Type {
            return self.oxc_unsupported(declaration.span, "type-only imports");
        }
        let request = self.add_oxc_module_request(
            &declaration.source,
            declaration.with_clause.as_deref(),
        )?;
        let mut imports: Vec<(module::ModuleBindingId, ModuleImportName)> = Vec::new();
        if let Some(specifiers) = &declaration.specifiers {
            for specifier in specifiers {
                match specifier {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, false)?;
                        imports.push((binding, ModuleImportName::Name(JsString::from_static("default"))));
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(specifier) => {
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, true)?;
                        imports.push((binding, ModuleImportName::Namespace));
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                        let import_name = self.oxc_module_exported_name(&specifier.imported)?;
                        let (name, span, diagnostic_span) =
                            self.oxc_module_local_binding_parts(&specifier.local)?;
                        let binding =
                            self.register_module_import_binding(name, span, diagnostic_span, false)?;
                        imports.push((binding, ModuleImportName::Name(import_name)));
                    }
                }
            }
        }
        let module = self.module_ir_mut()?;
        module.imports.extend(
            imports
                .into_iter()
                .map(|(binding, import_name)| module::IrModuleImport {
                    request,
                    import_name,
                    binding,
                }),
        );
        Ok(())
    }

    /// `export` with a declaration, a clause, or a re-export clause.
    fn lower_oxc_export_named_declaration(
        &mut self,
        declaration: &ExportNamedDeclaration<'_>,
    ) -> Result<(), Error> {
        if declaration.export_kind == ImportOrExportKind::Type {
            return self.oxc_unsupported(declaration.span, "type-only exports");
        }
        if let Some(exported) = &declaration.declaration {
            return match exported {
                Declaration::VariableDeclaration(variable) => {
                    self.with_oxc_module_declaration_export(
                        ModuleDeclarationExport::Named,
                        |parser| parser.lower_oxc_variable_declaration(variable),
                    )
                }
                Declaration::FunctionDeclaration(function) => self
                    .lower_oxc_module_function_declaration(
                        function,
                        ModuleDeclarationExport::Named,
                    ),
                Declaration::ClassDeclaration(class) => self
                    .with_oxc_module_declaration_export(
                        ModuleDeclarationExport::Named,
                        |parser| parser.lower_oxc_class(class, false),
                    ),
                _ => self.oxc_unsupported(exported.span(), "this exported declaration"),
            };
        }
        match &declaration.source {
            Some(source) => {
                let request = self.add_oxc_module_request(source, declaration.with_clause.as_deref())?;
                for specifier in &declaration.specifiers {
                    // With a `from` clause the local position names the
                    // imported binding: an IdentifierName (including
                    // keywords such as `default`) or a string literal.
                    let import_name = self.oxc_module_exported_name(&specifier.local)?;
                    let export_name = self.oxc_module_exported_name(&specifier.exported)?;
                    let span = self.oxc_span(specifier.span)?;
                    self.module_ir_mut()?.add_indirect_export(
                        export_name,
                        ModuleExportTarget::Indirect {
                            request,
                            import_name: ModuleImportName::Name(import_name),
                        },
                        span,
                    )?;
                }
            }
            None => {
                for specifier in &declaration.specifiers {
                    // Without a `from` clause the local position is a real
                    // identifier reference in the current module.
                    let local_name = match &specifier.local {
                        ModuleExportName::IdentifierName(identifier) => {
                            self.names.intern(identifier.name.as_str())
                        }
                        ModuleExportName::IdentifierReference(identifier) => {
                            self.names.intern(identifier.name.as_str())
                        }
                        ModuleExportName::StringLiteral(_) => {
                            return Err(Error::syntax(
                                "identifier expected",
                                self.oxc_span(specifier.local.span())?,
                            ));
                        }
                    };
                    let export_name = self.oxc_module_exported_name(&specifier.exported)?;
                    let span = self.oxc_span(specifier.span)?;
                    self.module_ir_mut()?
                        .add_local_export(local_name, export_name, span)?;
                }
            }
        }
        Ok(())
    }

    /// `export default ...`: function/class declaration or expression form.
    fn lower_oxc_export_default_declaration(
        &mut self,
        declaration: &ExportDefaultDeclaration<'_>,
    ) -> Result<(), Error> {
        let export_span = self.oxc_span(declaration.span)?;
        let declaration_span = self.oxc_span(declaration.declaration.span())?;
        match &declaration.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => self
                .lower_oxc_module_function_declaration(function, ModuleDeclarationExport::Default),
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                self.lower_oxc_default_class_declaration(class, export_span, declaration_span)
            }
            _ => {
                let Some(expression) = declaration.declaration.as_expression() else {
                    return self.oxc_unsupported(
                        declaration.declaration.span(),
                        "this default export",
                    );
                };
                self.lower_oxc_expression(expression)?;
                if oxc_is_anonymous_function_definition(expression) {
                    let name = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::from_static("default"),
                    )))?;
                    self.emit_instruction_at(
                        Instruction::SetName(name),
                        self.oxc_offset(expression.span().start)?,
                    )?;
                }
                let default_name = self.pseudo_name(MODULE_DEFAULT_BINDING_NAME);
                let binding = if let Some(binding) = self.module_ir_mut()?.binding_id(default_name)
                {
                    binding
                } else {
                    self.register_lexical_binding(
                        default_name,
                        declaration_span,
                        declaration_span,
                        false,
                        false,
                    )?;
                    self.module_ir_mut()?.binding_id(default_name).ok_or_else(|| {
                        Error::internal("default module binding was not registered")
                    })?
                };
                self.emit_identifier(default_name, declaration_span, IdentifierAccess::Initialize)?;
                let actual_name = self.module_ir_mut()?.binding(binding)?.name;
                self.module_ir_mut()?.add_local_export(
                    actual_name,
                    JsString::from_static("default"),
                    export_span,
                )
            }
        }
    }

    /// `export * from ...` / `export * as name from ...`.
    fn lower_oxc_export_all_declaration(
        &mut self,
        declaration: &ExportAllDeclaration<'_>,
    ) -> Result<(), Error> {
        let request = self.add_oxc_module_request(
            &declaration.source,
            declaration.with_clause.as_deref(),
        )?;
        match &declaration.exported {
            Some(exported) => {
                // Pinned QuickJS 2026-06-04 accepts IdentifierName here,
                // including keywords, but deliberately does not accept a
                // StringLiteral.
                let ModuleExportName::IdentifierName(identifier) = exported else {
                    return Err(Error::syntax(
                        "identifier expected",
                        self.oxc_span(exported.span())?,
                    ));
                };
                let export_name = JsString::try_from_utf8(identifier.name.as_str())?;
                let span = self.oxc_span(identifier.span)?;
                self.module_ir_mut()?.add_indirect_export(
                    export_name,
                    ModuleExportTarget::Indirect {
                        request,
                        import_name: ModuleImportName::Namespace,
                    },
                    span,
                )
            }
            None => {
                self.module_ir_mut()?
                    .star_exports
                    .push(ModuleStarExport { request });
                Ok(())
            }
        }
    }

    /// Shared request registration for every module declaration: decodes the
    /// source string with the QuickJS string lexer (escapes and lone
    /// surrogate carriers included) and validates the `with` clause.
    fn add_oxc_module_request(
        &mut self,
        source: &StringLiteral<'_>,
        with_clause: Option<&WithClause<'_>>,
    ) -> Result<ModuleRequestIndex, Error> {
        let specifier = self.decode_oxc_string_literal(source.span)?;
        let attributes = match with_clause {
            None => ModuleImportAttributes::Absent,
            Some(clause) => {
                let mut attributes = Vec::new();
                for attribute in &clause.with_entries {
                    let key = match &attribute.key {
                        ImportAttributeKey::Identifier(identifier) => {
                            JsString::try_from_utf8(identifier.name.as_str())?
                        }
                        ImportAttributeKey::StringLiteral(literal) => {
                            self.decode_oxc_string_literal(literal.span)?
                        }
                    };
                    let value = self.decode_oxc_string_literal(attribute.value.span)?;
                    // QuickJS checks for the duplicate while the value token
                    // is current, after proving that it is a StringLiteral.
                    if attributes
                        .iter()
                        .any(|attribute: &ModuleImportAttribute| attribute.key == key)
                    {
                        let span = self.oxc_span(attribute.value.span)?;
                        return Err(Error::syntax("duplicate with key", span));
                    }
                    attributes.push(ModuleImportAttribute { key, value });
                }
                ModuleImportAttributes::Present(attributes.into_boxed_slice())
            }
        };
        let index = {
            let module = self.module_ir_mut()?;
            let index = u32::try_from(module.requested_modules.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many requested modules"))?;
            module.requested_modules.push(ModuleRequest {
                specifier,
                attributes,
            });
            ModuleRequestIndex(index)
        };
        Ok(index)
    }

    /// Local binding identifier of an import specifier. The diagnostic span
    /// reproduces QuickJS `add_import`'s current-token position, which the
    /// token parser observed only after advancing past the identifier.
    fn oxc_module_local_binding_parts(
        &mut self,
        identifier: &BindingIdentifier<'_>,
    ) -> Result<(NameId, Span, Span), Error> {
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        let diagnostic_span = self.next_significant_token_span(span)?;
        Ok((name, span, diagnostic_span))
    }

    /// Exported/imported name position: IdentifierName verbatim, or a string
    /// literal decoded with the QuickJS lexer and rejected on unpaired
    /// surrogates.
    fn oxc_module_exported_name(
        &mut self,
        name: &ModuleExportName<'_>,
    ) -> Result<JsString, Error> {
        match name {
            ModuleExportName::IdentifierName(identifier) => {
                Ok(JsString::try_from_utf8(identifier.name.as_str())?)
            }
            // IdentifierReference only appears at a local no-from clause
            // position; treat it as its plain name for the from-clause path,
            // where the grammar never produces it.
            ModuleExportName::IdentifierReference(identifier) => {
                Ok(JsString::try_from_utf8(identifier.name.as_str())?)
            }
            ModuleExportName::StringLiteral(literal) => {
                let span = self.oxc_span(literal.span)?;
                let decoded = self.decode_oxc_string_literal(literal.span)?;
                let units: Vec<u16> = decoded.utf16_units().collect();
                if String::from_utf16(&units).is_err() {
                    return Err(Error::syntax("contains unpaired surrogate", span));
                }
                Ok(JsString::try_from_utf16_slice(&units)?)
            }
        }
    }

    /// QuickJS diagnoses several module early errors from the token that
    /// follows the identifier (`invalid import binding`, module function
    /// redefinition headers). Reproduce that position by scanning the source
    /// forward past whitespace and comments.
    fn next_significant_token_span(&self, after: Span) -> Result<Span, Error> {
        let source = self.lexer.source();
        let mut offset = after.end.byte_offset;
        while offset < source.len() {
            let rest = &source[offset..];
            if let Some(character) = rest.chars().next() {
                if character.is_whitespace() {
                    offset += character.len_utf8();
                    continue;
                }
            }
            if rest.starts_with("//") {
                offset = rest
                    .find('\n')
                    .map(|index| offset + index + 1)
                    .unwrap_or(source.len());
                continue;
            }
            if rest.starts_with("/*") {
                offset += 2;
                offset = source[offset..]
                    .find("*/")
                    .map(|index| offset + index + 2)
                    .unwrap_or(source.len());
                continue;
            }
            break;
        }
        let point = QuickJsSourceLocator::new(source)
            .locate_byte_offset(offset)
            .map_err(|error| Error::internal(error.to_string()))?;
        let location = SourceLocation::new(offset, point.line + 1, point.column + 1);
        Ok(SourceSpan::new(location, location))
    }

    /// Decode a committed OXC string literal through the QuickJS lexer so
    /// escape sequences and lone-surrogate carriers match the token parser.
    fn decode_oxc_string_literal(
        &self,
        span: tachyon_frontend::oxc::span::Span,
    ) -> Result<JsString, Error> {
        let source = self.lexer.source();
        let point = QuickJsSourceLocator::new(source)
            .locate_byte_offset(span.start as usize)
            .map_err(|error| Error::internal(error.to_string()))?;
        let position = SourceLocation::new(span.start as usize, point.line + 1, point.column + 1);
        let decoded = self
            .lexer
            .decode_string_literal(position)
            .map_err(|error| {
                let span = self.oxc_span(span).unwrap_or_default();
                Error::new(ErrorKind::Syntax, error.to_string()).with_span(span)
            })?;
        JsString::try_from_utf16_slice(&decoded.utf16)
            .map_err(|error| Error::internal(error.to_string()))
    }

    /// Module-level `function` declaration lowering, shared by the plain
    /// statement path and both export forms. Ported from the legacy
    /// `parse_module_function_declaration`: the declaration publishes a
    /// link-time initializer instead of body bytecode.
    fn lower_oxc_module_function_declaration(
        &mut self,
        function: &Function<'_>,
        export: ModuleDeclarationExport,
    ) -> Result<(), Error> {
        if !matches!(self.current_ir().kind, FunctionKind::Module) {
            return Err(Error::internal(
                "module function declaration escaped the module root",
            ));
        }
        let source_name = function
            .id
            .as_ref()
            .map(|identifier| -> Result<(NameId, Span), Error> {
                Ok((
                    self.names.intern(identifier.name.as_str()),
                    self.oxc_span(identifier.span)?,
                ))
            })
            .transpose()?;
        let (name, declaration_span) = match source_name {
            Some((name, span)) => (name, span),
            None => (
                self.pseudo_name(MODULE_DEFAULT_BINDING_NAME),
                self.oxc_span(function.span)?,
            ),
        };
        // Module code is strict: a `yield`-named function declaration is
        // rejected the same way as in strict script code.
        if function.id.as_ref().is_some_and(|id| id.name.as_str() == "yield") {
            return Err(Error::syntax("function name expected", declaration_span));
        }
        // QuickJS reports the redefinition from the token that follows the
        // function name (the parameter list header).
        let redefinition_span = match &function.id {
            Some(identifier) => {
                self.next_significant_token_span(self.oxc_span(identifier.span)?)?
            }
            None => declaration_span,
        };
        // QuickJS checks only the first same-named module-global record and
        // rejects it when that record was declared at this exact scope level.
        // This is deliberately source- and scope-ordered: a later `var` may
        // reuse an earlier function cell, while a `var` first declared in a
        // nested block does not reject a later Program-level function
        // (`js_parse_function_decl2`, JS_EVAL_TYPE_MODULE, including its
        // pinned `XXX: should check scope chain` behavior).
        if source_name.is_some()
            && self
                .current_ir()
                .binding_id_from_scope(self.current_ir().context.current_scope, name)
                .is_some_and(|(_, binding)| {
                    let binding = &self.current_ir().bindings[binding.0];
                    if binding.declaration_scope != self.current_ir().context.current_scope {
                        return false;
                    }
                    let BindingStorage::Module(module_binding) = binding.storage else {
                        return true;
                    };
                    self.module
                        .as_ref()
                        .and_then(|module| module.bindings.get(module_binding.0))
                        .and_then(|binding| binding.declaration_scope)
                        .is_some_and(|scope| scope == self.current_ir().context.current_scope)
                })
        {
            return Err(Error::syntax(
                "invalid redefinition of global identifier in module code",
                redefinition_span,
            ));
        }
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
        let inferred_name = if source_name.is_none() {
            let name = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::from_static("default"),
            )))?;
            Some(name)
        } else {
            None
        };
        let first_declaration = self
            .module
            .as_ref()
            .and_then(|module| module.binding_id(name))
            .and_then(|binding| self.module.as_ref()?.binding(binding).ok())
            .is_some_and(|binding| binding.declaration.is_none());
        let binding = self.add_module_binding(
            name,
            module::ModuleDeclarationOrigin::Function {
                constant,
                inferred_name,
            },
        )?;
        if let Some(existing) = self
            .current_ir()
            .binding_in_scope(self.current_ir().var_scope, name)
        {
            if first_declaration {
                let declaration_scope = self.current_ir().context.current_scope;
                let binding_record = self
                    .current_ir_mut()
                    .bindings
                    .iter_mut()
                    .find(|candidate| {
                        candidate.name == name
                            && candidate.storage == BindingStorage::Module(binding)
                    })
                    .ok_or_else(|| Error::internal("module function binding moved"))?;
                binding_record.declaration_scope = declaration_scope;
                binding_record.declaration_span = Some(declaration_span);
            } else if existing.storage != BindingStorage::Module(binding) {
                return Err(Error::internal(
                    "module function resolved to different storage",
                ));
            }
        } else {
            let function_record = self.current_ir_mut();
            function_record.ir.add_binding(
                function_record.ir.var_scope,
                function_record.context.current_scope,
                name,
                BindingStorage::Module(binding),
                BindingKind::Normal,
                Some(declaration_span),
            );
        }
        if export != ModuleDeclarationExport::None {
            let export_name = match export {
                ModuleDeclarationExport::None => unreachable!(),
                ModuleDeclarationExport::Named => {
                    JsString::try_from_utf8(self.names.name(name))?
                }
                ModuleDeclarationExport::Default => JsString::from_static("default"),
            };
            self.module_ir_mut()?
                .add_local_export(name, export_name, declaration_span)?;
        }
        Ok(())
    }

    /// `export default class`: QuickJS treats this as a class expression
    /// initializing the `*default*` cell. The authored class name stays a
    /// class-local binding; the runtime class name is the authored name or
    /// `"default"` for anonymous classes.
    fn lower_oxc_default_class_declaration(
        &mut self,
        class: &Class<'_>,
        export_span: Span,
        declaration_span: Span,
    ) -> Result<(), Error> {
        let default_name = self.pseudo_name(MODULE_DEFAULT_BINDING_NAME);
        let binding = if let Some(binding) = self.module_ir_mut()?.binding_id(default_name) {
            binding
        } else {
            self.register_lexical_binding(
                default_name,
                declaration_span,
                declaration_span,
                false,
                false,
            )?;
            self.module_ir_mut()?.binding_id(default_name).ok_or_else(|| {
                Error::internal("default module binding was not registered")
            })?
        };
        let display_name = match &class.id {
            Some(identifier) => JsString::try_from_utf8(identifier.name.as_str())?,
            None => JsString::from_static("default"),
        };
        self.lower_oxc_class_named(class, true, display_name)?;
        self.emit_identifier(default_name, declaration_span, IdentifierAccess::Initialize)?;
        let actual_name = self.module_ir_mut()?.binding(binding)?.name;
        self.module_ir_mut()?.add_local_export(
            actual_name,
            JsString::from_static("default"),
            export_span,
        )
    }

    fn lower_oxc_loop_jump(
        &mut self,
        statement: tachyon_frontend::oxc::span::Span,
        is_continue: bool,
        label: Option<NameId>,
    ) -> Result<(), Error> {
        let label_text = label.map(|id| self.names.name(id).to_owned());
        let target = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .rposition(|control| match label_text.as_deref() {
                Some(label_name) if is_continue => {
                    matches!(
                        control.kind,
                        BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf
                    ) && control.label_name.as_deref() == Some(label_name)
                }
                Some(label_name) => control.label_name.as_deref() == Some(label_name),
                None if is_continue => {
                    matches!(
                        control.kind,
                        BreakControlKind::Loop | BreakControlKind::ForIn | BreakControlKind::ForOf
                    )
                }
                None => matches!(
                    control.kind,
                    BreakControlKind::Loop
                        | BreakControlKind::ForIn
                        | BreakControlKind::ForOf
                        | BreakControlKind::Switch
                ),
            });
        let Some(target) = target else {
            return Err(Error::syntax(
                if label_text.is_some() {
                    "break/continue label not found"
                } else if is_continue {
                    "continue must be inside loop"
                } else {
                    "break must be inside loop or switch"
                },
                self.oxc_span(statement)?,
            ));
        };
        let source_depth = self.current_ir().context.stack_depth;
        let current_scope = self.current_ir().context.current_scope;
        let (target_scope, entry_depth, crossed_controls) = {
            let controls = &self.current_ir().context.break_controls;
            let target_control = &controls[target];
            let crossed_controls = controls[target + 1..]
                .iter()
                .enumerate()
                .rev()
                .map(|(offset, control)| {
                    (
                        target + 1 + offset,
                        control.kind,
                        control.scope,
                        control.drop_count,
                    )
                })
                .collect::<Vec<_>>();
            (
                target_control.scope,
                target_control.entry_depth,
                crossed_controls,
            )
        };
        let mut cleanup_scope = current_scope;
        for (control_index, control_kind, control_scope, drop_count) in crossed_controls {
            self.emit_scope_closures(cleanup_scope, control_scope)?;
            cleanup_scope = control_scope;
            match control_kind {
                BreakControlKind::TryFinally => {
                    if drop_count != 1 {
                        return Err(Error::internal(
                            "try/finally control has the wrong catch-marker depth",
                        ));
                    }
                    self.emit_instruction(Instruction::DropCatch)?;
                    self.emit_instruction(Instruction::Undefined)?;
                    let gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                    self.current_ir_mut().context.break_controls[control_index]
                        .finally_gosubs
                        .push(gosub);
                    self.emit_instruction(Instruction::Drop)?;
                }
                BreakControlKind::FinallyBody => {
                    if drop_count != 2 {
                        return Err(Error::internal(
                            "finally-body control has the wrong cleanup depth",
                        ));
                    }
                    // The typed return-address value is at TOS and must never
                    // pass through the ordinary JavaScript-value Drop path.
                    self.emit_instruction(Instruction::DropGosub)?;
                    self.emit_instruction(Instruction::Drop)?;
                }
                BreakControlKind::ForOf | BreakControlKind::DestructuringIterator => {
                    if drop_count != 3 {
                        return Err(Error::internal(
                            "iterator control has the wrong record depth",
                        ));
                    }
                    self.emit_instruction(Instruction::IteratorClose)?;
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    return Err(Error::internal(
                        "break/continue crossed a for-of assignment fragment",
                    ));
                }
                BreakControlKind::RegularStatement
                | BreakControlKind::Loop
                | BreakControlKind::ForIn
                | BreakControlKind::Switch => {
                    for _ in 0..drop_count {
                        self.emit_instruction(Instruction::Drop)?;
                    }
                }
            }
        }
        self.emit_scope_closures(cleanup_scope, target_scope)?;
        self.require_stack_depth(entry_depth, "break/continue cleanup")?;
        let jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let control = self
            .current_ir_mut()
            .context
            .break_controls
            .get_mut(target)
            .ok_or_else(|| Error::internal("break control disappeared while emitting jump"))?;
        if is_continue {
            control.continue_jumps.push(jump);
        } else {
            control.break_jumps.push(jump);
        }
        // The emitted jump is terminal, but lowering continues linearly so
        // a later case body or ordinary unreachable statement must retain the
        // enclosing control's fallthrough stack shape.
        self.current_ir_mut().context.stack_depth = source_depth;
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
        use crate::engine::compiler::model::scope::ScopeKind;
        // QuickJS scopes every classic for head: lexical bindings live in a
        // For scope with a per-iteration cell, detached before the first
        // test and closed after the body.
        let outer_scope = self.current_ir().context.current_scope;
        let scope = self.push_scope(ScopeKind::For);
        if let Some(init) = &statement.init {
            if let ForStatementInit::VariableDeclaration(declaration) = init {
                self.lower_oxc_variable_declaration(declaration)?;
            } else if let Some(expression) = init.as_expression() {
                self.lower_oxc_expression(expression)?;
                self.emit_instruction(Instruction::Drop)?;
            }
            self.emit_scope_closures(scope, outer_scope)?;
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
        self.emit_scope_closures(scope, outer_scope)?;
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
        self.pop_scope(scope)?;
        Ok(())
    }


    fn lower_oxc_for_in(
        &mut self,
        statement: &ForInStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.lower_oxc_for_in_of(
            true,
            false,
            statement.span,
            &statement.left,
            &statement.right,
            &statement.body,
            completion,
        )
    }

    fn lower_oxc_for_of(
        &mut self,
        statement: &ForOfStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        self.lower_oxc_for_in_of(
            false,
            statement.r#await,
            statement.span,
            &statement.left,
            &statement.right,
            &statement.body,
            completion,
        )
    }

    /// Lower for-in/for-await-for-of with QuickJS's precompiled assignment
    /// fragment: the head assignment code is emitted before the enumerated
    /// expression, then skipped on first entry; each `done == false` edge
    /// jumps back into it with the yielded value above the retained record.
    fn lower_oxc_for_in_of(
        &mut self,
        is_for_in: bool,
        is_for_await: bool,
        span: tachyon_frontend::oxc::span::Span,
        left: &ForStatementLeft<'_>,
        right: &Expression<'_>,
        body: &Statement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        if is_for_await && is_for_in {
            return Err(Error::syntax(
                "'for await' loop should be used with 'of'",
                self.oxc_span(span)?,
            ));
        }
        let entry_depth = self.current_ir().context.stack_depth;
        let outer_scope = self.current_ir().context.current_scope;
        let retained_slots = if is_for_in { 1 } else { 3 };
        let label_name = self.pending_label.take();
        let scope = self.push_scope(ScopeKind::For);
        let expression_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let assignment_target = self.current_ir().ops.len();
        // ForInNext supplies `enum, value`; ForOfNext supplies the retained
        // three-slot iterator record plus `value` on this edge.
        self.current_ir_mut().context.stack_depth = entry_depth + retained_slots + 1;
        if !is_for_in {
            self.push_for_of_assignment_fragment_control(entry_depth)?;
        }
        self.lower_oxc_for_in_of_lhs_assign(left)?;
        self.require_stack_depth(entry_depth + retained_slots, "for-in/of assignment target")?;
        if !is_for_in {
            self.pop_for_of_assignment_fragment_control(entry_depth)?;
        }
        let body_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let expression_target = self.current_ir().ops.len();
        self.patch_jump(expression_jump, expression_target)?;
        self.current_ir_mut().context.stack_depth = entry_depth;
        self.lower_oxc_expression(right)?;
        self.emit_scope_closures(scope, outer_scope)?;
        self.emit_instruction(match (is_for_in, is_for_await) {
            (true, false) => Instruction::ForInStart,
            (false, false) => Instruction::ForOfStart,
            (false, true) => Instruction::ForAwaitOfStart,
            (true, true) => {
                return Err(Error::internal("for-await retained a for-in iterator"));
            }
        })?;
        let record_depth = entry_depth + retained_slots;
        self.require_stack_depth(record_depth, "for-in/of iterator start")?;
        let next_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        let body_target = self.current_ir().ops.len();
        self.patch_jump(body_jump, body_target)?;
        self.current_ir_mut().context.stack_depth = record_depth;
        if is_for_in {
            self.push_for_in_control(entry_depth, label_name, outer_scope)?;
        } else {
            self.push_for_of_control(entry_depth, label_name, outer_scope)?;
        }
        self.lower_oxc_statement(body, completion)?;
        self.require_stack_depth(record_depth, "for-in/of body")?;
        self.emit_scope_closures(scope, outer_scope)?;
        let next_target = self.current_ir().ops.len();
        self.patch_jump(next_jump, next_target)?;
        match (is_for_in, is_for_await) {
            (true, false) => {
                self.emit_instruction(Instruction::ForInNext)?;
            }
            (false, false) => {
                self.emit_instruction(Instruction::ForOfNext(0))?;
            }
            (false, true) => {
                self.emit_instruction(Instruction::ForAwaitOfNext)?;
                self.emit_instruction(Instruction::Await)?;
                self.emit_instruction(Instruction::IteratorGetValueDone)?;
            }
            (true, true) => {
                return Err(Error::internal("for-await advanced a for-in iterator"));
            }
        }
        // done == false: jump into the assignment fragment with the value.
        let assignment_jump = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(assignment_jump, assignment_target)?;
        // A completed enumeration contributes undefined above its retained
        // record. Natural exhaustion removes it and shares the break tail.
        self.emit_instruction(Instruction::Drop)?;
        let break_target = self.current_ir().ops.len();
        if is_for_in {
            self.emit_instruction(Instruction::Drop)?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
        }
        self.require_stack_depth(entry_depth, "for-in/of close")?;
        let control = self.pop_break_control()?;
        let expected_control = if is_for_in {
            (BreakControlKind::ForIn, 1)
        } else {
            (BreakControlKind::ForOf, 3)
        };
        if (control.kind, control.drop_count) != expected_control {
            return Err(Error::internal("for-in/of control stack is unbalanced"));
        }
        for jump in control.continue_jumps {
            self.patch_jump(jump, next_target)?;
        }
        for jump in control.break_jumps {
            self.patch_jump(jump, break_target)?;
        }
        self.pop_scope(scope)?;
        Ok(())
    }

    /// Lower the assignment fragment target. TOS is the iterated value;
    /// every arm consumes it and leaves the retained record below intact.
    fn lower_oxc_for_in_of_lhs_assign(
        &mut self,
        left: &ForStatementLeft<'_>,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                let declarator = match decl.declarations.first() {
                    Some(d) => d,
                    None => return Ok(()),
                };
                match &declarator.id.kind {
                    BindingPatternKind::BindingIdentifier(id) => {
                        let name = self.names.intern(id.name.as_str());
                        let span = self.oxc_span(id.span)?;
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.register_var_binding(name, span, span)?;
                                self.emit_identifier(name, span, IdentifierAccess::Put)?;
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                let is_const = decl.kind == VariableDeclarationKind::Const;
                                self.register_lexical_binding(
                                    name, span, span, is_const, false,
                                )?;
                                self.emit_identifier(
                                    name,
                                    span,
                                    IdentifierAccess::Initialize,
                                )?;
                            }
                            VariableDeclarationKind::Using
                            | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                            }
                        }
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        match decl.kind {
                            VariableDeclarationKind::Var => {
                                self.lower_oxc_binding_pattern(&declarator.id, false, false)?;
                            }
                            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                                let is_const = decl.kind == VariableDeclarationKind::Const;
                                self.lower_oxc_binding_pattern(&declarator.id, true, is_const)?;
                            }
                            VariableDeclarationKind::Using
                            | VariableDeclarationKind::AwaitUsing => {
                                self.oxc_unsupported(decl.span, "using in for-in/of")?;
                            }
                        }
                    }
                    _ => {
                        self.oxc_unsupported(decl.span, "this for-in/of binding pattern")?;
                    }
                }
            }
            ForStatementLeft::AssignmentTargetIdentifier(id) => {
                let name = self.names.intern(id.name.as_str());
                let span = self.oxc_span(id.span)?;
                self.emit_identifier(name, span, IdentifierAccess::Put)?;
            }
            ForStatementLeft::ObjectAssignmentTarget(pat) => {
                self.lower_oxc_object_assignment_target(pat)?;
            }
            ForStatementLeft::ArrayAssignmentTarget(pat) => {
                self.lower_oxc_array_assignment_target(pat)?;
            }
            ForStatementLeft::StaticMemberExpression(member) => {
                // stack: ... value obj  ->  obj value  ->  PutField
                self.lower_oxc_expression(&member.object)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::Drop)?;
                let key = self.add_constant(IrConstant::Primitive(Value::String(
                    JsString::try_from_utf8(member.property.name.as_str())?,
                )))?;
                self.emit_instruction(Instruction::PutField(key))?;
            }
            ForStatementLeft::ComputedMemberExpression(member) => {
                // stack: ... value obj key -> obj value key -> obj key value
                self.lower_oxc_expression(&member.object)?;
                self.lower_oxc_expression(&member.expression)?;
                self.emit_instruction(Instruction::Perm3)?;
                self.emit_instruction(Instruction::Insert2)?;
                self.emit_instruction(Instruction::Drop)?;
                self.emit_instruction(Instruction::PutArrayEl)?;
            }
            _ => {
                self.oxc_unsupported(left.span(), "complex lhs in for-in/of")?;
            }
        }
        Ok(())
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
        use crate::engine::compiler::model::scope::ScopeKind;
        let entry_depth = self.current_ir().context.stack_depth;
        self.lower_oxc_expression(&statement.discriminant)?;
        let switch_depth = entry_depth + 1;
        self.require_stack_depth(switch_depth, "switch discriminant")?;
        let scope = self.push_scope(ScopeKind::Switch);
        self.push_switch_control(switch_depth, None)?;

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
        if !ctrl.continue_jumps.is_empty() {
            return Err(Error::internal("switch received a continue jump"));
        }
        for jump in ctrl.break_jumps {
            self.patch_jump(jump, end)?;
        }
        self.emit_instruction(Instruction::Drop)?;
        self.require_stack_depth(entry_depth, "switch tail")?;
        self.pop_scope(scope)?;
        Ok(())
    }

    fn lower_oxc_try(
        &mut self,
        statement: &TryStatement<'_>,
        completion: StatementCompletion,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;
        let entry_depth = self.current_ir().context.stack_depth;
        let has_catch = statement.handler.is_some();
        let has_finally = statement.finalizer.is_some();
        if !has_catch && !has_finally {
            return Err(Error::internal("OXC try has neither catch nor finally"));
        }

        let catch_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
        self.push_break_control(BreakControlKind::TryFinally, None, entry_depth + 1, 1);
        let block_scope = self.push_scope(ScopeKind::Block);
        self.lower_oxc_statements(&statement.block.body, completion)?;
        self.pop_scope(block_scope)?;
        self.require_stack_depth(entry_depth + 1, "try block")?;
        let try_control = self.pop_break_control()?;
        if try_control.kind != BreakControlKind::TryFinally {
            return Err(Error::internal("try block lost its finally control"));
        }
        let mut finally_gosubs = try_control.finally_gosubs;

        self.emit_instruction(Instruction::DropCatch)?;
        self.emit_instruction(Instruction::Undefined)?;
        finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
        self.emit_instruction(Instruction::Drop)?;
        let mut end_jumps = vec![self.emit_instruction(Instruction::Goto(u32::MAX))?];

        // A catch target receives the thrown value where the catch marker had
        // lived. Restore that exceptional stack shape before lowering the
        // otherwise-linear handler code.
        self.current_ir_mut().context.stack_depth = entry_depth + 1;

        if let Some(handler) = &statement.handler {
            let catch_scope = self.push_scope(ScopeKind::Catch);
            self.current_ir_mut().ops.push(crate::engine::compiler::model::ir::SpannedIrOp {
                op: IrOp::PrepareCatchScope(catch_scope),
                pc_site: None,
            });
            // The jump skips the Catch-scope EnterScope while still using
            // that scope's statically allocated bindings.
            let catch_target = self.current_ir().ops.len() - 1;
            self.patch_jump(catch_jump, catch_target)?;

            if let Some(parameter) = &handler.param {
                match &parameter.pattern.kind {
                    BindingPatternKind::BindingIdentifier(identifier) => {
                        let name = self.names.intern(identifier.name.as_str());
                        let span = self.oxc_span(identifier.span)?;
                        self.register_lexical_binding(name, span, span, false, false)?;
                        let binding = self.current_ir().binding_id_in_scope(catch_scope, name)
                            .ok_or_else(|| Error::internal("catch binding missing"))?;
                        self.current_ir_mut().bindings[binding.0].is_catch_parameter = true;
                        self.emit_identifier(name, span, IdentifierAccess::Initialize)?;
                    }
                    BindingPatternKind::ObjectPattern(_) | BindingPatternKind::ArrayPattern(_) => {
                        // Destructuring catch: the exception value is on TOS.
                        self.lower_oxc_binding_pattern(&parameter.pattern, true, false)?;
                    }
                    BindingPatternKind::AssignmentPattern(_) => {
                        return self.oxc_unsupported(
                            parameter.pattern.span(),
                            "assignment pattern catch parameter",
                        );
                    }
                }
            } else {
                // Optional catch binding: discard the exception before the
                // catch body installs its own protection marker.
                self.emit_instruction(Instruction::Drop)?;
            }

            let catch2_jump = self.emit_instruction(Instruction::Catch(u32::MAX))?;
            self.push_break_control(BreakControlKind::TryFinally, None, entry_depth + 1, 1);
            let catch_body_scope = self.push_scope(ScopeKind::Block);
            self.lower_oxc_statements(&handler.body.body, completion)?;
            self.require_stack_depth(entry_depth + 1, "catch block")?;
            let catch_control = self.pop_break_control()?;
            if catch_control.kind != BreakControlKind::TryFinally {
                return Err(Error::internal("catch block lost its finally control"));
            }
            finally_gosubs.extend(catch_control.finally_gosubs);
            self.pop_scope(catch_body_scope)?;
            self.pop_scope(catch_scope)?;

            self.emit_instruction(Instruction::DropCatch)?;
            self.emit_instruction(Instruction::Undefined)?;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Drop)?;
            end_jumps.push(self.emit_instruction(Instruction::Goto(u32::MAX))?);

            // A throw from the catch body bypasses its normal LeaveScope. This
            // deliberately preserves QuickJS's captured catch-cell lifetime
            // quirk rather than synthesizing exception-path CloseLocal ops.
            let catch2_target = self.current_ir().ops.len();
            self.patch_jump(catch2_jump, catch2_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 1;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Throw)?;
        } else {
            // A try-finally handler retains the exception as the pending
            // value; the subroutine returns to the following rethrow.
            let catch_target = self.current_ir().ops.len();
            self.patch_jump(catch_jump, catch_target)?;
            finally_gosubs.push(self.emit_instruction(Instruction::Gosub(u32::MAX))?);
            self.emit_instruction(Instruction::Throw)?;
        }

        let finally_target = self.current_ir().ops.len();
        for gosub in finally_gosubs {
            self.patch_jump(gosub, finally_target)?;
        }

        // Every call enters with a pending value plus the Gosub return address.
        self.current_ir_mut().context.stack_depth = entry_depth + 2;
        if let Some(finalizer) = &statement.finalizer {
            self.push_break_control(BreakControlKind::FinallyBody, None, entry_depth + 2, 2);
            let finally_scope = self.push_scope(ScopeKind::Block);
            self.lower_oxc_statements(&finalizer.body, completion)?;
            self.require_stack_depth(entry_depth + 2, "finally block")?;
            let finally_control = self.pop_break_control()?;
            if finally_control.kind != BreakControlKind::FinallyBody
                || !finally_control.finally_gosubs.is_empty()
            {
                return Err(Error::internal("finally body control is malformed"));
            }
            self.pop_scope(finally_scope)?;
        }
        // Even a catch-only try owns an empty Ret subroutine: abrupt
        // break/continue/return edges can therefore be emitted while the
        // lowering is still unaware whether a source finally clause follows.
        self.emit_instruction(Instruction::Ret)?;

        let end_target = self.current_ir().ops.len();
        for jump in end_jumps {
            self.patch_jump(jump, end_target)?;
        }
        self.current_ir_mut().context.stack_depth = entry_depth;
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
                    } else if is_const {
                        return Err(Error::syntax(
                            "missing initializer for const variable",
                            span,
                        ));
                    } else if lexical {
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_identifier_at(
                            name,
                            span,
                            IdentifierAccess::Initialize,
                            self.oxc_offset(declarator.span.start)?,
                        )?;
                    }
                    // A `var` without an initializer emits nothing: the
                    // module link prologue (or a local's implicit undefined)
                    // provides the value, matching the token parser.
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
    /// `yield` (and `await` inside modules) lexes as a keyword in strict
    /// code, so it cannot serve as an assignment target identifier there.
    fn check_strict_reserved_target(&mut self, name: &str, span: tachyon_frontend::oxc::span::Span) -> Result<(), Error> {
        if self.current_ir().strict && name == "yield" {
            return Err(Error::syntax(
                "unexpected token in expression: 'yield'",
                self.oxc_span(span)?,
            ));
        }
        Ok(())
    }

    fn lower_oxc_object_assignment_target(
        &mut self,
        obj: &ObjectAssignmentTarget<'_>,
    ) -> Result<(), Error> {
        // Phase 1: assign all named properties.
        for property in &obj.properties {
            match property {
                AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(id_prop) => {
                    // { foo } = x  or  { foo = default } = x
                    self.check_strict_reserved_target(
                        id_prop.binding.name.as_str(),
                        id_prop.binding.span,
                    )?;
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
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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
        self.push_destructuring_iterator_control()?;

        for element in &arr.elements {
            // record -> record, value, done. The done flag drops first; the
            // value stays (undefined when the iterator finished), so a
            // default applies uniformly to both hole and exhausted cases.
            self.emit_instruction(Instruction::ForOfNext(0))?;
            self.emit_instruction(Instruction::Drop)?;
            match element {
                None => {
                    self.emit_instruction(Instruction::Drop)?;
                }
                Some(elem) => {
                    self.lower_oxc_assignment_target_maybe_default_consume(elem)?;
                }
            }
        }

        if let Some(rest) = &arr.rest {
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            let loop_top = self.current_ir().ops.len();
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done == true: value is undefined.
            self.emit_instruction(Instruction::Drop)?;
            let exit_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let has_val_target = self.current_ir().ops.len();
            self.patch_jump(has_val, has_val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit_loop, after_loop)?;
            // record, rest array, index
            self.current_ir_mut().context.stack_depth = entry_depth + 4;
            self.emit_instruction(Instruction::Drop)?; // drop index
            // record + rest array: bind the rest target against the array so
            // the record stays the top stack region for the close below.
            self.current_ir_mut().context.stack_depth = entry_depth + 3;
            self.lower_oxc_assignment_target(&rest.target)?;
            // The exhausted record remains alone on TOS.
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        }
        // entry_depth counted the destructured source value; the pattern
        // consumed it, leaving one slot less than on entry.
        self.require_stack_depth(entry_depth.wrapping_sub(1), "array assignment pattern")?;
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
                self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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
                        self.check_strict_reserved_target(id.name.as_str(), id.span)?;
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
                self.check_strict_reserved_target(id.name.as_str(), id.span)?;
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
                // Strict code reserves `yield`/`await` as binding names:
                // the shorthand binding property is an early error.
                if property.shorthand
                    && matches!(&property.key, PropertyKey::StaticIdentifier(_))
                    && (key_str == "yield" || key_str == "await")
                    && self.current_ir().strict
                {
                    let span = self.oxc_span(property.span)?;
                    return Err(Error::syntax("unexpected token in expression", span));
                }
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
            self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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
            self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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
        // The destructured source value becomes the three-slot record.
        self.emit_instruction(Instruction::ForOfStart)?;
        self.push_destructuring_iterator_control()?;

        for element in &arr.elements {
            // record -> record, value, done. The done flag drops first; the
            // value stays (undefined when the iterator finished), so a
            // default applies uniformly to both hole and exhausted cases.
            self.emit_instruction(Instruction::ForOfNext(0))?;
            self.emit_instruction(Instruction::Drop)?;
            match element {
                None => {
                    self.emit_instruction(Instruction::Drop)?;
                }
                Some(elem) => {
                    if let BindingPatternKind::AssignmentPattern(def) = &elem.kind {
                        // A default applies only to the undefined value.
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
                        let use_default =
                            self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                        let not_default = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let use_default_target = self.current_ir().ops.len();
                        self.patch_jump(use_default, use_default_target)?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.lower_oxc_expression(&def.right)?;
                        let bind_site = self.current_ir().ops.len();
                        self.patch_jump(not_default, bind_site)?;
                        self.lower_oxc_binding_pattern(&def.left, lexical, is_const)?;
                    } else {
                        self.lower_oxc_binding_pattern(elem, lexical, is_const)?;
                    }
                }
            }
        }

        if let Some(rest) = &arr.rest {
            self.emit_instruction(Instruction::ArrayFrom(0))?;
            self.emit_instruction(Instruction::PushI32(0))?;
            let loop_top = self.current_ir().ops.len();
            self.emit_instruction(Instruction::ForOfNext(2))?;
            let has_val = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            // done == true: value is undefined.
            self.emit_instruction(Instruction::Drop)?;
            let exit_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
            let has_val_target = self.current_ir().ops.len();
            self.patch_jump(has_val, has_val_target)?;
            self.current_ir_mut().context.stack_depth = entry_depth + 5;
            self.emit_instruction(Instruction::DefineArrayEl)?;
            self.emit_instruction(Instruction::Inc)?;
            self.emit_instruction(Instruction::Goto(loop_top as u32))?;
            let after_loop = self.current_ir().ops.len();
            self.patch_jump(exit_loop, after_loop)?;
            // record, rest array, index
            self.current_ir_mut().context.stack_depth = entry_depth + 4;
            self.emit_instruction(Instruction::Drop)?; // drop index
            // record + rest array: bind the rest pattern against the array so
            // the record stays the top stack region for the close below.
            self.current_ir_mut().context.stack_depth = entry_depth + 3;
            self.lower_oxc_binding_pattern(&rest.argument, lexical, is_const)?;
            // The exhausted record remains alone on TOS.
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        } else {
            self.emit_instruction(Instruction::IteratorClose)?;
            self.pop_destructuring_iterator_control()?;
        }
        // The pattern consumed the destructured source value.
        self.require_stack_depth(entry_depth.wrapping_sub(1), "array binding pattern")?;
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
                let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
                self.emit(IrOp::MakeClosure(constant))?;
                Ok(())
            }
            Expression::ArrowFunctionExpression(function) => self.lower_oxc_arrow(function),
            Expression::ArrayExpression(array) => self.lower_oxc_array(array),
            Expression::ObjectExpression(object) => self.lower_oxc_object(object),
            Expression::ClassExpression(class) => self.lower_oxc_class(class, true),
            Expression::NewExpression(expression) => self.lower_oxc_new(expression),
            Expression::UpdateExpression(expression) => self.lower_oxc_update(expression),
            Expression::TemplateLiteral(template) => {
                self.lower_oxc_template_literal(template)
            }
            Expression::TaggedTemplateExpression(template) => {
                self.oxc_unsupported(template.span(), "tagged templates")
            }
            Expression::AwaitExpression(expression) => {
                self.lower_oxc_expression(&expression.argument)?;
                self.emit_instruction(Instruction::Await)?;
                Ok(())
            }
            Expression::YieldExpression(expression) => self.lower_oxc_yield(expression),
            Expression::MetaProperty(meta) => self.lower_oxc_import_meta(meta),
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
                AssignmentTarget::ArrayAssignmentTarget(array) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    let initializer_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let assignment_target = self.current_ir().ops.len();
                    // The backward edge carries the retained expression result
                    // below the value the pattern consumes.
                    self.current_ir_mut().context.stack_depth = entry_depth
                        .checked_add(2)
                        .ok_or_else(|| Error::new(ErrorKind::JsInternal, "stack overflow"))?;
                    self.lower_oxc_array_assignment_target(array)?;
                    self.require_stack_depth(entry_depth + 1, "assignment pattern")?;
                    let done_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let initializer_target = self.current_ir().ops.len();
                    self.patch_jump(initializer_jump, initializer_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Dup)?;
                    self.require_stack_depth(entry_depth + 2, "assignment pattern initializer")?;
                    self.emit_instruction(Instruction::Goto(
                        u32::try_from(assignment_target)
                            .map_err(|_| Error::new(ErrorKind::JsInternal, "out of memory"))?,
                    ))?;
                    let done_target = self.current_ir().ops.len();
                    self.patch_jump(done_jump, done_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 1;
                    return Ok(());
                }
                AssignmentTarget::ObjectAssignmentTarget(object) => {
                    let entry_depth = self.current_ir().context.stack_depth;
                    let initializer_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let assignment_target = self.current_ir().ops.len();
                    self.current_ir_mut().context.stack_depth = entry_depth
                        .checked_add(2)
                        .ok_or_else(|| Error::new(ErrorKind::JsInternal, "stack overflow"))?;
                    self.lower_oxc_object_assignment_target(object)?;
                    self.require_stack_depth(entry_depth + 1, "assignment pattern")?;
                    let done_jump = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                    let initializer_target = self.current_ir().ops.len();
                    self.patch_jump(initializer_jump, initializer_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth;
                    self.lower_oxc_expression(&expression.right)?;
                    self.emit_instruction(Instruction::Dup)?;
                    self.require_stack_depth(entry_depth + 2, "assignment pattern initializer")?;
                    self.emit_instruction(Instruction::Goto(
                        u32::try_from(assignment_target)
                            .map_err(|_| Error::new(ErrorKind::JsInternal, "out of memory"))?,
                    ))?;
                    let done_target = self.current_ir().ops.len();
                    self.patch_jump(done_jump, done_target)?;
                    self.current_ir_mut().context.stack_depth = entry_depth + 1;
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
        // QuickJS selects OP_eval from the syntactic callee before binding
        // resolution: a bare (parentheses-preserved) eval identifier call is
        // the direct-eval form, while eval?.() and member calls stay
        // ordinary. The identifier getter stays on the stack as the callee.
        let direct_eval_scope = if method || expression.optional {
            None
        } else {
            let function = self.current_ir();
            let last = function.ops.len().checked_sub(1);
            match last.and_then(|last| function.ops.get(last)).map(|op| &op.op) {
                Some(IrOp::Identifier {
                    name,
                    scope,
                    access: IdentifierAccess::Get,
                    ..
                }) if self.names.name(*name) == "eval" => Some(*scope),
                _ => None,
            }
        };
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
            if let Some(scope) = direct_eval_scope {
                self.emit_at(
                    IrOp::EvalCall {
                        arguments: CallArguments::Spread,
                        scope,
                        environment: None,
                    },
                    self.oxc_offset(expression.span.start)?,
                )?;
            } else {
                self.emit_instruction_at(
                    Instruction::Apply(ApplyKind::Call),
                    self.oxc_offset(expression.span.start)?,
                )?;
            }
        } else {
            let count = u16::try_from(expression.arguments.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many call arguments"))?;
            for argument in &expression.arguments {
                self.lower_oxc_expression(argument.as_expression().unwrap())?;
            }
            if let Some(scope) = direct_eval_scope {
                self.emit_at(
                    IrOp::EvalCall {
                        arguments: CallArguments::Fixed(count),
                        scope,
                        environment: None,
                    },
                    self.oxc_offset(expression.span.start)?,
                )?;
            } else {
                self.emit_instruction_at(
                    if method {
                        Instruction::CallMethod(count)
                    } else {
                        Instruction::Call(count)
                    },
                    self.oxc_offset(expression.span.start)?,
                )?;
            }
        }
        Ok(())
    }

    fn lower_oxc_yield(&mut self, expression: &YieldExpression<'_>) -> Result<(), Error> {
        // A generator's parameter defaults are parsed in a non-generator
        // context: `yield` there is the early error QuickJS reports.
        if matches!(
            self.current_ir().execution_kind,
            BytecodeFunctionKind::Generator | BytecodeFunctionKind::AsyncGenerator
        ) && !self.current_ir().context.in_function_body
        {
            let span = self.oxc_span(expression.span)?;
            return Err(Error::syntax("unexpected token in expression: 'yield'", span));
        }
        if let Some(argument) = &expression.argument {
            self.lower_oxc_expression(argument)?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        self.anonymous_function_definition = None;
        let span = self.oxc_span(expression.span)?;
        let offset = self.oxc_offset(expression.span.start)?;
        if expression.delegate {
            let asynchronous = self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator;
            self.lower_oxc_yield_star(span, offset, asynchronous)?;
        } else {
            // AsyncGenerator awaits every ordinary yield operand before
            // publishing the iterator result.
            if self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator {
                self.emit_instruction_at(Instruction::Await, offset)?;
            }
            self.emit_instruction_at(Instruction::Yield, offset)?;
            let next = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
            let depth = self.current_ir().context.stack_depth;
            self.emit_return_completion(span, true)?;
            let target = self.current_ir().ops.len();
            self.patch_jump(next, target)?;
            self.current_ir_mut().context.stack_depth = depth;
        }
        self.current_ir_mut().context.last_member_reference = None;
        self.current_ir_mut().context.last_identifier_reference = None;
        Ok(())
    }

    /// QuickJS's shared `yield*` delegation loop, ported from the legacy
    /// parser. Retains `iterator, next, placeholder, value/result`; the loop
    /// calls the delegate's cached `next`, suspends with each result, and
    /// handles `.return`/`.throw` resumptions through IteratorCall.
    fn lower_oxc_yield_star(
        &mut self,
        yield_span: Span,
        yield_offset: SourceOffset,
        asynchronous: bool,
    ) -> Result<(), Error> {
        let base_depth = self
            .current_ir()
            .context
            .stack_depth
            .checked_sub(1)
            .ok_or_else(|| Error::internal("yield* has no delegate operand"))?;
        let done = self.add_constant(IrConstant::Primitive(Value::String(
            JsString::from_static("done"),
        )))?;
        let value = self.add_constant(IrConstant::Primitive(Value::String(
            JsString::from_static("value"),
        )))?;

        self.emit_instruction(if asynchronous {
            Instruction::AsyncIteratorStart
        } else {
            Instruction::IteratorStart
        })?;
        // Second undefined is the initial argument for the delegate's cached
        // `next` method.
        self.emit_instruction(Instruction::Undefined)?;
        let loop_target = self.current_ir().ops.len();
        self.emit_instruction(Instruction::IteratorNext)?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let initial_done = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;

        let yield_target = self.current_ir().ops.len();
        if asynchronous {
            self.emit_instruction(Instruction::GetField(value))?;
            self.emit_instruction_at(Instruction::AsyncYieldStar, yield_offset)?;
        } else {
            self.emit_instruction_at(Instruction::YieldStar, yield_offset)?;
        }
        self.emit_instruction(Instruction::Dup)?;
        let return_resume = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        self.emit_instruction(Instruction::Drop)?;
        let next_loop = self.emit_instruction(Instruction::Goto(u32::MAX))?;
        self.patch_jump(next_loop, loop_target)?;

        // `.return(value)` and `.throw(value)` resume with a non-zero
        // discriminator: 1 for return, 2 for throw.
        self.current_ir_mut().context.stack_depth = base_depth + 5;
        let return_target = self.current_ir().ops.len();
        self.patch_jump(return_resume, return_target)?;
        self.emit_instruction(Instruction::PushI32(2))?;
        self.emit_instruction(Instruction::StrictEq)?;
        let throw_resume = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;

        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCall(IteratorCallKind::ReturnWithValue))?;
        let missing_return = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let return_not_done = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(return_not_done, yield_target)?;
        self.emit_instruction(Instruction::GetField(value))?;
        let return_value = self.current_ir().ops.len();
        self.patch_jump(missing_return, return_value)?;
        for _ in 0..3 {
            self.emit_instruction(Instruction::Nip)?;
        }
        self.emit_return_completion(yield_span, true)?;

        self.current_ir_mut().context.stack_depth = base_depth + 4;
        let throw_target = self.current_ir().ops.len();
        self.patch_jump(throw_resume, throw_target)?;
        self.emit_instruction(Instruction::IteratorCall(IteratorCallKind::ThrowWithValue))?;
        let missing_throw = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        self.emit_instruction(Instruction::IteratorCheckObject)?;
        self.emit_instruction(Instruction::GetField2(done))?;
        let throw_not_done = self.emit_instruction(Instruction::IfFalse(u32::MAX))?;
        self.patch_jump(throw_not_done, yield_target)?;
        let throw_done = self.emit_instruction(Instruction::Goto(u32::MAX))?;

        let missing_throw_target = self.current_ir().ops.len();
        self.patch_jump(missing_throw, missing_throw_target)?;
        self.emit_instruction(Instruction::IteratorCall(
            IteratorCallKind::ReturnWithoutValue,
        ))?;
        let close_missing = self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
        if asynchronous {
            self.emit_instruction_at(Instruction::Await, yield_offset)?;
        }
        let iterator_throw = self.current_ir().ops.len();
        self.patch_jump(close_missing, iterator_throw)?;
        self.emit_instruction(Instruction::ThrowIteratorMissingThrow)?;

        let end_target = self.current_ir().ops.len();
        self.patch_jump(initial_done, end_target)?;
        self.patch_jump(throw_done, end_target)?;
        self.current_ir_mut().context.stack_depth = base_depth + 4;
        self.emit_instruction(Instruction::GetField(value))?;
        for _ in 0..3 {
            self.emit_instruction(Instruction::Nip)?;
        }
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

                    if property.computed {
                        // QuickJS evaluates and canonicalizes the key before
                        // the value; the typed stack retains the canonical
                        // key until the define consumes it.
                        self.lower_oxc_expression(property.key.as_expression().unwrap())?;
                        self.emit_instruction(Instruction::ToPropKey)?;
                    }
                    match property.kind {
                        PropertyKind::Get | PropertyKind::Set => {
                            let method_kind = match property.kind {
                                PropertyKind::Get => DefineMethodKind::Getter,
                                PropertyKind::Set => DefineMethodKind::Setter,
                                _ => unreachable!(),
                            };
                            let function = match &property.value {
                                Expression::FunctionExpression(function) => function,
                                _ => {
                                    return Err(Error::internal(
                                        "object method value is not a function expression",
                                    ));
                                }
                            };
                            let constant =
                                self.lower_oxc_function(function, FunctionKind::Method)?;
                            self.emit(IrOp::MakeClosure(constant))?;
                            if property.computed {
                                self.emit_instruction(Instruction::DefineMethodComputed {
                                    kind: method_kind,
                                    enumerable: true,
                                })?;
                            } else {
                                let text = self.object_literal_key_text(property)?;
                                let key = self.add_constant(IrConstant::Primitive(
                                    Value::String(JsString::try_from_utf8(&text)?),
                                ))?;
                                self.emit_instruction(Instruction::DefineMethod {
                                    key,
                                    kind: method_kind,
                                    enumerable: true,
                                })?;
                            }
                        }
                        PropertyKind::Init => {
                            if property.method {
                                let function = match &property.value {
                                    Expression::FunctionExpression(function) => function,
                                    _ => {
                                        return Err(Error::internal(
                                            "object method value is not a function expression",
                                        ));
                                    }
                                };
                                let constant =
                                    self.lower_oxc_function(function, FunctionKind::Method)?;
                                self.emit(IrOp::MakeClosure(constant))?;
                                if property.computed {
                                    self.emit_instruction(Instruction::DefineMethodComputed {
                                        kind: DefineMethodKind::Method,
                                        enumerable: true,
                                    })?;
                                } else {
                                    let text = self.object_literal_key_text(property)?;
                                    let key = self.add_constant(IrConstant::Primitive(
                                        Value::String(JsString::try_from_utf8(&text)?),
                                    ))?;
                                    self.emit_instruction(Instruction::DefineMethod {
                                        key,
                                        kind: DefineMethodKind::Method,
                                        enumerable: true,
                                    })?;
                                }
                            } else {
                                self.lower_oxc_expression(&property.value)?;
                                if property.computed {
                                    self.emit_instruction(Instruction::DefineArrayEl)?;
                                    self.emit_instruction(Instruction::Drop)?;
                                } else {
                                    let text = self.object_literal_key_text(property)?;
                                    if text == "__proto__" && !property.shorthand {
                                        self.emit_instruction(Instruction::SetProto)?;
                                    } else {
                                        let key = self.add_constant(IrConstant::Primitive(
                                            Value::String(JsString::try_from_utf8(&text)?),
                                        ))?;
                                        self.emit_instruction(Instruction::DefineField(key))?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The text of a non-computed object literal key.
    fn object_literal_key_text(&mut self, property: &ObjectProperty<'_>) -> Result<String, Error> {
        Ok(match &property.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_owned(),
            PropertyKey::StringLiteral(s) => s.value.as_str().to_owned(),
            PropertyKey::NumericLiteral(n) => {
                n.raw.as_deref().unwrap_or("0").to_owned()
            }
            _ => {
                return Err(Error::internal(
                    "computed object property reached the static-key path",
                ));
            }
        })
    }

    // ---- class declarations and expressions ----

    /// Lower one class definition. Mirrors the QuickJS frontend's op stream:
    /// outer lexical binding, class scope with an inner const name binding,
    /// heritage or Undefined, private-name scope, a placeholder constructor
    /// closure plus DefineClass, element publication on (ctor, proto),
    /// then instance/static initializer installation and binding
    /// initialization in the pinned order.
    fn lower_oxc_class(&mut self, class: &Class<'_>, expression: bool) -> Result<(), Error> {
        let class_name = match &class.id {
            Some(identifier) => JsString::try_from_utf8(identifier.name.as_str())?,
            None => JsString::from_static(""),
        };
        self.lower_oxc_class_named(class, expression, class_name)
    }

    /// Class lowering with an explicit runtime display name. `export default
    /// class` names anonymous classes `"default"` while authored names stay
    /// class-local bindings.
    fn lower_oxc_class_named(
        &mut self,
        class: &Class<'_>,
        expression: bool,
        class_name: JsString,
    ) -> Result<(), Error> {
        use crate::engine::compiler::model::scope::ScopeKind;

        let outer_strict = self.current_ir().strict;
        // The entire class definition is strict, including heritage and
        // computed keys; the surrounding mode returns before the outer
        // binding initializes.
        self.current_ir_mut().strict = true;

        let name: Option<(NameId, Span)> = match &class.id {
            Some(identifier) => Some((
                self.names.intern(identifier.name.as_str()),
                self.oxc_span(identifier.span)?,
            )),
            None => None,
        };
        if !expression && name.is_none() {
            return Err(Error::syntax(
                "class statement requires a name",
                self.oxc_span(class.span)?,
            ));
        }
        let outer_binding = if expression { None } else { name };
        if let Some((outer_name, outer_span)) = outer_binding {
            self.register_lexical_binding(outer_name, outer_span, outer_span, false, false)?;
        }

        let class_scope = self.push_scope(ScopeKind::Block);
        if let Some((inner_name, inner_span)) = name {
            // The scope already covers the heritage expression, so a
            // same-name extends clause observes this inner TDZ.
            self.register_lexical_binding(inner_name, inner_span, inner_span, true, false)?;
        }

        let has_heritage = if let Some(super_class) = &class.super_class {
            self.lower_oxc_expression(super_class)?;
            true
        } else {
            self.emit_instruction(Instruction::Undefined)?;
            false
        };

        let private_scope = self.push_scope(ScopeKind::ClassPrivate);
        let constructor_placeholder = self.emit(IrOp::MakeClosure(u32::MAX))?;
        let class_name_constant =
            self.add_constant(IrConstant::Primitive(Value::String(class_name)))?;
        self.emit_instruction(Instruction::DefineClass {
            name: class_name_constant,
            has_heritage,
        })?;

        let mut constructor: Option<(u32, usize)> = None;
        let mut elements = OxcClassElementState::default();
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) => {
                    self.lower_oxc_class_method(method, &mut constructor, &mut elements, has_heritage)?;
                }
                ClassElement::StaticBlock(block) => {
                    self.lower_oxc_class_static_block(block, &mut elements)?;
                }
                ClassElement::PropertyDefinition(field) => {
                    self.lower_oxc_class_field(field, &mut elements)?;
                }
                other => {
                    return self.oxc_unsupported(
                        other.span(),
                        "private class accessors",
                    );
                }
            }
        }

        let (constructor_constant, constructor_child) = match constructor {
            Some(parsed) => parsed,
            None if has_heritage => self.synthesize_oxc_derived_class_constructor(
                self.oxc_span(class.span)?,
            )?,
            None => self.synthesize_oxc_base_class_constructor(self.oxc_span(class.span)?)?,
        };
        let constructor_name = name.map_or_else(|| self.names.intern(""), |(name, _)| name);
        {
            let ctor = self
                .functions
                .get_mut(constructor_child)
                .ok_or_else(|| Error::internal("class constructor child disappeared"))?;
            ctor.class_constructor = true;
            ctor.derived_class_constructor = has_heritage;
            ctor.function_name = Some(constructor_name);
        }

        let placeholder = self
            .current_ir_mut()
            .ops
            .get_mut(constructor_placeholder)
            .ok_or_else(|| Error::internal("class constructor placeholder disappeared"))?;
        let IrOp::MakeClosure(index) = &mut placeholder.op else {
            return Err(Error::internal(
                "class constructor placeholder changed instruction kind",
            ));
        };
        *index = constructor_constant;

        self.finish_oxc_class_instance_initializer(&mut elements)?;

        // QuickJS keeps (ctor, proto) throughout element publication, then
        // drops the prototype and initializes the private class-name binding,
        // so computed keys observed its TDZ.
        self.emit_instruction(Instruction::Drop)?;
        if let Some((inner_name, inner_span)) = name {
            self.emit_instruction(Instruction::Dup)?;
            self.emit_identifier(inner_name, inner_span, IdentifierAccess::Initialize)?;
        }
        self.finish_oxc_class_static_initializer(&mut elements)?;
        self.pop_scope(private_scope)?;
        self.pop_scope(class_scope)?;

        self.current_ir_mut().strict = outer_strict;
        if expression {
            // The constructor remains as the expression value.
        } else {
            let (outer_name, outer_span) = outer_binding
                .ok_or_else(|| Error::internal("class declaration lost its outer binding"))?;
            self.emit_identifier(outer_name, outer_span, IdentifierAccess::Initialize)?;
        }
        Ok(())
    }

    /// Lower one MethodDefinition element. Static elements wrap publication
    /// in Swap so DefineMethod/InitializePrivateMethod always see (proto,
    /// closure) for instance members and (ctor, closure) for static ones.
    fn lower_oxc_class_method(
        &mut self,
        method: &MethodDefinition<'_>,
        constructor: &mut Option<(u32, usize)>,
        elements: &mut OxcClassElementState,
        has_heritage: bool,
    ) -> Result<(), Error> {
        use crate::engine::code::bytecode::DefineMethodKind;

        let is_static = method.r#static;
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        let computed = method.computed;

        if let PropertyKey::PrivateIdentifier(private) = &method.key {
            if private.name == "constructor" {
                return Err(Error::syntax(
                    "invalid method name",
                    self.oxc_span(private.span)?,
                ));
            }
            if method.kind != MethodDefinitionKind::Method {
                return self.oxc_unsupported(method.span(), "private class accessors");
            }
            let name = self.names.intern(private.name.as_str());
            let span = self.oxc_span(private.span)?;
            let child = self.functions.len();
            let constant = self.lower_oxc_class_function(
                &method.value,
                OxcClassFunctionRole::PrivateClassMethod,
            )?;
            // A private method needs HomeObject even when its body never
            // mentions super: the runtime derives its unforgeable brand from
            // the callable's HomeObject.
            self.functions[child].needs_home_object = true;
            self.emit(IrOp::MakeClosure(constant))?;
            let local = self.register_oxc_private_binding(name, span, is_static)?;
            let initializer = self.ensure_oxc_class_initializer(elements, is_static, span)?;
            self.functions[initializer].class_private_brand = true;
            // The class stack holds the HomeObject immediately below the
            // closure; initialization consumes the closure and stores the
            // callable into the class-private local cell.
            self.emit_instruction(Instruction::InitializePrivateMethod(local))?;
        } else {
            // Computed keys evaluate after the static Swap and before the
            // method closure exists, on the (object, key) operand pair.
            if computed {
                let key = method
                    .key
                    .as_expression()
                    .ok_or_else(|| Error::internal("computed class key is not an expression"))?;
                self.lower_oxc_expression(key)?;
                self.emit_instruction(Instruction::ToPropKey)?;
            }
            let fixed = if computed {
                None
            } else {
                Some(match &method.key {
                    PropertyKey::StaticIdentifier(identifier) => {
                        identifier.name.as_str().to_owned()
                    }
                    PropertyKey::StringLiteral(literal) => literal.value.as_str().to_owned(),
                    PropertyKey::NumericLiteral(literal) => {
                        literal.raw.as_deref().unwrap_or("0").to_owned()
                    }
                    _ => {
                        return Err(Error::internal(
                            "computed class method reached the fixed-key path",
                        ));
                    }
                })
            };
            let is_constructor_name = fixed.as_deref() == Some("constructor");
            if !is_static && is_constructor_name {
                if method.kind != MethodDefinitionKind::Method
                    || method.value.generator
                    || method.value.r#async
                {
                    return Err(Error::syntax(
                        "invalid method name",
                        self.oxc_span(method.span())?,
                    ));
                }
                if constructor.is_some() {
                    return Err(Error::syntax(
                        "property constructor appears more than once",
                        self.oxc_span(method.span())?,
                    ));
                }
                let child = self.functions.len();
                let constant = if has_heritage {
                    self.lower_oxc_class_function(
                        &method.value,
                        OxcClassFunctionRole::DerivedConstructor,
                    )?
                } else {
                    self.lower_oxc_class_function(
                        &method.value,
                        OxcClassFunctionRole::BaseConstructor,
                    )?
                };
                *constructor = Some((constant, child));
            } else {
                if is_static && fixed.as_deref() == Some("prototype") {
                    return Err(Error::syntax(
                        "invalid method name",
                        self.oxc_span(method.span())?,
                    ));
                }
                let method_kind = match method.kind {
                    MethodDefinitionKind::Get => DefineMethodKind::Getter,
                    MethodDefinitionKind::Set => DefineMethodKind::Setter,
                    _ => DefineMethodKind::Method,
                };
                let constant = self.lower_oxc_class_function(
                    &method.value,
                    OxcClassFunctionRole::ClassMethod,
                )?;
                self.emit(IrOp::MakeClosure(constant))?;
                if computed {
                    self.emit_instruction(Instruction::DefineMethodComputed {
                        kind: method_kind,
                        enumerable: false,
                    })?;
                } else {
                    let key_text = fixed
                        .ok_or_else(|| Error::internal("fixed class key lost its text"))?;
                    let key = self.add_constant(IrConstant::Primitive(Value::String(
                        JsString::try_from_utf8(&key_text)?,
                    )))?;
                    self.emit_instruction(Instruction::DefineMethod {
                        key,
                        kind: method_kind,
                        enumerable: false,
                    })?;
                }
            }
        }
        if is_static {
            self.emit_instruction(Instruction::Swap)?;
        }
        Ok(())
    }

    /// Queue a class-member role for the next lower_oxc_function call.
    fn lower_oxc_class_function(
        &mut self,
        function: &Function<'_>,
        role: OxcClassFunctionRole,
    ) -> Result<u32, Error> {
        self.pending_oxc_class_role = Some(role);
        self.lower_oxc_function(function, FunctionKind::Method)
    }

    /// QuickJS's default base constructor: guard against non-new calls, run
    /// the instance initializer on this, return undefined.
    fn synthesize_oxc_base_class_constructor(
        &mut self,
        class_span: Span,
    ) -> Result<(u32, usize), Error> {
        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span: class_span,
                definition: SourceOffset::try_from_usize(class_span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: true,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: true,
                super_capabilities: SuperCapabilities::PROPERTY,
            },
            &mut self.names,
        )?);
        self.current_function = child;
        self.emit_instruction(Instruction::CheckCtor)?;
        self.emit_instruction(Instruction::PushThis)?;
        self.emit_instruction(Instruction::PushActiveFunction)?;
        self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
        self.emit_instruction(Instruction::Drop)?;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        Ok((constant, child))
    }

    /// QuickJS's default derived constructor forwards the frame's raw
    /// argc/argv through InitDerivedConstructor without materializing a rest
    /// Array, then runs the instance initializer on the initialized this.
    fn synthesize_oxc_derived_class_constructor(
        &mut self,
        class_span: Span,
    ) -> Result<(u32, usize), Error> {
        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span: class_span,
                definition: SourceOffset::try_from_usize(class_span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: None,
                private_name_binding: false,
                class_constructor: true,
                derived_class_constructor: true,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: true,
                super_capabilities: SuperCapabilities::CALL_AND_PROPERTY,
            },
            &mut self.names,
        )?);
        self.functions[child].allocate_derived_constructor_pseudo_bindings(&mut self.names)?;
        self.current_function = child;
        let this = self
            .current_ir()
            .this_local
            .ok_or_else(|| Error::internal("derived constructor has no this binding"))?;
        self.emit_instruction(Instruction::CheckCtor)?;
        self.emit_instruction(Instruction::InitDerivedConstructor)?;
        self.emit_instruction(Instruction::Dup)?;
        self.emit_instruction(Instruction::InitializeDerivedLocal(this))?;
        let active = self
            .current_ir()
            .active_function_local
            .ok_or_else(|| Error::internal("derived constructor has no active function"))?;
        self.emit_instruction(Instruction::GetLocal(active))?;
        self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
        self.emit_instruction(Instruction::ReturnDerived(this))?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        Ok((constant, child))
    }

    /// Aggregate-initializer closure creation, mirroring the old frontend's
    /// ensure_class_initializer: a Method child named per flavor, strict,
    /// arguments_forbidden, HomeObject always installed.
    fn ensure_oxc_class_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
        is_static: bool,
        span: Span,
    ) -> Result<usize, Error> {
        use crate::engine::code::function::metadata::ClassInitializerKind;

        let existing = if is_static {
            elements.static_initializer
        } else {
            elements.instance_initializer
        };
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        let initializer_name = if is_static {
            self.names.intern("<class_static_init>")
        } else {
            self.names.intern("<class_fields_init>")
        };
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope,
            }),
            FunctionKind::Method,
            FunctionSourceInfo {
                span,
                definition: SourceOffset::try_from_usize(span.start.byte_offset)
                    .map_err(|error| Error::internal(error.to_string()))?,
                range: None,
            },
            FunctionIrOptions {
                function_name: Some(initializer_name),
                private_name_binding: false,
                class_constructor: false,
                derived_class_constructor: false,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict: true,
                super_capabilities: SuperCapabilities::PROPERTY,
            },
            &mut self.names,
        )?);
        self.functions[child].class_initializer_kind = Some(if is_static {
            ClassInitializerKind::StaticElements
        } else {
            ClassInitializerKind::InstanceFields
        });
        self.functions[child].arguments_forbidden = true;
        // QuickJS installs HomeObject on both aggregate initializer closures
        // even when only a nested arrow reads super.
        self.functions[child].needs_home_object = true;
        if is_static {
            elements.static_initializer = Some(child);
        } else {
            elements.instance_initializer = Some(child);
        }
        Ok(child)
    }

    /// One class static block: its statements lower into the shared static
    /// initializer child, executed at class definition time with `this` bound
    /// to the constructor. finish_oxc_class_static_initializer closes the child
    /// and emits the MakeClosure/RunClassStaticInitializer pair.
    fn lower_oxc_class_static_block(
        &mut self,
        block: &StaticBlock<'_>,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let span = self.oxc_span(block.span)?;
        let child = self.ensure_oxc_class_initializer(elements, true, span)?;
        let parent = self.current_function;
        self.current_function = child;
        self.current_ir_mut().context.in_function_body = true;
        self.lower_oxc_statements(&block.body, StatementCompletion::Discard)?;
        self.current_function = parent;
        Ok(())
    }

    /// One public class field, mirroring the old frontend's
    /// parse_public_class_field: the initializer lowers into the shared
    /// instance/static initializer child as PushThis, the computed key read
    /// back through a hidden const binding, the initializer value,
    /// DefineField/DefineFieldComputed, Drop. Computed keys evaluate in the
    /// class scope before any initializer runs.
    fn lower_oxc_class_field(
        &mut self,
        field: &PropertyDefinition<'_>,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let is_static = field.r#static;
        let span = self.oxc_span(field.span)?;

        if let PropertyKey::PrivateIdentifier(_) = &field.key {
            return self.oxc_unsupported(field.span(), "private class fields");
        }

        let fixed = if field.computed {
            None
        } else {
            Some(match &field.key {
                PropertyKey::StaticIdentifier(identifier) => {
                    identifier.name.as_str().to_owned()
                }
                PropertyKey::StringLiteral(literal) => literal.value.as_str().to_owned(),
                PropertyKey::NumericLiteral(literal) => {
                    literal.raw.as_deref().unwrap_or("0").to_owned()
                }
                _ => {
                    return Err(Error::internal(
                        "fixed class field reached the computed-key path",
                    ));
                }
            })
        };
        // Pinned QuickJS rejects only syntactically fixed constructor and
        // prototype fields; computed keys canonicalizing to either stay valid.
        if let Some(key) = fixed.as_deref() {
            if key == "constructor" || key == "prototype" {
                return Err(Error::syntax("invalid field name", span));
            }
        }

        let child = self.ensure_oxc_class_initializer(elements, is_static, span)?;

        // Computed keys evaluate now, in the class scope, and store into a
        // hidden const binding the initializer child reads back.
        let hidden = if field.computed {
            let count = if is_static {
                &mut elements.static_computed_count
            } else {
                &mut elements.instance_computed_count
            };
            *count = count
                .checked_add(1)
                .ok_or_else(|| Error::internal("too many class fields"))?;
            let hidden = if is_static {
                self.names.intern(&format!("<static_computed_field>{count}"))
            } else {
                self.names.intern(&format!("<computed_field>{count}"))
            };
            let key = field
                .key
                .as_expression()
                .ok_or_else(|| Error::internal("computed class field key is not an expression"))?;
            self.lower_oxc_expression(key)?;
            self.emit_instruction(Instruction::ToPropKey)?;
            self.register_lexical_binding(hidden, span, span, true, false)?;
            self.emit_identifier(hidden, span, IdentifierAccess::Initialize)?;
            Some(hidden)
        } else {
            None
        };

        let parent = self.current_function;
        self.current_function = child;
        self.current_ir_mut().context.in_function_body = true;
        self.emit_instruction(Instruction::PushThis)?;
        if let Some(hidden) = hidden {
            self.emit_identifier(hidden, span, IdentifierAccess::Get)?;
        }
        if let Some(value) = &field.value {
            self.lower_oxc_expression(value)?;
        } else {
            self.emit_instruction(Instruction::Undefined)?;
        }
        if let Some(key) = fixed {
            let key = self.add_constant(IrConstant::Primitive(Value::String(
                JsString::try_from_utf8(&key)?,
            )))?;
            self.emit_instruction(Instruction::DefineField(key))?;
        } else {
            self.emit_instruction(Instruction::DefineFieldComputed)?;
        }
        self.emit_instruction(Instruction::Drop)?;
        self.current_function = parent;
        Ok(())
    }

    /// Close and install the instance initializer closure:
    /// MakeClosure; InstallClassInstanceInitializer on (ctor, proto).
    fn finish_oxc_class_instance_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let Some(child) = elements.instance_initializer.take() else {
            return Ok(());
        };
        let parent = self.current_function;
        self.current_function = child;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::InstallClassInstanceInitializer)?;
        Ok(())
    }

    /// Close and run the static initializer closure: MakeClosure;
    /// RunClassStaticInitializer on (ctor, closure).
    fn finish_oxc_class_static_initializer(
        &mut self,
        elements: &mut OxcClassElementState,
    ) -> Result<(), Error> {
        let Some(child) = elements.static_initializer.take() else {
            return Ok(());
        };
        let parent = self.current_function;
        self.current_function = child;
        self.emit_instruction(Instruction::Undefined)?;
        self.emit_instruction(Instruction::Return)?;
        self.current_function = parent;
        let constant = self.add_constant(IrConstant::Child(child))?;
        self.emit(IrOp::MakeClosure(constant))?;
        self.emit_instruction(Instruction::RunClassStaticInitializer)?;
        Ok(())
    }

    /// Register one class-private method binding in the ClassPrivate scope,
    /// allocating its local cell. Rejects duplicates with QuickJS's message.
    fn register_oxc_private_binding(
        &mut self,
        name: NameId,
        span: Span,
        is_static: bool,
    ) -> Result<u16, Error> {
        use crate::engine::compiler::model::bindings::{
            BindingKind, BindingStorage,
        };
        use crate::engine::compiler::model::scope::ScopeKind;
        use crate::engine::compiler::MAX_LOCAL_VARIABLES;

        let scope = self.current_ir().context.current_scope;
        if self
            .current_ir()
            .scopes
            .get(scope.index())
            .is_none_or(|scope| scope.kind != ScopeKind::ClassPrivate)
        {
            return Err(Error::internal(
                "private field declaration escaped the class-private scope",
            ));
        }
        if self.current_ir().binding_id_in_scope(scope, name).is_some() {
            return Err(Error::syntax(
                "private class field is already defined",
                span,
            ));
        }
        let function = self.current_ir_mut();
        if function.locals.len() >= MAX_LOCAL_VARIABLES {
            return Err(
                Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
            );
        }
        let local = u16::try_from(function.locals.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
        function.locals.push(name);
        function.ir.add_binding(
            scope,
            scope,
            name,
            BindingStorage::Local(local),
            BindingKind::PrivateMethod { is_static },
            Some(span),
        );
        Ok(local)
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
        // Module-body function declarations publish link-time initializers
        // instead of body bytecode (legacy parse_module_function_declaration).
        // Blocks inside module code keep the ordinary scoped path below.
        if matches!(self.current_ir().kind, FunctionKind::Module)
            && self.current_ir().context.current_scope == self.current_ir().body_scope
        {
            return self.lower_oxc_module_function_declaration(
                function,
                ModuleDeclarationExport::None,
            );
        }
        let identifier = function.id.as_ref().ok_or_else(|| {
            Error::syntax(
                "function declaration requires a name",
                self.oxc_span(function.span).unwrap_or_default(),
            )
        })?;
        let name = self.names.intern(identifier.name.as_str());
        let span = self.oxc_span(identifier.span)?;
        // `yield` lexes as a contextual keyword in generator context and as
        // a reserved word in strict code; in both spellings a declaration
        // cannot take it as a name. QuickJS reports the missing function
        // name.
        if identifier.name.as_str() == "yield"
            && (self.current_ir().strict
                || matches!(
                    self.current_ir().execution_kind,
                    BytecodeFunctionKind::Generator | BytecodeFunctionKind::AsyncGenerator
                ))
        {
            return Err(Error::syntax("function name expected", span));
        }
        // Annex B.3.2 duplicate rule: a function declaration in a
        // non-var scope is lexical for redeclaration purposes. QuickJS
        // rejects a second same-name declaration in the same block or
        // switch scope unless both are synchronous ordinary functions in
        // sloppy mode. The declaration still publishes through the var
        // binding below, which is the simplified oxc-lowering behavior
        // the passing function-declaration suites rely on.
        let non_ordinary = function.r#async || function.generator;
        let current_scope = self.current_ir().context.current_scope;
        if current_scope != self.current_ir().var_scope {
            if let Some(index) = self
                .annex_b_scoped_declarations
                .iter()
                .rposition(|entry| {
                    entry.0 == self.current_function
                        && entry.1 == current_scope
                        && entry.2 == name
                })
            {
                let prior_non_ordinary = self.annex_b_scoped_declarations[index].3;
                let duplicate_ordinary = !prior_non_ordinary && !non_ordinary;
                if self.current_ir().strict || !duplicate_ordinary {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        span,
                    ));
                }
            }
            self.annex_b_scoped_declarations
                .push((self.current_function, current_scope, name, non_ordinary));
        }
        self.register_var_binding(name, span, span)?;
        let constant = self.lower_oxc_function(function, FunctionKind::Ordinary)?;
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

    fn lower_oxc_function(
        &mut self,
        function: &Function<'_>,
        kind: FunctionKind,
    ) -> Result<u32, Error> {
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
        // Class members carry their definition role before the builder is
        // created: constructor flags participate in FunctionBuilder
        // validation, and super capability checks run while the member
        // body is still being lowered.
        let class_role = self
            .pending_oxc_class_role
            .take()
            .unwrap_or(OxcClassFunctionRole::NotInClass);
        let class_constructor = matches!(
            class_role,
            OxcClassFunctionRole::BaseConstructor | OxcClassFunctionRole::DerivedConstructor
        );
        let derived_class_constructor =
            matches!(class_role, OxcClassFunctionRole::DerivedConstructor);
        let super_capabilities = match kind {
            FunctionKind::Method if derived_class_constructor => {
                SuperCapabilities::CALL_AND_PROPERTY
            }
            FunctionKind::Method => SuperCapabilities::PROPERTY,
            _ => SuperCapabilities::NONE,
        };
        self.functions.push(FunctionBuilder::new(
            Some(ParentLink {
                function: parent,
                definition_scope: parent_scope,
            }),
            kind,
            FunctionSourceInfo {
                span: self.oxc_span(function.span)?,
                definition: self.oxc_offset(function.span.start)?,
                range: Some(
                    self.oxc_offset(function.span.start)?..self.oxc_offset(function.span.end)?,
                ),
            },
            FunctionIrOptions {
                function_name,
                private_name_binding: matches!(kind, FunctionKind::Ordinary)
                    && function_name.is_some(),
                class_constructor,
                derived_class_constructor,
                parameters: Vec::new(),
                defined_argument_count: 0,
                has_simple_parameter_list: true,
                rest_parameter: None,
                strict,
                super_capabilities,
            },
            &mut self.names,
        )?);
        self.functions[child].execution_kind = match (function.r#async, function.generator) {
            (false, false) => BytecodeFunctionKind::Normal,
            (false, true) => BytecodeFunctionKind::Generator,
            (true, false) => BytecodeFunctionKind::Async,
            (true, true) => BytecodeFunctionKind::AsyncGenerator,
        };
        self.current_function = child;
        // A derived constructor resolves this/super through its own
        // pseudo-bindings (old frontend allocated them right after the
        // builder existed, before the body was parsed).
        if derived_class_constructor {
            self.functions[child].allocate_derived_constructor_pseudo_bindings(&mut self.names)?;
        }
        // Class-constructor guard, QuickJS-ordered: after parameter
        // registration, before every initializer. The old frontend hoisted
        // this fragment to op 0 of the function; emitting it here, before
        // Phase 2 emits any initializer, produces the same op stream.
        if class_constructor {
            self.emit_instruction(Instruction::CheckCtor)?;
            if !derived_class_constructor {
                self.emit_instruction(Instruction::PushThis)?;
                self.emit_instruction(Instruction::PushActiveFunction)?;
                self.emit_instruction(Instruction::CallClassInstanceInitializer)?;
                self.emit_instruction(Instruction::Drop)?;
            }
        }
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
                                self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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
                                self.emit_instruction(Instruction::Undefined)?;
                        self.emit_instruction(Instruction::StrictEq)?;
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

        // Module root: register into the IrModule record as a module-global
        // binding (Var origin), including import collisions. Ported from the
        // legacy register_var_declaration's FunctionKind::Module branch.
        if matches!(self.current_ir().kind, FunctionKind::Module) {
            if let Some((_, binding)) = self
                .current_ir()
                .binding_id_from_scope(self.current_ir().context.current_scope, name)
            {
                let BindingStorage::Module(module_binding) =
                    self.current_ir().bindings[binding.0].storage
                else {
                    return Err(Error::internal(
                        "module declaration resolved to non-module storage",
                    ));
                };
                if self
                    .module
                    .as_ref()
                    .and_then(|module| module.binding(module_binding).ok())
                    .and_then(|binding| binding.declaration)
                    .is_some_and(|declaration| {
                        matches!(declaration, module::ModuleDeclarationOrigin::Lexical { .. })
                    })
                {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        _conflict_span,
                    ));
                }
            }
            if let Some(existing) = self
                .current_ir()
                .binding_id_in_scope(self.current_ir().var_scope, name)
            {
                let BindingStorage::Module(module_binding) =
                    self.current_ir().bindings[existing.0].storage
                else {
                    return Err(Error::internal("module var resolved to non-module storage"));
                };
                let first_declaration = self
                    .module
                    .as_ref()
                    .and_then(|module| module.binding(module_binding).ok())
                    .is_some_and(|binding| binding.declaration.is_none());
                if first_declaration {
                    let declaration_scope = self.current_ir().context.current_scope;
                    let function = self.current_ir_mut();
                    let binding_record = function
                        .bindings
                        .get_mut(existing.0)
                        .ok_or_else(|| Error::internal("module var binding moved"))?;
                    binding_record.declaration_scope = declaration_scope;
                    binding_record.declaration_span = Some(declaration_span);
                }
                let module_binding = self.add_module_binding(
                    name,
                    module::ModuleDeclarationOrigin::Var,
                )?;
                self.export_module_declaration(name, module_binding, declaration_span)?;
                return Ok(());
            }
            let module_binding = self.add_module_binding(
                name,
                module::ModuleDeclarationOrigin::Var,
            )?;
            let function = self.current_ir_mut();
            function.ir.add_binding(
                function.ir.var_scope,
                function.context.current_scope,
                name,
                BindingStorage::Module(module_binding),
                BindingKind::Normal,
                Some(declaration_span),
            );
            self.export_module_declaration(name, module_binding, declaration_span)?;
            return Ok(());
        }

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

        // Module root: register into the IrModule record as a module-global
        // binding. Ported from the legacy register_lexical_binding's
        // FunctionKind::Module branch (register_lexical_binding_in_scope).
        let module_scope = self.current_ir().context.current_scope;
        let is_module_body = matches!(
            self.current_ir().scopes[module_scope.index()].kind,
            ScopeKind::ProgramBody
        ) && matches!(self.current_ir().kind, FunctionKind::Module)
            && module_scope == self.current_ir().body_scope;
        if is_module_body {
            let result = self.register_module_lexical_binding(name, span, is_const);
            // QuickJS keeps module-body lexical declarations in its global
            // variable table, so a conflict there is a global redefinition.
            return match result {
                Err(error)
                    if error.message() == "invalid redefinition of lexical identifier" =>
                {
                    Err(Error::syntax(
                        "invalid redefinition of global identifier",
                        error.span().unwrap_or(span),
                    ))
                }
                result => result,
            };
        }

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

        // A module var hoists into the module's var scope; a lexical
        // declared at the var's declaration scope or inside it conflicts
        // (QuickJS module `invalid redefinition of module identifier`).
        if let Some(record) = function.ir.binding_in_scope(function.ir.var_scope, name) {
            if let (BindingStorage::Module(_), BindingKind::Normal) = (record.storage, record.kind) {
                if function.scope_is_within(record.declaration_scope, scope) {
                    return Err(Error::syntax(
                        "invalid redefinition of module identifier",
                        span,
                    ));
                }
            }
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
        // The caller positions this after every parameter initializer and
        // before the first body operation, which matches QuickJS placement
        // before the authored body scope.
        self.emit_instruction(Instruction::InitialYield)?;
        Ok(())
    }

    /// Emit the shared return path for an already-evaluated value at TOS.
    /// Generator resumption uses this same path when a return(value) call is
    /// injected at a yield, so iterator and finally unwinding stays identical
    /// to an authored ReturnStatement.
    pub(in crate::engine::compiler) fn emit_return_completion(
        &mut self,
        return_span: Span,
        await_async_generator_value: bool,
    ) -> Result<(), Error> {
        use crate::engine::compiler::parser::context::BreakControlKind;
        let return_offset = SourceOffset::try_from_usize(return_span.start.byte_offset)
            .map_err(|error| Error::internal(error.to_string()))?;
        if await_async_generator_value
            && self.current_ir().execution_kind == BytecodeFunctionKind::AsyncGenerator
        {
            // Pinned QuickJS performs this await before any iterator-close
            // or finally work so a rejected return value wins with the same
            // observable ordering as an authored return.
            self.emit_instruction_at(Instruction::Await, return_offset)?;
        }
        let async_iterator_return = if self.current_ir().execution_kind
            == BytecodeFunctionKind::AsyncGenerator
            && self
                .current_ir()
                .context
                .break_controls
                .iter()
                .any(|control| {
                    matches!(
                        control.kind,
                        BreakControlKind::DestructuringIterator | BreakControlKind::ForOf
                    )
                })
        {
            Some(self.add_constant(IrConstant::Primitive(Value::String(
                JsString::from_static("return"),
            )))?)
        } else {
            None
        };
        // QuickJS walks the control stack inner to outer and interleaves
        // iterator closing with finally execution. Keeping that order is
        // observable when either an iterator return method or a finally body
        // throws, and is required for nested unwind regions.
        let unwind_controls = self
            .current_ir()
            .context
            .break_controls
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, control)| {
                matches!(
                    control.kind,
                    BreakControlKind::DestructuringIterator
                        | BreakControlKind::ForOfAssignmentFragment
                        | BreakControlKind::ForOf
                        | BreakControlKind::TryFinally
                )
                .then_some((index, control.kind, control.entry_depth))
            })
            .collect::<Vec<_>>();
        for (control_index, kind, handler_depth) in unwind_controls {
            match kind {
                BreakControlKind::DestructuringIterator | BreakControlKind::ForOf => {
                    if handler_depth < 3
                        || handler_depth > self.current_ir().context.stack_depth
                    {
                        return Err(Error::internal(
                            "return unwind targeted an invalid iterator record",
                        ));
                    }
                    if let Some(return_name) = async_iterator_return {
                        // Pinned QuickJS hand-lowers async-generator return
                        // cleanup instead of relying on IteratorClose.
                        self.emit_instruction(Instruction::IteratorDetachPreserve)?;
                        self.current_ir_mut().context.stack_depth = handler_depth - 1;
                        self.emit_instruction(Instruction::GetField2(return_name))?;
                        self.emit_instruction(Instruction::Dup)?;
                        self.emit_instruction(Instruction::IsUndefinedOrNull)?;
                        let missing_return =
                            self.emit_instruction(Instruction::IfTrue(u32::MAX))?;
                        self.emit_instruction(Instruction::CallMethod(0))?;
                        self.emit_instruction(Instruction::IteratorCheckObject)?;
                        self.emit_instruction(Instruction::Await)?;
                        let close_done = self.emit_instruction(Instruction::Goto(u32::MAX))?;
                        let missing_target = self.current_ir().ops.len();
                        self.current_ir_mut().context.stack_depth = handler_depth;
                        self.patch_jump(missing_return, missing_target)?;
                        // Drop the nullish method; the common tail then drops
                        // the retained iterator or settled close result.
                        self.emit_instruction(Instruction::Drop)?;
                        let close_done_target = self.current_ir().ops.len();
                        self.patch_jump(close_done, close_done_target)?;
                        self.require_stack_depth(
                            handler_depth - 1,
                            "async-generator iterator-return branch",
                        )?;
                        self.emit_instruction(Instruction::Drop)?;
                        self.current_ir_mut().context.stack_depth = handler_depth - 2;
                    } else {
                        self.emit_instruction(Instruction::IteratorClosePreserve)?;
                        // The generic instruction effect is value preserving,
                        // but this typed form also truncates the complete
                        // iterator record and any finally operands above it.
                        self.current_ir_mut().context.stack_depth = handler_depth - 2;
                    }
                }
                BreakControlKind::ForOfAssignmentFragment => {
                    if handler_depth < 3
                        || handler_depth > self.current_ir().context.stack_depth
                    {
                        return Err(Error::internal(
                            "return unwind targeted an invalid for-of assignment record",
                        ));
                    }
                    self.emit_instruction(Instruction::IteratorDropPreserve)?;
                    // Leaving the precompiled head assignment abandons the
                    // outer record without invoking IteratorClose.
                    self.current_ir_mut().context.stack_depth = handler_depth - 2;
                }
                BreakControlKind::TryFinally => {
                    // Preserve the return value while removing everything
                    // through the nearest catch marker, then call the
                    // associated finally body.
                    self.emit_instruction(Instruction::NipCatch)?;
                    if handler_depth > self.current_ir().context.stack_depth {
                        return Err(Error::internal(
                            "return unwind targeted a deeper catch marker",
                        ));
                    }
                    self.current_ir_mut().context.stack_depth = handler_depth;
                    let gosub = self.emit_instruction(Instruction::Gosub(u32::MAX))?;
                    self.current_ir_mut().context.break_controls[control_index]
                        .finally_gosubs
                        .push(gosub);
                }
                _ => unreachable!("return unwind list contains an ordinary control"),
            }
        }
        let instruction = if self.current_ir().derived_class_constructor {
            Instruction::ReturnDerived(
                self.current_ir()
                    .this_local
                    .ok_or_else(|| Error::internal("derived constructor has no this binding"))?,
            )
        } else {
            Instruction::Return
        };
        self.emit_instruction_at(instruction, return_offset)?;
        Ok(())
    }

    pub(in crate::engine::compiler) fn require_stack_depth(
        &self,
        expected: usize,
        construct: &str,
    ) -> Result<(), Error> {
        if self.current_ir().context.stack_depth == expected {
            Ok(())
        } else {
            Err(Error::internal(format!(
                "{construct} changed the enclosing stack depth"
            )))
        }
    }



    pub(in crate::engine::compiler) fn push_switch_control(
        &mut self,
        switch_depth: usize,
        label_name: Option<String>,
    ) -> Result<(), Error> {
        self.push_break_control(BreakControlKind::Switch, label_name, switch_depth, 1);
        Ok(())
    }

    /// QuickJS restores the outer scope level on the for-in break entry while
    /// retaining its one hidden enumeration object across local continue.
    pub(in crate::engine::compiler) fn push_for_in_control(
        &mut self,
        entry_depth: usize,
        label_name: Option<String>,
        outer_scope: crate::engine::compiler::model::scope::ScopeId,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(1)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.push_break_control_at(
            BreakControlKind::ForIn,
            label_name,
            outer_scope,
            record_depth,
            1,
        );
        Ok(())
    }

    /// QuickJS changes a for-of/for-await BlockEnv's scope level back to the
    /// level outside the enumeration scope. A same-loop break/continue
    /// closes the current lexical head cell while retaining the three-slot
    /// iterator record for the loop's shared next/close tail.
    pub(in crate::engine::compiler) fn push_for_of_control(
        &mut self,
        entry_depth: usize,
        label_name: Option<String>,
        outer_scope: crate::engine::compiler::model::scope::ScopeId,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.push_break_control_at(
            BreakControlKind::ForOf,
            label_name,
            outer_scope,
            record_depth,
            3,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_destructuring_iterator_control(
        &mut self,
    ) -> Result<(), Error> {
        let record_depth = self.current_ir().context.stack_depth;
        if record_depth < 3 {
            return Err(Error::internal(
                "destructuring iterator record is below the stack base",
            ));
        }
        self.push_break_control(BreakControlKind::DestructuringIterator, None, record_depth, 3);
        Ok(())
    }

    pub(in crate::engine::compiler) fn pop_destructuring_iterator_control(
        &mut self,
    ) -> Result<(), Error> {
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::DestructuringIterator
            || control.label_name.is_some()
            || control.entry_depth
                != self
                    .current_ir()
                    .context
                    .stack_depth
                    .checked_add(3)
                    .ok_or_else(|| Error::internal("stack overflow"))?
            || control.drop_count != 3
            || !control.break_jumps.is_empty()
            || !control.continue_jumps.is_empty()
            || !control.finally_gosubs.is_empty()
        {
            return Err(Error::internal(
                "destructuring iterator control stack is unbalanced",
            ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn push_for_of_assignment_fragment_control(
        &mut self,
        entry_depth: usize,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        self.require_stack_depth(record_depth + 1, "for-of assignment fragment entry")?;
        self.push_break_control(
            BreakControlKind::ForOfAssignmentFragment,
            None,
            record_depth,
            3,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn pop_for_of_assignment_fragment_control(
        &mut self,
        entry_depth: usize,
    ) -> Result<(), Error> {
        let record_depth = entry_depth
            .checked_add(3)
            .ok_or_else(|| Error::internal("stack overflow"))?;
        let control = self.pop_break_control()?;
        if control.kind != BreakControlKind::ForOfAssignmentFragment
            || control.label_name.is_some()
            || control.entry_depth != record_depth
            || control.drop_count != 3
            || !control.break_jumps.is_empty()
            || !control.continue_jumps.is_empty()
            || !control.finally_gosubs.is_empty()
        {
            return Err(Error::internal(
                "for-of assignment fragment control stack is unbalanced",
            ));
        }
        Ok(())
    }

    /// Push a control recording an explicit scope, unlike push_break_control
    /// which always captures the current parser scope.
    pub(in crate::engine::compiler) fn push_break_control_at(
        &mut self,
        kind: BreakControlKind,
        label_name: Option<String>,
        scope: crate::engine::compiler::model::scope::ScopeId,
        entry_depth: usize,
        drop_count: usize,
    ) {
        self.current_ir_mut()
            .context
            .break_controls
            .push(crate::engine::compiler::parser::context::BreakControlContext {
                kind,
                label_name,
                scope,
                entry_depth,
                drop_count,
                break_jumps: Vec::new(),
                continue_jumps: Vec::new(),
                finally_gosubs: Vec::new(),
            });
    }

    pub(in crate::engine::compiler) fn push_break_control(
        &mut self,
        kind: BreakControlKind,
        label_name: Option<String>,
        entry_depth: usize,
        drop_count: usize,
    ) {
        let scope = self.current_ir().context.current_scope;
        self.push_break_control_at(kind, label_name, scope, entry_depth, drop_count);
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

/// `export default <expr>` names its anonymous function definitions
/// before the assignment stores them in the `*default*` cell (QuickJS
/// `OP_set_name` path, legacy parse_module_default_export).
fn oxc_is_anonymous_function_definition(expression: &Expression<'_>) -> bool {
    // QuickJS's default-export name pass-through survives parentheses: the
    // parenthesized expression still receives the synthetic name.
    let mut expression = expression;
    while let Expression::ParenthesizedExpression(paren) = expression {
        expression = &paren.expression;
    }
    match expression {
        Expression::FunctionExpression(function) => function.id.is_none(),
        Expression::ArrowFunctionExpression(_) => true,
        Expression::ClassExpression(class) => class.id.is_none(),
        _ => false,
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

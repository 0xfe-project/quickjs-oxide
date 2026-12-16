//! Static ECMAScript module records and root-binding lowering (OXC path).
//!
//! The layout follows QuickJS 2026-06-04's `JSModuleDef` boundary: module
//! declarations/imports are closure slots on the synthetic root function,
//! while this parser-owned record retains source-order request and export
//! tables until those slots have been seeded and linked. The OXC AST
//! lowering in `parser/oxc.rs` drives these helpers; no token walking
//! happens here.

use crate::engine::api::error::Error;
use crate::engine::api::error::ErrorKind;
use crate::engine::api::error::NativeErrorMessage;
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::compiler::model::bindings::BindingKind;
use crate::engine::compiler::model::bindings::BindingStorage;
use crate::engine::compiler::model::ir::function::FunctionKind;
use crate::engine::compiler::model::ir::function::FunctionTree;
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::parser::context::ModuleDeclarationExport;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::value::JsString;
use tachyon_core::FxHashMap;

use crate::engine::code::module::{
    MODULE_DEFAULT_BINDING_NAME, MODULE_IMPORT_META_BINDING_NAME, ModuleExport, ModuleExportTarget,
    ModuleImport, ModuleImportAttributes, ModuleImportCollision, ModuleImportCollisionDeclaration,
    ModuleImportName, ModuleLinkInitializer, ModuleLinkInitializerValue, ModuleRequest,
    ModuleStarExport, UnlinkedModule, UnlinkedModuleTables,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ModuleBindingId(pub(super) usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModuleDeclarationOrigin {
    Var,
    Lexical {
        is_const: bool,
    },
    Function {
        constant: u32,
        inferred_name: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModuleImportKind {
    Named,
    Namespace,
}

#[derive(Clone, Debug)]
pub(super) struct IrModuleBinding {
    pub(super) name: NameId,
    pub(super) declaration: Option<ModuleDeclarationOrigin>,
    pub(super) declaration_scope: Option<ScopeId>,
    pub(super) import: Option<ModuleImportKind>,
    pub(super) is_import_meta: bool,
    pub(super) closure_index: Option<u16>,
}

#[derive(Clone, Debug)]
pub(super) struct IrModuleLocalExport {
    local_name: NameId,
    export_name: JsString,
    span: Span,
    binding: Option<ModuleBindingId>,
}

#[derive(Clone, Debug)]
pub(super) struct IrModuleImport {
    pub(super) request: crate::engine::code::module::ModuleRequestIndex,
    pub(super) import_name: ModuleImportName,
    pub(super) binding: ModuleBindingId,
}

#[derive(Debug, Default)]
pub(super) struct IrModule {
    pub(super) bindings: Vec<IrModuleBinding>,
    pub(super) declaration_order: Vec<ModuleBindingId>,
    pub(super) requested_modules: Vec<ModuleRequest>,
    pub(super) imports: Vec<IrModuleImport>,
    local_exports: Vec<IrModuleLocalExport>,
    exports: Vec<ModuleExport>,
    pub(super) star_exports: Vec<ModuleStarExport>,
}

impl IrModule {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn binding(&self, id: ModuleBindingId) -> Result<&IrModuleBinding, Error> {
        self.bindings
            .get(id.0)
            .ok_or_else(|| Error::internal("module binding ID is out of bounds"))
    }

    pub(super) fn binding_id(&self, name: NameId) -> Option<ModuleBindingId> {
        self.bindings
            .iter()
            .position(|binding| binding.name == name)
            .map(ModuleBindingId)
    }

    pub(super) fn binding_mut(
        &mut self,
        id: ModuleBindingId,
    ) -> Result<&mut IrModuleBinding, Error> {
        self.bindings
            .get_mut(id.0)
            .ok_or_else(|| Error::internal("module binding ID is out of bounds"))
    }

    pub(super) fn add_local_export(
        &mut self,
        local_name: NameId,
        export_name: JsString,
        span: Span,
    ) -> Result<(), Error> {
        if self
            .local_exports
            .iter()
            .any(|entry| entry.export_name == export_name)
            || self
                .exports
                .iter()
                .any(|entry| entry.export_name == export_name)
        {
            let mut message = NativeErrorMessage::new();
            message.push_utf8("duplicate exported name '");
            export_name.push_atom_get_str_to(&mut message);
            message.push_utf8("'");
            return Err(Error::from_native_message(ErrorKind::Syntax, message).with_span(span));
        }
        self.local_exports.push(IrModuleLocalExport {
            local_name,
            export_name,
            span,
            binding: None,
        });
        Ok(())
    }

    pub(super) fn add_indirect_export(
        &mut self,
        export_name: JsString,
        target: ModuleExportTarget,
        span: Span,
    ) -> Result<(), Error> {
        if self
            .local_exports
            .iter()
            .any(|entry| entry.export_name == export_name)
            || self
                .exports
                .iter()
                .any(|entry| entry.export_name == export_name)
        {
            let mut message = NativeErrorMessage::new();
            message.push_utf8("duplicate exported name '");
            export_name.push_atom_get_str_to(&mut message);
            message.push_utf8("'");
            return Err(Error::from_native_message(ErrorKind::Syntax, message).with_span(span));
        }
        self.exports.push(ModuleExport {
            export_name,
            target,
        });
        Ok(())
    }
}

impl<'source> Parser<'source> {
    /// OXC twin of the legacy `register_module_import_binding`. `span` is
    /// the local binding identifier; `diagnostic_span` reproduces QuickJS's
    /// `add_import` current-token position, which the token parser only
    /// observed after advancing past the identifier.
    pub(super) fn register_module_import_binding(
        &mut self,
        name: NameId,
        span: Span,
        diagnostic_span: Span,
        is_namespace: bool,
    ) -> Result<ModuleBindingId, Error> {
        if matches!(self.names.name(name), "eval" | "arguments") {
            return Err(Error::syntax("invalid import binding", diagnostic_span));
        }
        if !matches!(self.current_ir().kind, FunctionKind::Module)
            || self.current_ir().context.current_scope != self.current_ir().body_scope
        {
            return Err(Error::internal(
                "module import binding escaped the module body",
            ));
        }
        let import = if is_namespace {
            ModuleImportKind::Namespace
        } else {
            ModuleImportKind::Named
        };
        let binding = {
            let module = self.module_ir_mut()?;
            if let Some(binding) = module.binding_id(name) {
                let record = module.binding_mut(binding)?;
                if record.import.is_some() {
                    return Err(Error::syntax(
                        "invalid redefinition of lexical identifier",
                        span,
                    ));
                }
                record.import = Some(import);
                binding
            } else {
                let binding = ModuleBindingId(module.bindings.len());
                module.bindings.push(IrModuleBinding {
                    name,
                    declaration: None,
                    declaration_scope: None,
                    import: Some(import),
                    is_import_meta: false,
                    closure_index: None,
                });
                binding
            }
        };

        let scope = self.current_ir().context.current_scope;
        if let Some(existing) = self.current_ir().binding_id_in_scope(scope, name) {
            let record = self
                .current_ir_mut()
                .bindings
                .get_mut(existing.0)
                .ok_or_else(|| Error::internal("module import binding moved"))?;
            if record.storage != BindingStorage::Module(binding) {
                return Err(Error::internal(
                    "module import collision resolved to different storage",
                ));
            }
            record.kind = BindingKind::Lexical { is_const: true };
        } else {
            let function = self.current_ir_mut();
            function.ir.add_binding(
                scope,
                scope,
                name,
                BindingStorage::Module(binding),
                BindingKind::Lexical { is_const: true },
                Some(span),
            );
        }
        Ok(binding)
    }

    pub(super) fn add_module_binding(
        &mut self,
        name: NameId,
        declaration: ModuleDeclarationOrigin,
    ) -> Result<ModuleBindingId, Error> {
        let declaration_scope = self.current_ir().context.current_scope;
        let module = self.module_ir_mut()?;
        if let Some(id) = module.binding_id(name) {
            let first_declaration = module.binding(id)?.declaration.is_none();
            let replaces_with_function =
                matches!(declaration, ModuleDeclarationOrigin::Function { .. });
            if let ModuleDeclarationOrigin::Function {
                constant,
                inferred_name,
            } = declaration
            {
                module.binding_mut(id)?.declaration = Some(ModuleDeclarationOrigin::Function {
                    constant,
                    inferred_name,
                });
            } else if first_declaration {
                module.binding_mut(id)?.declaration = Some(declaration);
            }
            if first_declaration {
                module.binding_mut(id)?.declaration_scope = Some(declaration_scope);
                module.declaration_order.push(id);
            } else if replaces_with_function {
                let position = module
                    .declaration_order
                    .iter()
                    .position(|candidate| *candidate == id)
                    .ok_or_else(|| {
                        Error::internal("module declaration order omitted an existing binding")
                    })?;
                module.declaration_order.remove(position);
                module.declaration_order.push(id);
            }
            return Ok(id);
        }
        let id = ModuleBindingId(module.bindings.len());
        module.bindings.push(IrModuleBinding {
            name,
            declaration: Some(declaration),
            declaration_scope: Some(declaration_scope),
            import: None,
            is_import_meta: false,
            closure_index: None,
        });
        module.declaration_order.push(id);
        Ok(id)
    }

    pub(super) fn ensure_module_import_meta_binding(&mut self) -> Result<(), Error> {
        let import_meta_name = self.pseudo_name(MODULE_IMPORT_META_BINDING_NAME);
        let binding = if let Some((index, _)) = self
            .module
            .as_ref()
            .ok_or_else(|| Error::internal("import.meta has no module record"))?
            .bindings
            .iter()
            .enumerate()
            .find(|(_, binding)| binding.is_import_meta)
        {
            ModuleBindingId(index)
        } else {
            let module = self.module_ir_mut()?;
            let binding = ModuleBindingId(module.bindings.len());
            module.bindings.push(IrModuleBinding {
                name: import_meta_name,
                declaration: None,
                declaration_scope: None,
                import: None,
                is_import_meta: true,
                closure_index: None,
            });
            binding
        };

        let root = self
            .functions
            .first_mut()
            .ok_or_else(|| Error::internal("module parser has no root function"))?;
        let scope = root.body_scope;
        if let Some(existing) = root.binding_id_in_scope(scope, import_meta_name) {
            let existing = root
                .bindings
                .get(existing.0)
                .ok_or_else(|| Error::internal("import.meta binding moved"))?;
            if existing.storage != BindingStorage::Module(binding)
                || existing.kind != (BindingKind::Lexical { is_const: true })
            {
                return Err(Error::internal("import.meta binding is malformed"));
            }
        } else {
            root.add_binding(
                scope,
                scope,
                import_meta_name,
                BindingStorage::Module(binding),
                BindingKind::Lexical { is_const: true },
                None,
            );
        }
        Ok(())
    }

    pub(super) fn export_module_declaration(
        &mut self,
        name: NameId,
        binding: ModuleBindingId,
        span: Span,
    ) -> Result<(), Error> {
        let export_name = match self.current_module_declaration_export() {
            ModuleDeclarationExport::None => return Ok(()),
            ModuleDeclarationExport::Named => JsString::try_from_utf8(self.names.name(name))?,
            ModuleDeclarationExport::Default => JsString::from_static("default"),
        };
        let module = self.module_ir_mut()?;
        let actual = module.binding(binding)?;
        if actual.name != name {
            return Err(Error::internal("module declaration binding name changed"));
        }
        module.add_local_export(name, export_name, span)
    }

    pub(super) fn current_module_declaration_export(&self) -> ModuleDeclarationExport {
        if self.module_declaration_export_target
            == Some((
                self.current_function,
                self.current_ir().context.current_scope,
            ))
        {
            self.module_declaration_export
        } else {
            ModuleDeclarationExport::None
        }
    }

    /// OXC twin of the legacy `with_module_declaration_export`: mark the
    /// active declaration as exported while its lowering registers the
    /// binding, so `register_var_binding`/`register_lexical_binding` can
    /// publish it through `export_module_declaration`.
    pub(super) fn with_oxc_module_declaration_export<R>(
        &mut self,
        export: ModuleDeclarationExport,
        lower: impl FnOnce(&mut Self) -> Result<R, Error>,
    ) -> Result<R, Error> {
        if export == ModuleDeclarationExport::None
            || self.module_declaration_export != ModuleDeclarationExport::None
            || self.module_declaration_export_target.is_some()
        {
            return Err(Error::internal(
                "nested module export declaration marker is malformed",
            ));
        }
        self.module_declaration_export = export;
        self.module_declaration_export_target = Some((
            self.current_function,
            self.current_ir().context.current_scope,
        ));
        let result = lower(self);
        self.module_declaration_export = ModuleDeclarationExport::None;
        self.module_declaration_export_target = None;
        result
    }

    pub(super) fn module_ir_mut(&mut self) -> Result<&mut IrModule, Error> {
        self.module
            .as_mut()
            .ok_or_else(|| Error::internal("module parser has no module record"))
    }
}

pub(super) fn resolve_module_exports(tree: &mut FunctionTree) -> Result<(), Error> {
    let Some(module) = tree.module.as_mut() else {
        return Ok(());
    };
    let binding_names = module
        .bindings
        .iter()
        .enumerate()
        .map(|(index, binding)| (binding.name, ModuleBindingId(index)))
        .collect::<FxHashMap<_, _>>();
    for export in &mut module.local_exports {
        let binding = binding_names
            .get(&export.local_name)
            .copied()
            .ok_or_else(|| {
                Error::syntax(
                    format!(
                        "exported variable '{}' does not exist",
                        tree.names.name(export.local_name)
                    ),
                    export.span,
                )
            })?;
        export.binding = Some(binding);
    }
    Ok(())
}

pub fn finish_module(
    function: Box<UnlinkedFunction>,
    has_top_level_await: bool,
    module: IrModule,
) -> Result<UnlinkedModule, Error> {
    let IrModule {
        bindings,
        declaration_order,
        requested_modules,
        imports,
        local_exports,
        mut exports,
        star_exports,
    } = module;
    let mut published_declaration_order = Vec::with_capacity(declaration_order.len());
    let mut link_initializers = Vec::new();
    let mut import_collisions = Vec::new();
    for binding_id in declaration_order {
        let binding = bindings
            .get(binding_id.0)
            .ok_or_else(|| Error::internal("module declaration order is out of bounds"))?;
        let declaration = binding.declaration.ok_or_else(|| {
            Error::internal("module declaration order referenced an import-only binding")
        })?;
        let closure_index = binding
            .closure_index
            .ok_or_else(|| Error::internal("module declaration closure was not seeded"))?;
        published_declaration_order.push(closure_index);
        let value = match declaration {
            ModuleDeclarationOrigin::Var if binding.import.is_none() => {
                Some(ModuleLinkInitializerValue::Undefined)
            }
            ModuleDeclarationOrigin::Function {
                constant,
                inferred_name,
            } => Some(ModuleLinkInitializerValue::Function {
                constant,
                inferred_name,
            }),
            ModuleDeclarationOrigin::Var | ModuleDeclarationOrigin::Lexical { .. } => None,
        };
        if let Some(value) = value {
            link_initializers.push(ModuleLinkInitializer {
                closure_index,
                value,
            });
        }
        if binding.import.is_some() {
            let declaration = match declaration {
                ModuleDeclarationOrigin::Var => ModuleImportCollisionDeclaration::Var,
                ModuleDeclarationOrigin::Lexical { .. } => {
                    ModuleImportCollisionDeclaration::Lexical
                }
                ModuleDeclarationOrigin::Function { .. } => {
                    ModuleImportCollisionDeclaration::Function
                }
            };
            import_collisions.push(ModuleImportCollision {
                closure_index,
                declaration,
            });
        }
    }
    let imports = imports
        .into_iter()
        .map(|import| {
            let closure_index = bindings
                .get(import.binding.0)
                .and_then(|binding| binding.closure_index)
                .ok_or_else(|| Error::internal("module import closure was not seeded"))?;
            Ok(ModuleImport {
                request: import.request,
                import_name: import.import_name,
                closure_index,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    for export in local_exports {
        let binding = export
            .binding
            .ok_or_else(|| Error::internal("local module export was not resolved"))?;
        let closure_index = bindings
            .get(binding.0)
            .and_then(|binding| binding.closure_index)
            .ok_or_else(|| Error::internal("local module export binding closure was not seeded"))?;
        exports.push(ModuleExport {
            export_name: export.export_name,
            target: ModuleExportTarget::Local { closure_index },
        });
    }
    Ok(UnlinkedModule::new(
        *function,
        has_top_level_await,
        UnlinkedModuleTables {
            declaration_order: published_declaration_order,
            link_initializers,
            import_collisions,
            requested_modules,
            imports,
            exports,
            star_exports,
        },
    ))
}

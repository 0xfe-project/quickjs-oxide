//! Static ECMAScript module parsing and root-binding lowering (OXC-only stub).

use crate::engine::api::error::Error;
use crate::engine::code::function::UnlinkedFunction;
use crate::engine::code::module::{UnlinkedModule, ModuleExport, ModuleExportTarget, ModuleImport, ModuleImportName, ModuleRequest, ModuleStarExport};
use crate::engine::compiler::model::ir::function::FunctionTree;
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::lexer::Span;
use crate::engine::value::JsString;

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
struct IrModuleImport {
    request: crate::engine::code::module::ModuleRequestIndex,
    import_name: ModuleImportName,
    binding: ModuleBindingId,
}

#[derive(Debug, Default)]
pub(super) struct IrModule {
    pub(super) bindings: Vec<IrModuleBinding>,
    pub(super) declaration_order: Vec<ModuleBindingId>,
    requested_modules: Vec<ModuleRequest>,
    imports: Vec<IrModuleImport>,
    local_exports: Vec<IrModuleLocalExport>,
    exports: Vec<ModuleExport>,
    star_exports: Vec<ModuleStarExport>,
}

impl IrModule {
    pub(super) fn new() -> Self {
        Self::default()
    }
    
    pub(super) fn binding(&self, id: ModuleBindingId) -> Result<&IrModuleBinding, Error> {
        self.bindings.get(id.0).ok_or_else(|| Error::internal("module binding ID out of bounds"))
    }
    
    pub(super) fn binding_id(&self, name: NameId) -> Option<ModuleBindingId> {
        self.bindings.iter().position(|binding| binding.name == name).map(ModuleBindingId)
    }
}

pub fn finish_module(
    function: Box<UnlinkedFunction>,
    _has_top_level_await: bool,
    _module: IrModule,
) -> Result<UnlinkedModule, Error> {
    // OXC frontend: modules not yet fully implemented
    // Return empty module with just the function
    use crate::engine::code::module::UnlinkedModuleTables;
    Ok(UnlinkedModule::new(
        *function,
        _has_top_level_await,
        UnlinkedModuleTables {
            declaration_order: Vec::new(),
            link_initializers: Vec::new(),
            import_collisions: Vec::new(),
            requested_modules: Vec::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            star_exports: Vec::new(),
        },
    ))
}

pub(super) fn resolve_module_exports(_f: &mut FunctionTree, _m: &IrModule) -> Result<(), Error> {
    // OXC frontend: modules not yet implemented
    Ok(())
}

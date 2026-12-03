//! Private field operation resolution (OXC-only stub).

use crate::engine::api::error::Error;
use crate::engine::compiler::model::ir::function::FunctionTree;

use crate::engine::compiler::model::ir::IrOp;

pub(super) fn resolve_private_field_operation(_f: &mut FunctionTree) -> Result<IrOp, Error> {
    // OXC frontend: private fields not yet implemented
    Err(Error::internal("private fields not supported with OXC frontend"))
}

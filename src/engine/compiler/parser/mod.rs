//! Source parsing and construction-only function state.

pub(super) mod builder;
pub(in crate::engine::compiler) mod lookahead;
pub(super) mod context;
pub(super) mod diagnostics;
pub(super) mod entry;
mod oxc;
mod scopes;

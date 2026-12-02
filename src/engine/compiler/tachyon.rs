//! OXC diagnostic conversion. Stack IR lowering lives in parser::oxc.

use crate::engine::api::error::Error;
use crate::source::{SourceLocation, SourceSpan};

pub(super) fn diagnostic_error(diagnostic: tachyon_frontend::Diagnostic) -> Error {
    let start = SourceLocation::new(
        diagnostic.span.map_or(0, |span| span.start as usize),
        diagnostic.line as u32,
        diagnostic.column as u32,
    );
    let end = SourceLocation::new(
        diagnostic
            .span
            .map_or(start.byte_offset, |span| span.end as usize),
        diagnostic.line as u32,
        diagnostic.column as u32,
    );
    Error::syntax(diagnostic.message, SourceSpan::new(start, end))
}

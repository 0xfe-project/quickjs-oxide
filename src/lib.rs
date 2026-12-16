//! Tachyon JavaScript runtime and embedding API.
//!
//! The front end compiles source to stack bytecode, the
//! register lowering turns it into `tachyon-core`'s register bytecode, and the
//! embedding API runs it on the core.

/// Interpreter implementation; embedders use [`engine::api`].
///
/// Old root API aliases are deliberately unavailable:
/// ```compile_fail
/// use tachyon::Runtime;
/// ```
/// Internal engine modules are not embedding interfaces:
/// ```compile_fail
/// use tachyon::engine::compiler::CompileOptions;
/// ```
pub mod engine;
pub mod source;

/// The version of this tachyon engine crate.
pub const TACHYON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The exact upstream release whose observable behavior is the compatibility
/// baseline for this crate.
pub const REFERENCE_VERSION: &str = "2026-06-04";

//! Tachyon AOT: minimal structured Rust AOT IR, OXC + `TachyonMetadata` lowering,
//! target-independent safepoint `RootStack` liveness analysis, and target-agnostic
//! `AotBackend` trait.

pub mod backend;
pub mod ir;
pub mod lower;
pub mod module;
pub mod rooting;

pub use backend::{AotBackend, CompileError, TextDumpBackend, compile_with_backend};
pub use ir::{
    AbiSymbolId, BinOp, ConstLit, ConvertOp, Effects, Expr, ExprKind, FX, FuncId, LabelId,
    LocalId, PropKey, SafepointId, ShapeDescId, Stmt, StmtKind, StringId, SwitchCase, UnOp,
    ValType,
};
pub use lower::{lower_program, lower_source};
pub use module::{
    AbiSymbol, AotFunction, AotModule, FallbackReason, FunctionLowering, LocalDecl,
    SafepointRootPlan, ShapeDescriptor, UpvalueDecl, ValidationError,
};
pub use tachyon_frontend::{ParseGoal, SourceKind, TypedArrayKind};

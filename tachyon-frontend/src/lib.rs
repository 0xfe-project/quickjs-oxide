//! Independent OXC input for Tachyon.
//!
//! JavaScript keeps its exact source bytes when it enters quickjs-oxide's
//! existing Stack IR builder. This is required for source-text observability
//! and exact QuickJS diagnostics. TypeScript and JSX are transformed to plain
//! JavaScript first. No second statement/expression IR is introduced.

mod metadata;

use oxc::allocator::Allocator;
use oxc::codegen::{Codegen, CodegenOptions, CommentOptions};
use oxc::parser::{ParseOptions, Parser};
use oxc::semantic::SemanticBuilder;
use oxc::span::{GetSpan, SourceType};
use oxc::transformer::{JsxOptions, JsxRuntime, TransformOptions, Transformer, TypeScriptOptions};
use std::path::Path;

pub use metadata::{BindingMetadata, NodeId, NodeMetadata, SourceSpan, TachyonMetadata};
pub use oxc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceKind {
    JavaScript,
    TypeScript,
    Jsx,
    Tsx,
}

impl SourceKind {
    #[must_use]
    pub fn from_filename(filename: &str) -> Self {
        let path = filename.split(['?', '#']).next().unwrap_or(filename);
        match path.rsplit('.').next().unwrap_or_default() {
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "jsx" => Self::Jsx,
            _ => Self::JavaScript,
        }
    }

    fn source_type(self, module: bool) -> SourceType {
        let kind = match self {
            Self::JavaScript if module => SourceType::mjs(),
            Self::JavaScript => SourceType::cjs(),
            Self::TypeScript if module => SourceType::ts().with_module(true),
            Self::TypeScript => SourceType::ts().with_script(true),
            Self::Jsx => SourceType::jsx(),
            Self::Tsx => SourceType::tsx(),
        };
        if matches!(self, Self::Jsx | Self::Tsx) && module {
            kind.with_module(true)
        } else {
            kind
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseGoal {
    Script,
    Module,
    Eval,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    pub filename: String,
    pub message: String,
    pub span: Option<SourceSpan>,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}:{}:{}: {}",
            self.filename, self.line, self.column, self.message
        )
    }
}

impl std::error::Error for Diagnostic {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoweredSource {
    /// Exact input for JS, transformed plain JS for TS/JSX/TSX.
    pub code: String,
    pub metadata: TachyonMetadata,
    pub transformed: bool,
}

/// Borrow the transformed OXC AST while its allocator and Semantic results are alive.
/// The engine uses this boundary to emit Stack IR directly from OXC nodes.
pub fn with_ast<T>(
    filename: &str,
    source: &str,
    kind: SourceKind,
    goal: ParseGoal,
    visitor: impl FnOnce(&oxc::ast::ast::Program<'_>, TachyonMetadata) -> T,
) -> Result<T, Diagnostic> {
    let allocator = Allocator::default();
    let parsed = Parser::new(
        &allocator,
        source,
        kind.source_type(goal == ParseGoal::Module),
    )
    .with_options(ParseOptions {
        parse_regular_expression: false,
        allow_return_outside_function: goal != ParseGoal::Module,
        ..ParseOptions::default()
    })
    .parse();
    if let Some(error) = parsed.errors.first() {
        return Err(diagnostic(filename, source, error));
    }
    if parsed.panicked {
        return Err(Diagnostic {
            filename: filename.to_owned(),
            message: "the OXC parser gave up without a diagnostic".to_owned(),
            span: None,
            line: 1,
            column: 1,
        });
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program).semantic;
    let metadata = collect_metadata(&program, &semantic);
    if kind != SourceKind::JavaScript {
        let scoping = semantic.into_scoping();
        let options = TransformOptions {
            jsx: JsxOptions {
                runtime: JsxRuntime::Classic,
                development: false,
                pragma: Some("h".to_owned()),
                pragma_frag: Some("Fragment".to_owned()),
                ..JsxOptions::default()
            },
            typescript: TypeScriptOptions {
                only_remove_type_imports: true,
                ..TypeScriptOptions::default()
            },
            ..TransformOptions::default()
        };
        let transformed = Transformer::new(&allocator, Path::new(filename), &options)
            .build_with_scoping(scoping, &mut program);
        if let Some(error) = transformed.errors.first() {
            return Err(diagnostic(filename, source, error));
        }
    }
    Ok(visitor(&program, metadata))
}

/// Parse, build Semantic information and produce input for the existing Stack IR builder.
///
/// OXC diagnostics remain owned values with no allocator lifetime. The engine's
/// compatibility adapter may choose to let its QuickJS-compatible parser issue
/// the final JS diagnostic, but standalone users receive the OXC diagnostic here.
pub fn lower(
    filename: &str,
    source: &str,
    kind: SourceKind,
    goal: ParseGoal,
) -> Result<LoweredSource, Diagnostic> {
    let allocator = Allocator::default();
    let parsed = Parser::new(
        &allocator,
        source,
        kind.source_type(goal == ParseGoal::Module),
    )
    .with_options(ParseOptions {
        parse_regular_expression: false,
        allow_return_outside_function: goal != ParseGoal::Module,
        ..ParseOptions::default()
    })
    .parse();
    if let Some(error) = parsed.errors.first() {
        return Err(diagnostic(filename, source, error));
    }
    if parsed.panicked {
        return Err(Diagnostic {
            filename: filename.to_owned(),
            message: "the OXC parser gave up without a diagnostic".to_owned(),
            span: None,
            line: 1,
            column: 1,
        });
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program).semantic;
    let mut metadata = collect_metadata(&program, &semantic);
    metadata
        .validate(source.len())
        .map_err(|message| Diagnostic {
            filename: filename.to_owned(),
            message,
            span: None,
            line: 1,
            column: 1,
        })?;

    if kind == SourceKind::JavaScript {
        return Ok(LoweredSource {
            code: source.to_owned(),
            metadata,
            transformed: false,
        });
    }

    metadata.transformed = true;
    let scoping = semantic.into_scoping();
    let options = TransformOptions {
        jsx: JsxOptions {
            runtime: JsxRuntime::Classic,
            development: false,
            pragma: Some("h".to_owned()),
            pragma_frag: Some("Fragment".to_owned()),
            ..JsxOptions::default()
        },
        typescript: TypeScriptOptions {
            only_remove_type_imports: true,
            ..TypeScriptOptions::default()
        },
        ..TransformOptions::default()
    };
    let transformed = Transformer::new(&allocator, Path::new(filename), &options)
        .build_with_scoping(scoping, &mut program);
    if let Some(error) = transformed.errors.first() {
        return Err(diagnostic(filename, source, error));
    }
    let code = Codegen::new()
        .with_options(CodegenOptions {
            single_quote: false,
            minify: false,
            comments: CommentOptions::disabled(),
            source_map_path: None,
            indent_char: oxc::codegen::IndentChar::Space,
            indent_width: 2,
            initial_indent: 0,
        })
        .build(&program)
        .code;
    Ok(LoweredSource {
        code,
        metadata,
        transformed: true,
    })
}

fn diagnostic(filename: &str, source: &str, error: &oxc::diagnostics::OxcDiagnostic) -> Diagnostic {
    let span = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|label| SourceSpan {
            start: label.offset() as u32,
            end: (label.offset() + label.len()) as u32,
        });
    let (line, column) = position(source, span.map_or(0, |span| span.start as usize));
    Diagnostic {
        filename: filename.to_owned(),
        message: error.message.to_string(),
        span,
        line,
        column,
    }
}

fn position(source: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(source.len());
    let (mut line, mut column) = (1, 1);
    for (at, character) in source.char_indices() {
        if at >= offset {
            break;
        }
        if character == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn collect_metadata(
    _program: &oxc::ast::ast::Program<'_>,
    semantic: &oxc::semantic::Semantic<'_>,
) -> TachyonMetadata {
    let nodes = semantic
        .nodes()
        .iter()
        .map(|node| {
            let span = node.span();
            NodeMetadata {
                id: NodeId(node.id().index() as u32),
                kind: ast_kind_name(node.kind()),
                span: SourceSpan {
                    start: span.start,
                    end: span.end,
                },
                scope_id: Some(node.scope_id().index() as u32),
            }
        })
        .collect();
    let scoping = semantic.scoping();
    let bindings = scoping
        .symbol_ids()
        .map(|symbol| BindingMetadata {
            symbol_id: symbol.index() as u32,
            name: scoping.symbol_name(symbol).to_owned(),
            span: {
                let span = scoping.symbol_span(symbol);
                SourceSpan {
                    start: span.start,
                    end: span.end,
                }
            },
            scope_id: scoping.symbol_scope_id(symbol).index() as u32,
            declaration_node_id: scoping.symbol_declaration(symbol).index() as u32,
            mutated: scoping.symbol_is_mutated(symbol),
        })
        .collect();
    TachyonMetadata {
        nodes,
        bindings,
        instruction_nodes: Vec::new(),
        transformed: false,
    }
}

// Keep the sidecar independent of Debug formatting and OXC versions.
fn ast_kind_name(kind: oxc::ast::ast_kind::AstKind<'_>) -> &'static str {
    use oxc::ast::ast_kind::AstKind;
    match kind {
        AstKind::Program(_) => "Program",
        AstKind::IdentifierReference(_) => "IdentifierReference",
        AstKind::BindingIdentifier(_) => "BindingIdentifier",
        AstKind::Function(_) => "Function",
        AstKind::ArrowFunctionExpression(_) => "ArrowFunctionExpression",
        AstKind::VariableDeclaration(_) => "VariableDeclaration",
        AstKind::VariableDeclarator(_) => "VariableDeclarator",
        AstKind::ExpressionStatement(_) => "ExpressionStatement",
        AstKind::BlockStatement(_) => "BlockStatement",
        AstKind::ReturnStatement(_) => "ReturnStatement",
        AstKind::IfStatement(_) => "IfStatement",
        AstKind::CallExpression(_) => "CallExpression",
        AstKind::NumericLiteral(_) => "NumericLiteral",
        AstKind::StringLiteral(_) => "StringLiteral",
        AstKind::BooleanLiteral(_) => "BooleanLiteral",
        AstKind::NullLiteral(_) => "NullLiteral",
        AstKind::BigIntLiteral(_) => "BigIntLiteral",
        AstKind::RegExpLiteral(_) => "RegExpLiteral",
        AstKind::TemplateLiteral(_) => "TemplateLiteral",
        AstKind::BinaryExpression(_) => "BinaryExpression",
        AstKind::LogicalExpression(_) => "LogicalExpression",
        AstKind::UnaryExpression(_) => "UnaryExpression",
        AstKind::AssignmentExpression(_) => "AssignmentExpression",
        AstKind::ObjectExpression(_) => "ObjectExpression",
        AstKind::ArrayExpression(_) => "ArrayExpression",
        AstKind::Class(_) => "Class",
        AstKind::ImportDeclaration(_) => "ImportDeclaration",
        AstKind::ExportNamedDeclaration(_) => "ExportNamedDeclaration",
        AstKind::ExportDefaultDeclaration(_) => "ExportDefaultDeclaration",
        AstKind::ExportAllDeclaration(_) => "ExportAllDeclaration",
        _ => "Other",
    }
}

/// wasm32 smoke entry: it exercises Parser, Semantic, metadata and TS lowering.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tachyon_frontend_wasm_probe() -> u32 {
    lower(
        "probe.ts",
        "const answer: number = 40 + 2;",
        SourceKind::TypeScript,
        ParseGoal::Script,
    )
    .map_or(0, |output| output.metadata.nodes.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_preserves_exact_source_and_collects_bindings() {
        let source = "function f( x ){const y=x+1;return y}\n";
        let output = lower(
            "fixture.js",
            source,
            SourceKind::JavaScript,
            ParseGoal::Script,
        )
        .unwrap();
        assert_eq!(output.code, source);
        assert!(!output.transformed);
        assert!(
            output
                .metadata
                .bindings
                .iter()
                .any(|binding| binding.name == "f")
        );
        assert!(
            output
                .metadata
                .bindings
                .iter()
                .any(|binding| binding.name == "y")
        );
        output.metadata.validate(source.len()).unwrap();
    }

    #[test]
    fn typescript_erases_types_but_keeps_runtime_values() {
        let output = lower(
            "fixture.ts",
            "interface Gone { x: number }\nexport const n: number = 42;",
            SourceKind::TypeScript,
            ParseGoal::Module,
        )
        .unwrap();
        assert!(output.transformed);
        assert!(!output.code.contains("interface"));
        assert!(!output.code.contains(": number"));
        assert!(output.code.contains("42"));
    }

    #[test]
    fn jsx_and_tsx_use_the_explicit_classic_runtime() {
        for (filename, kind) in [("x.jsx", SourceKind::Jsx), ("x.tsx", SourceKind::Tsx)] {
            let source = if kind == SourceKind::Tsx {
                "const x: any = <div id=\"a\">text</div>;"
            } else {
                "const x = <div id=\"a\">text</div>;"
            };
            let output = lower(filename, source, kind, ParseGoal::Script).unwrap();
            assert!(output.code.contains("h("), "{}", output.code);
            assert!(!output.code.contains("<div"));
        }
    }

    #[test]
    fn diagnostics_have_stable_one_based_positions() {
        let error = lower(
            "bad.js",
            "const x = 1;\nlet = ;",
            SourceKind::JavaScript,
            ParseGoal::Script,
        )
        .unwrap_err();
        assert_eq!(error.filename, "bad.js");
        assert_eq!(error.line, 2);
        assert!(error.column >= 1);
        assert!(error.span.is_some());
    }

    #[test]
    fn wasm_probe_runs_on_the_native_host_too() {
        assert!(tachyon_frontend_wasm_probe() > 0);
    }
}

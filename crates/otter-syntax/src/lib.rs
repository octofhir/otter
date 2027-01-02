//! OXC-only frontend for the new Otter engine.
//!
//! All JavaScript and TypeScript parsing in the active engine goes through
//! OXC. This crate owns runtime parse goals and parse-once callbacks.
//! Diagnostic scanning and the asm.js translator also use OXC directly
//! with their own parse options.
//!
//! # Contents
//! - [`SourceKind`] — JavaScript / TypeScript / JSX flavor selector.
//! - [`detect_source_kind`] — decide kind from file extension.
//! - [`with_program`] — parse once and consume the AST inside a callback.
//! - [`with_function_eval_program`] parses eval with a lexical new.target.
//! - [`with_file_program`] — parser-owned module detection and optional timing.
//! - [`module_literal_text`] / [`module_attribute_type`] — checked host module text.
//! - [`SyntaxError`] — concrete error returned when OXC reports
//!   parser diagnostics.
//!
//! # Invariants
//! - Only parser recovery for sloppy call assignment targets and escaped
//!   `let` labels rewrites script text. Direct eval uses its original text.
//! - All `Span` values returned through this crate point into the
//!   source string the callback's `Program` was parsed from.
//!
//! # See also
//! - [Frontend and compilation](../../../docs/book/src/engine/frontend.md)

mod diagnostic;
mod dynamic_function;
pub use dynamic_function::with_dynamic_function_program;
mod module_text;
pub use module_text::{module_attribute_type, module_literal_text};

use std::path::Path;
use std::time::{Duration, Instant};

mod parser_arena;
mod retained_program;

pub use retained_program::ProgramStorage;

use oxc_ast::ast::Program;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use parser_arena::ParserArena;
use serde::{Deserialize, Serialize};

pub use diagnostic::{SyntaxDiagnostic, SyntaxError};

/// Source-language flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    /// JavaScript: `.js`, `.mjs`, `.cjs`.
    #[serde(rename = "javascript")]
    JavaScript,
    /// JavaScript with JSX syntax enabled: `.jsx`.
    #[serde(rename = "jsx")]
    JavaScriptJsx,
    /// TypeScript: `.ts`, `.mts`, `.cts`.
    #[serde(rename = "typescript")]
    TypeScript,
    /// TypeScript with JSX syntax enabled: `.tsx`.
    #[serde(rename = "tsx")]
    TypeScriptJsx,
}

/// Parse goal — ECMA-262 §16.1 Script vs §16.2 Module.
///
/// The goal changes early-error rules at parse time: `await` is a
/// plain identifier in script code, `import` / `export` declarations
/// are script syntax errors, and modules are implicitly strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceGoal {
    /// §16.1 Script grammar.
    Script,
    /// §16.2 Module grammar.
    Module,
}

impl SourceKind {
    /// Translate to OXC's `SourceType` with the Module goal.
    #[must_use]
    pub fn to_oxc(self) -> SourceType {
        self.to_oxc_with_goal(SourceGoal::Module)
    }

    /// Translate to OXC's `SourceType` under an explicit parse goal.
    #[must_use]
    pub fn to_oxc_with_goal(self, goal: SourceGoal) -> SourceType {
        let base = match goal {
            SourceGoal::Script => SourceType::default().with_script(true),
            SourceGoal::Module => SourceType::default().with_module(true),
        };
        match self {
            SourceKind::JavaScript => base,
            SourceKind::JavaScriptJsx => base.with_jsx(true),
            SourceKind::TypeScript => base.with_typescript(true),
            SourceKind::TypeScriptJsx => base.with_typescript(true).with_jsx(true),
        }
    }

    /// `true` when this source kind enables TypeScript syntax.
    #[must_use]
    pub fn is_typescript(self) -> bool {
        matches!(self, SourceKind::TypeScript | SourceKind::TypeScriptJsx)
    }
}

/// Decide source kind from a file path's extension.
///
/// Returns `None` if the extension is not one of the supported
/// foundation extensions.
#[must_use]
pub fn detect_source_kind(path: &Path) -> Option<SourceKind> {
    let ext = path.extension()?.to_str()?;
    Some(match ext {
        "js" | "mjs" | "cjs" => SourceKind::JavaScript,
        "jsx" => SourceKind::JavaScriptJsx,
        "ts" | "mts" | "cts" => SourceKind::TypeScript,
        "tsx" => SourceKind::TypeScriptJsx,
        _ => return None,
    })
}

/// The source kind of a file to run or `require`: by extension, and
/// JavaScript for a file with none, as Node treats the extensionless scripts
/// packages ship as their binaries.
#[must_use]
pub fn detect_file_source_kind(path: &Path) -> Option<SourceKind> {
    if path.extension().is_none() {
        return Some(SourceKind::JavaScript);
    }
    detect_source_kind(path)
}

/// Decide source kind from an HTTP `Content-Type` header value.
///
/// Remote modules (http/https) carry no meaningful path extension, so the
/// server-declared media type is authoritative — mirroring Deno's
/// `MediaType::from_content_type`. Parameters (`; charset=…`) are stripped and
/// the bare MIME is matched case-insensitively. Returns `None` for a media type
/// this engine does not classify (the caller falls back to the URL extension,
/// then to a default).
///
/// JSON is intentionally not mapped here: JSON modules take a separate
/// `export default (<text>)` wrapping path, not one of the four script
/// [`SourceKind`]s.
#[must_use]
pub fn source_kind_from_content_type(content_type: &str) -> Option<SourceKind> {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    Some(match mime.as_str() {
        "application/typescript"
        | "text/typescript"
        | "application/x-typescript"
        | "video/vnd.dlna.mpeg-tts"
        | "video/mp2t" => SourceKind::TypeScript,
        "application/javascript"
        | "text/javascript"
        | "application/ecmascript"
        | "text/ecmascript"
        | "application/x-javascript"
        | "application/node" => SourceKind::JavaScript,
        "text/jsx" | "text/jscript" => SourceKind::JavaScriptJsx,
        "text/tsx" => SourceKind::TypeScriptJsx,
        _ => return None,
    })
}

/// Decide the source kind of a remote module from its response
/// `Content-Type` and its (possibly post-redirect) URL.
///
/// Precedence follows Deno: the declared media type wins; a generic or absent
/// type falls back to the URL's path extension; anything still unknown defaults
/// to JavaScript, since a bare CDN specifier such as `https://esm.sh/hono` is
/// overwhelmingly ECMAScript.
#[must_use]
pub fn remote_source_kind(content_type: Option<&str>, url: &str) -> SourceKind {
    if let Some(ct) = content_type
        && let Some(kind) = source_kind_from_content_type(ct)
    {
        return kind;
    }
    // Fall back to the extension of the URL path (ignoring any query/fragment).
    let path = url.split(['?', '#']).next().unwrap_or(url);
    detect_source_kind(Path::new(path)).unwrap_or(SourceKind::JavaScript)
}

/// Parse `source` once and pass the AST to `f`.
///
/// Use this on compile and analysis paths that need to inspect AST state. The
/// callback form borrows the caller's source directly and keeps the OXC
/// allocator alive for the exact lifetime of the borrowed [`Program`] without
/// exposing a reparse-capable wrapper or cloning the source text.
///
/// # Errors
/// Returns a [`SyntaxError`] when OXC reports parse diagnostics.
pub fn with_program<R>(
    source: &str,
    kind: SourceKind,
    f: impl for<'a> FnOnce(&'a Program<'a>) -> R,
) -> Result<R, SyntaxError> {
    with_program_goal(source, kind, SourceGoal::Module, f)
}

/// Parse a file and pass OXC's module-syntax decision with its AST.
/// Static import/export and `import.meta` select ESM. Dynamic import alone
/// does not. The caller still owns extension and package policy.
///
/// If requested, time parsing up to the callback. Otherwise no clock is read.
///
/// # Errors
/// Returns a [`SyntaxError`] when OXC reports diagnostics.
pub fn with_file_program<R>(
    source: &str,
    kind: SourceKind,
    timed: bool,
    lower: impl for<'a> FnOnce(&'a Program<'a>, bool) -> R,
) -> Result<(R, Duration), SyntaxError> {
    parse_program(source, kind, kind.to_oxc(), None, timed, lower)
}

/// Parse `source` once under an explicit [`SourceGoal`] and pass the
/// AST to `f`.
///
/// Script-goal compilation entry points (classic scripts, `eval` /
/// `new Function` bodies per §19.2.1.1) use this so script-only
/// grammar — `await` as an identifier, `import` / `export` as syntax
/// errors — is enforced at parse time. Module pipelines keep
/// [`with_program`].
///
/// # Errors
/// Returns a [`SyntaxError`] when OXC reports parse diagnostics.
pub fn with_program_goal<R>(
    source: &str,
    kind: SourceKind,
    goal: SourceGoal,
    f: impl for<'a> FnOnce(&'a Program<'a>) -> R,
) -> Result<R, SyntaxError> {
    parse_program(
        source,
        kind,
        kind.to_oxc_with_goal(goal),
        None,
        false,
        |program, _| f(program),
    )
    .map(|(result, _)| result)
}

/// Parse direct eval with a caller-provided `new.target`. OXC exposes the
/// Script grammar with NewTarget enabled through its CommonJS context.
/// That context also permits Return. The compiler's unit-level early-error
/// pass must reject it outside functions. No wrapper changes the spans.
///
/// # Errors
/// Returns the parser diagnostics for invalid source.
pub fn with_function_eval_program<R>(
    source: &str,
    kind: SourceKind,
    f: impl for<'a> FnOnce(&'a Program<'a>) -> R,
) -> Result<R, SyntaxError> {
    let ty = kind
        .to_oxc_with_goal(SourceGoal::Script)
        .with_commonjs(true);
    parse_program(source, kind, ty, None, false, |program, _| f(program)).map(|(result, _)| result)
}

fn parse_once<'a>(
    allocator: &'a oxc_allocator::Allocator,
    source: &'a str,
    ty: SourceType,
) -> oxc_parser::ParserReturn<'a> {
    Parser::new(allocator, source, ty)
        .with_options(ParseOptions {
            parse_regular_expression: true,
            ..Default::default()
        })
        .parse()
}

fn parse_program<R>(
    source: &str,
    kind: SourceKind,
    ty: SourceType,
    mut parameters_end: Option<usize>,
    timed: bool,
    lower: impl for<'a> FnOnce(&'a Program<'a>, bool) -> R,
) -> Result<(R, Duration), SyntaxError> {
    let started = timed.then(Instant::now);
    let mut patched: Option<String> = None;
    let mut attempts = 0usize;
    loop {
        let src = patched.as_deref().unwrap_or(source);
        let allocator = ParserArena::acquire();
        let ret = parse_once(&allocator, src, ty);
        if ret.diagnostics.is_empty() {
            let elapsed = started.map_or(Duration::ZERO, |start| start.elapsed());
            if let Some(end) = parameters_end {
                dynamic_function::check_delimiters(&ret.program, end)?;
            }
            return Ok((
                lower(&ret.program, ret.module_record.has_module_syntax),
                elapsed,
            ));
        }
        // §13.15.1 web-compat host exemption — a sloppy Script-goal
        // CallExpression assignment target is a RUNTIME ReferenceError,
        // but OXC reports it as a fatal parse error with no AST. Retry
        // with the call target rewritten to a member store on the
        // synthetic property; the compiler lowers that member to
        // "evaluate the call, then throw ReferenceError" (and back to
        // the early SyntaxError in strict code). One site per retry —
        // the parser stops at the first fatal error.
        // §14.13.1 — `let` is a legal LabelIdentifier in sloppy code, but
        // OXC commits to a `let` declaration on the unescaped keyword and
        // reports a fatal parse error with no AST. Retry with the keyword
        // written as an escape, which OXC parses as the label it is.
        if !ty.is_module()
            && attempts < MAX_PARSE_PATCHES
            && let Some((next, edited)) = patch_call_assignment_target(src, kind, &ret.diagnostics)
                .or_else(|| patch_let_label(src, &ret.diagnostics))
        {
            if let Some(end) = &mut parameters_end {
                if edited.end <= *end {
                    // Both compatibility rewrites expand the matched token range.
                    *end += next.len() - src.len();
                } else if edited.start < *end {
                    return Err(dynamic_function::delimiter_error());
                }
            }
            patched = Some(next);
            attempts += 1;
            continue;
        }
        return Err(SyntaxError::from_oxc(&ret.diagnostics));
    }
}

/// Synthetic member name the web-compat retry writes over a sloppy
/// CallExpression assignment target. `otter-compiler` recognizes it in
/// every assignment-target position and lowers "evaluate the call, then
/// throw ReferenceError" (strict code keeps the early SyntaxError).
pub const INVALID_ASSIGNMENT_TARGET_PROPERTY: &str = "__otter_invalid_assignment_target__";

/// Retry bound for the parse-patch rules — each fatal parse reveals at
/// most one further patchable site.
const MAX_PARSE_PATCHES: usize = 32;

/// When the first fatal diagnostic is OXC's invalid-assignment error and
/// its span is a plain CallExpression (§13.15.1 web-compat shape — not an
/// optional chain, not a primary expression), return the source with that
/// span rewritten to `(<call>).__otter_invalid_assignment_target__`.
fn patch_call_assignment_target(
    source: &str,
    kind: SourceKind,
    diagnostics: &[oxc_diagnostics::OxcDiagnostic],
) -> Option<(String, std::ops::Range<usize>)> {
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.to_string() == "Cannot assign to this expression")?;
    let label = diagnostic.labels.as_slice().first()?;
    let start = label.offset() as usize;
    let end = start.checked_add(label.len() as usize)?;
    let target = source.get(start..end)?;
    if !snippet_is_plain_call(target, kind) {
        return None;
    }
    // §13.15.1 — the web-compat exemption covers plain and compound
    // assignment, updates, and for-in/of heads, but NOT logical
    // assignment: `f() &&= v` stays an early SyntaxError.
    if next_operator_is_logical_assignment(&source[end..]) {
        return None;
    }
    let mut next = String::with_capacity(source.len() + target.len() + 48);
    next.push_str(&source[..start]);
    next.push('(');
    next.push_str(target);
    next.push_str(").");
    next.push_str(INVALID_ASSIGNMENT_TARGET_PROPERTY);
    next.push_str(&source[end..]);
    Some((next, start..end))
}

/// `true` when the source following an assignment target begins —
/// after whitespace and comments — with a logical-assignment operator
/// (`&&=`, `||=`, `??=`), which the §13.15.1 web-compat exemption does
/// not cover. A token-level peek, not a parse: only trivia is skipped.
fn next_operator_is_logical_assignment(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0B | 0x0C => i += 1,
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => match rest[i + 2..].find("*/") {
                Some(close) => i += 2 + close + 2,
                None => return false,
            },
            // The diagnostic span excludes wrapping parentheses:
            // `(f()) &&= 1` reports only `f()`. Closing parens are
            // part of the same target, so step over them.
            b')' => i += 1,
            _ => break,
        }
    }
    let tail = &rest[i.min(rest.len())..];
    tail.starts_with("&&=") || tail.starts_with("||=") || tail.starts_with("??=")
}

/// The escaped spelling of `let`. A LabelIdentifier compares by its
/// cooked name, so this labels — and is broken out of — exactly as the
/// keyword spelling does.
const ESCAPED_LET: &str = "l\\u0065t";

/// When the first fatal diagnostic sits on a sloppy `let` used as a label,
/// return the source with that keyword rewritten to [`ESCAPED_LET`].
///
/// OXC dispatches an unescaped statement-leading `let` into declaration
/// parsing, where a following `:` is a fatal error; the escaped spelling
/// takes the identifier path and yields the LabeledStatement the grammar
/// calls for. Strict code still rejects the label — `otter-compiler`'s
/// early-error pass tests the cooked name, so both spellings throw there.
fn patch_let_label(
    source: &str,
    diagnostics: &[oxc_diagnostics::OxcDiagnostic],
) -> Option<(String, std::ops::Range<usize>)> {
    let label = diagnostics.first()?.labels.as_slice().first()?;
    let (start, end) = let_label_keyword_span(source, label.offset() as usize)?;
    let mut next = String::with_capacity(source.len() + ESCAPED_LET.len());
    next.push_str(source.get(..start)?);
    next.push_str(ESCAPED_LET);
    next.push_str(source.get(end..)?);
    Some((next, start..end))
}

/// The byte span of the `let` keyword of a `let:` label when `offset` —
/// where OXC reported the fatal error — lands on either the keyword or
/// the colon that follows it.
fn let_label_keyword_span(source: &str, offset: usize) -> Option<(usize, usize)> {
    let rest = source.get(offset..)?;
    if rest.starts_with("let") && rest[3..].trim_start().starts_with(':') {
        return keyword_is_freestanding(source, offset).then_some((offset, offset + 3));
    }
    if !rest.starts_with(':') {
        return None;
    }
    let head = source.get(..offset)?.trim_end();
    let end = head.len();
    let start = end.checked_sub(3)?;
    if head.get(start..) != Some("let") {
        return None;
    }
    keyword_is_freestanding(source, start).then_some((start, end))
}

/// `true` when the character before `start` cannot continue an identifier,
/// so the `let` at `start` is a whole token rather than the tail of one.
fn keyword_is_freestanding(source: &str, start: usize) -> bool {
    source[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '\\'))
}

/// `true` when `snippet` parses on its own as exactly one expression
/// statement whose expression — modulo parentheses — is a plain (non-
/// optional-chain) CallExpression.
fn snippet_is_plain_call(snippet: &str, kind: SourceKind) -> bool {
    let allocator = ParserArena::acquire();
    let parser = Parser::new(
        &allocator,
        snippet,
        kind.to_oxc_with_goal(SourceGoal::Script),
    )
    .with_options(ParseOptions {
        parse_regular_expression: true,
        ..Default::default()
    });
    let ret = parser.parse();
    if !ret.diagnostics.is_empty() || ret.program.body.len() != 1 {
        return false;
    }
    let oxc_ast::ast::Statement::ExpressionStatement(stmt) = &ret.program.body[0] else {
        return false;
    };
    let mut expr = &stmt.expression;
    while let oxc_ast::ast::Expression::ParenthesizedExpression(paren) = expr {
        expr = &paren.expression;
    }
    matches!(expr, oxc_ast::ast::Expression::CallExpression(call) if !call.optional)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn let_is_a_label_in_sloppy_script_code() {
        let labeled = with_program_goal(
            "let: while (false) break let;",
            SourceKind::JavaScript,
            SourceGoal::Script,
            |program| {
                matches!(
                    program.body.first(),
                    Some(oxc_ast::ast::Statement::LabeledStatement(stmt))
                        if stmt.label.name == "let"
                )
            },
        );
        assert!(labeled.expect("sloppy `let` label parses"));
    }

    #[test]
    fn let_declarations_are_untouched_by_the_label_patch() {
        let declaration = with_program_goal(
            "let x = 1;",
            SourceKind::JavaScript,
            SourceGoal::Script,
            |program| {
                matches!(
                    program.body.first(),
                    Some(oxc_ast::ast::Statement::VariableDeclaration(_))
                )
            },
        );
        assert!(declaration.expect("`let` declaration parses"));
        assert!(
            with_program_goal(
                "let 1 = 2;",
                SourceKind::JavaScript,
                SourceGoal::Script,
                |_| ()
            )
            .is_err()
        );
    }

    #[test]
    fn detects_typescript_extension() {
        assert_eq!(
            detect_source_kind(Path::new("x.ts")),
            Some(SourceKind::TypeScript)
        );
        assert_eq!(
            detect_source_kind(Path::new("x.tsx")),
            Some(SourceKind::TypeScriptJsx)
        );
        assert_eq!(
            detect_source_kind(Path::new("x.js")),
            Some(SourceKind::JavaScript)
        );
        assert_eq!(
            detect_source_kind(Path::new("x.jsx")),
            Some(SourceKind::JavaScriptJsx)
        );
        assert_eq!(detect_source_kind(Path::new("x.foo")), None);
        assert_eq!(detect_file_source_kind(Path::new("x.foo")), None);
        assert_eq!(
            detect_file_source_kind(Path::new("bin/tsc")),
            Some(SourceKind::JavaScript)
        );
    }

    #[test]
    fn content_type_maps_media_types() {
        assert_eq!(
            source_kind_from_content_type("application/javascript"),
            Some(SourceKind::JavaScript)
        );
        // Parameters are stripped and matching is case-insensitive.
        assert_eq!(
            source_kind_from_content_type("text/JavaScript; charset=utf-8"),
            Some(SourceKind::JavaScript)
        );
        assert_eq!(
            source_kind_from_content_type("application/typescript"),
            Some(SourceKind::TypeScript)
        );
        assert_eq!(
            source_kind_from_content_type("text/tsx"),
            Some(SourceKind::TypeScriptJsx)
        );
        assert_eq!(
            source_kind_from_content_type("text/jsx"),
            Some(SourceKind::JavaScriptJsx)
        );
        assert_eq!(source_kind_from_content_type("text/html"), None);
    }

    #[test]
    fn remote_kind_prefers_content_type_then_extension_then_default() {
        // Content-Type wins over an extensionless URL.
        assert_eq!(
            remote_source_kind(Some("application/typescript"), "https://esm.sh/hono@4"),
            SourceKind::TypeScript
        );
        // Unknown/absent Content-Type falls back to the URL extension.
        assert_eq!(
            remote_source_kind(Some("text/plain"), "https://x/a.tsx?v=1"),
            SourceKind::TypeScriptJsx
        );
        assert_eq!(
            remote_source_kind(None, "https://x/a.mjs"),
            SourceKind::JavaScript
        );
        // Bare extensionless CDN specifier defaults to JavaScript.
        assert_eq!(
            remote_source_kind(None, "https://esm.sh/hono@4"),
            SourceKind::JavaScript
        );
    }

    #[test]
    fn with_program_parses_empty_typescript() {
        let is_empty = with_program("", SourceKind::TypeScript, |program| {
            program.body.is_empty()
        })
        .unwrap();
        assert!(is_empty);
    }

    #[test]
    fn file_goal_uses_parser_syntax_including_nested_import_meta() {
        for (source, expected) in [
            ("/* hi */ import { x } from './y.ts';", true),
            ("export function f() {}", true),
            ("function url() { return import.meta.url }", true),
            ("function load() { return import('./y.ts') }", false),
        ] {
            let ((count, module), _) =
                with_file_program(source, SourceKind::TypeScript, true, |program, module| {
                    (program.body.len(), module)
                })
                .unwrap();
            assert_eq!((count, module), (1, expected), "{source}");
        }
    }

    #[test]
    fn with_program_parses_undefined_literal_typescript() {
        let len = with_program("undefined;", SourceKind::TypeScript, |program| {
            program.body.len()
        })
        .unwrap();
        assert_eq!(len, 1);
    }

    #[test]
    fn with_program_parses_jsx_and_tsx_sources() {
        assert!(with_program("const x = <div />;", SourceKind::JavaScriptJsx, |_| ()).is_ok());
        assert!(
            with_program(
                "const x: JSX.Element = <div />;",
                SourceKind::TypeScriptJsx,
                |_| ()
            )
            .is_ok()
        );
    }

    #[test]
    fn with_program_parses_once_for_callback_consumers() {
        let source = String::from("undefined;");
        let len = with_program(source.as_str(), SourceKind::TypeScript, |program| {
            program.body.len()
        })
        .unwrap();
        assert_eq!(len, 1);
    }

    #[test]
    fn with_program_rejects_garbage() {
        let err = with_program("@@@@", SourceKind::TypeScript, |_| ()).unwrap_err();
        assert!(!err.messages.is_empty());
    }
}

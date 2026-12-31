//! ES-module lowering state and host-provided resolution metadata.
//!
//! # Contents
//! - import binding records
//! - module state maps
//! - module builder storage
//! - constant-pool interning ([`ModuleBuilder::intern_constant`])
//! - module source-kind helpers
//!
//! # Invariants
//! - Host-provided resolved imports are trusted by lowering; static attribute
//!   keys are validated before AST requests become `(specifier, attr_type)`.
//! - A string first seen as a value acquires a name slot in place if a later
//!   operand needs that spelling. Its index and content hash stay stable.
//! - The constant pool is append-only. Interning returns the lowest index whose
//!   entry equals the candidate, exactly as a scan of the pool would; the
//!   content index only shortens the search.
//!
//! # See also
//! - `entry` for module compilation

use crate::*;

/// What a module asks its host for: the raw specifier text plus the
/// `type` import attribute that decides how the target is read. Both
/// halves are the key — `import a from "./x" with { type: "xml" }` and
/// `import b from "./x"` in one module are two requests resolving to
/// two targets, so nothing downstream may key on the specifier alone.
///
/// <https://tc39.es/proposal-import-attributes/>
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImportRequest {
    /// Raw specifier text from the declaration (`"./other.ts"`).
    pub specifier: String,
    /// `type` attribute of the `with { … }` clause, when present.
    pub attr_type: Option<String>,
}

impl ImportRequest {
    /// A request carrying a `type` attribute.
    #[must_use]
    pub fn new(specifier: impl Into<String>, attr_type: Option<String>) -> Self {
        Self {
            specifier: specifier.into(),
            attr_type,
        }
    }

    /// A request with no import attributes — the ordinary case.
    #[must_use]
    pub fn plain(specifier: impl Into<String>) -> Self {
        Self::new(specifier, None)
    }
}

/// Module-mode state attached to a [`FunctionContext`] when the
/// function is the top-level `<module-init>` of an ES-module
/// fragment.
#[derive(Debug, Default)]
pub(crate) struct ModuleState {
    /// Local definitions visible under one or more export names. Only
    /// the linker needs the aliases, even for writes inside lazy bodies.
    pub(crate) exported_names: HashSet<String>,
    /// Host targets used while emitting top-level star re-exports.
    pub(crate) pre_resolved_imports: std::collections::HashMap<ImportRequest, String>,
}

/// Pre-resolved import / export information passed by the host
/// (typically the runtime's module-graph driver) into
/// [`compile_module_program`]. The compiler trusts the host for
/// resolution; it lowers identifier references against the
/// resolved structure.
#[derive(Debug, Clone, Default)]
pub struct ModuleHostInfo {
    /// Canonical URL of this module (e.g.,
    /// `"file:///abs/path/to/main.ts"`).
    pub module_url: String,
    /// Request → target URL pairs — every request the module makes
    /// in a static `import` or literal-string `import("./x")` must be
    /// present.
    pub resolved_imports: std::collections::HashMap<ImportRequest, String>,
}

/// Module-level mutable state shared across nested function
/// compilations. Threaded as `Rc<RefCell<ModuleBuilder>>` so the
/// `<main>` context and any nested function context can intern
/// constants into the same pool and register their `Function`
/// records into the same table without contorting the borrow
/// checker.
#[derive(Debug, Default)]
pub(crate) struct ModuleBuilder {
    pub(crate) functions: Vec<Function>,
    pub(crate) constants: Vec<Constant>,
    /// Position translation when a lazy body was parsed inside a wrapper.
    pub(crate) span_shift: Option<crate::lazy::Shift>,
    /// Content hash → index of the first pool entry with that hash.
    constant_index: rustc_hash::FxHashMap<u64, u32>,
    /// Scratch for comparing decoded spellings against the constant pool.
    string_units: Vec<u16>,
    /// Instruction and span buffers a finished function left empty, for
    /// the next function to emit into: a function's buffers grow while it
    /// compiles and are copied out exactly when it finishes.
    spare_buffers: Vec<(
        otter_bytecode::FunctionCodeBuilder,
        Vec<otter_bytecode::SpanEntry>,
    )>,
    /// §13.2.8.4 — tagged-template sites, one per Parse Node.
    pub(crate) template_sites: Vec<otter_bytecode::TemplateSite>,
}

impl ModuleBuilder {
    /// Reserve the final table position before compiling any nested bodies.
    pub(crate) fn push_function(&mut self, mut function: Function) -> u32 {
        let id = u32::try_from(self.functions.len()).expect("function table exceeds u32");
        function.id = id;
        self.functions.push(function);
        id
    }

    /// Index of `constant` in the pool, appending it when no equal entry
    /// exists. Equal entries resolve to the lowest index.
    pub(crate) fn intern_constant(&mut self, constant: Constant) -> u32 {
        let hash = constant_hash(&constant);
        match self.constant_index.get(&hash) {
            Some(&index) if self.constants[index as usize] == constant => return index,
            // A 64-bit hash collision with different content: the pool scan
            // stays the authority.
            Some(_) => {
                if let Some(index) = self.constants.iter().position(|c| *c == constant) {
                    return index as u32;
                }
            }
            None => {}
        }
        self.push_hashed_constant(constant, hash)
    }

    /// [`Self::intern_constant`] of the string constant `value`, which
    /// allocates only when `value` is not in the pool yet.
    pub(crate) fn intern_str_constant(&mut self, value: &str) -> u32 {
        self.intern_units(value.encode_utf16(), true)
    }

    pub(crate) fn intern_string_literal(&mut self, value: oxc_str::JSStr<'_>) -> u32 {
        if let Some(text) = value.as_str() {
            self.intern_units(text.encode_utf16(), false)
        } else {
            self.intern_units(value.encode_utf16(), false)
        }
    }

    fn intern_units(&mut self, units: impl Iterator<Item = u16>, as_name: bool) -> u32 {
        self.string_units.clear();
        self.string_units.extend(units);
        let hash = string_hash(&self.string_units);
        if let Some(index) = self.find_string(hash, &self.string_units) {
            let entry = &mut self.constants[index as usize];
            if as_name && let Constant::StringLiteral { utf16 } = entry {
                *entry = Constant::String {
                    utf16: std::mem::take(utf16),
                };
            }
            return index;
        }
        let utf16 = self.string_units.iter().copied().collect();
        let constant = if as_name {
            Constant::String { utf16 }
        } else {
            Constant::StringLiteral { utf16 }
        };
        self.push_hashed_constant(constant, hash)
    }

    /// Folded array strings already own their code units.
    pub(crate) fn intern_literal_units(&mut self, utf16: Vec<u16>) -> u32 {
        let hash = string_hash(&utf16);
        self.find_string(hash, &utf16).unwrap_or_else(|| {
            self.push_hashed_constant(
                Constant::StringLiteral {
                    utf16: utf16.into(),
                },
                hash,
            )
        })
    }

    fn find_string(&self, hash: u64, units: &[u16]) -> Option<u32> {
        let matches = |entry: &Constant| {
            matches!(entry,
            Constant::String { utf16 } | Constant::StringLiteral { utf16 } if utf16.as_slice() == units)
        };
        self.constant_index.get(&hash).and_then(|&index| {
            if matches(&self.constants[index as usize]) {
                Some(index)
            } else {
                self.constants
                    .iter()
                    .position(matches)
                    .map(|index| index as u32)
            }
        })
    }

    /// Empty instruction and span buffers for a function to emit into.
    pub(crate) fn code_buffers(
        &mut self,
    ) -> (
        otter_bytecode::FunctionCodeBuilder,
        Vec<otter_bytecode::SpanEntry>,
    ) {
        self.spare_buffers.pop().unwrap_or_default()
    }

    /// Keep a finished function's emptied buffers for the next one.
    pub(crate) fn recycle_code_buffers(
        &mut self,
        code: otter_bytecode::FunctionCodeBuilder,
        mut spans: Vec<otter_bytecode::SpanEntry>,
    ) {
        spans.clear();
        self.spare_buffers.push((code, spans));
    }

    /// Append `constant` without deduplication and return its index.
    pub(crate) fn push_constant(&mut self, constant: Constant) -> u32 {
        let hash = constant_hash(&constant);
        self.push_hashed_constant(constant, hash)
    }

    fn push_hashed_constant(&mut self, constant: Constant, hash: u64) -> u32 {
        let index = u32::try_from(self.constants.len()).expect("constant pool exceeds u32");
        self.constant_index.entry(hash).or_insert(index);
        self.constants.push(constant);
        index
    }
}

/// [`constant_hash`] of a string constant holding `units`.
fn string_hash(units: &[u16]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = rustc_hash::FxHasher::default();
    std::mem::discriminant(&Constant::String {
        utf16: Default::default(),
    })
    .hash(&mut hasher);
    units.hash(&mut hasher);
    hasher.finish()
}

fn constant_hash(constant: &Constant) -> u64 {
    use std::hash::{Hash, Hasher};
    if let Constant::String { utf16 } | Constant::StringLiteral { utf16 } = constant {
        return string_hash(utf16);
    }
    let mut hasher = rustc_hash::FxHasher::default();
    std::mem::discriminant(constant).hash(&mut hasher);
    match constant {
        Constant::String { .. } | Constant::StringLiteral { .. } => unreachable!("hashed above"),
        Constant::Number { bits } => bits.hash(&mut hasher),
        Constant::FunctionId { index } => index.hash(&mut hasher),
        Constant::BigInt { decimal } => decimal.hash(&mut hasher),
        Constant::RegExp {
            pattern_utf16,
            flags,
        } => {
            pattern_utf16.hash(&mut hasher);
            flags.hash(&mut hasher);
        }
        Constant::ArrayBoilerplate { elements } => elements.hash(&mut hasher),
    }
    hasher.finish()
}

/// The import binding `name` names in the enclosing module, if any.
pub(crate) fn find_module_import_binding<'a>(
    cx: &Compiler<'a>,
    name: &str,
) -> Option<&'a ImportBinding> {
    // An import binding lives in the module environment, the outermost
    // scope a module's code sees: any declaration of the same name between
    // here and there — a parameter, a `let`, a nested function's `var` —
    // shadows it (§9.1.2.1 GetIdentifierReference). Minified modules reuse
    // one-letter names for both all the time.
    // Most names are not imports: look the name up in the import table
    // first, and only then prove no nearer declaration shadows it.
    let binding = cx.environment?.import(name)?;
    if cx.resolve_name(name).is_some() {
        return None;
    }
    Some(binding)
}

pub(crate) fn bytecode_source_kind(kind: SyntaxSourceKind) -> BytecodeSourceKind {
    if kind.is_typescript() {
        BytecodeSourceKind::TypeScript
    } else {
        BytecodeSourceKind::JavaScript
    }
}

/// Stringify an OXC `ModuleExportName` (used by named-export
/// specifiers). The three variants are:
/// - `IdentifierName` (`export { a }`),
/// - `IdentifierReference` (`export { a as b }`'s `a`),
/// - `StringLiteral` (`export { "a" as b }`).
pub(crate) fn module_export_name_to_str(name: &oxc_ast::ast::ModuleExportName<'_>) -> String {
    match name {
        oxc_ast::ast::ModuleExportName::IdentifierName(id) => id.name.as_str().to_string(),
        oxc_ast::ast::ModuleExportName::IdentifierReference(id) => id.name.as_str().to_string(),
        oxc_ast::ast::ModuleExportName::StringLiteral(lit) => lit
            .value
            .as_str()
            .expect("OXC rejects ill-formed module export names")
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_entry_points_validate_attributes_before_erasing_keys() {
        let host = ModuleHostInfo {
            module_url: "file:///main.js".to_string(),
            resolved_imports: [
                (ImportRequest::plain("./dep"), "file:///dep.js".to_string()),
                (
                    ImportRequest::new("./dep", Some("json".to_string())),
                    "file:///dep.json".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        };
        for clause in [
            "",
            " with {}",
            " with { type: 'json' }",
            " with { 't\\u0079pe': 'json' }",
            " with { extra: 'x' }",
            " with { type: 'json', extra: 'x' }",
            " with { extra: 'x', type: 'json' }",
        ] {
            let source = format!("import value from './dep'{clause}; export default value;");
            otter_syntax::with_program(&source, SyntaxSourceKind::JavaScript, |program| {
                let result = analyze_module(program)
                    .map_err(CompileError::from)
                    .and_then(|analysis| {
                        compile_module_program(
                            program,
                            SyntaxSourceKind::JavaScript,
                            analysis,
                            host.clone(),
                            CompileOptions::default(),
                        )
                    });
                if let Some(start) = source.find("extra") {
                    let CompileError::Syntax { diagnostics, .. } = result.unwrap_err() else {
                        panic!("expected static attribute SyntaxError");
                    };
                    assert!(
                        diagnostics
                            .iter()
                            .any(|d| d.message.contains("unsupported import attribute")
                                && d.range == Some((start as u32, (start + "extra".len()) as u32)))
                    );
                } else {
                    result.unwrap();
                }
            })
            .unwrap();
        }
    }
}

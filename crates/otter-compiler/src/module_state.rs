//! ES-module lowering state and host-provided resolution metadata.
//!
//! # Contents
//! - import binding records
//! - module state maps
//! - Single-owner function, constant and template tables for one compilation unit.
//! - Constant interning and definition ranges in the original source.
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

/// The compiler owns these tables for the entire unit. Function frames
/// borrow the builder only to take and return reusable emission buffers.
#[derive(Debug, Default)]
pub(crate) struct ModuleBuilder<'unit> {
    source: &'unit str,
    function_url: &'unit str,
    linked_source: bool,
    needs_snapshot: bool,
    pub(crate) has_lazy: bool,
    pub(crate) functions: Vec<Function>,
    pub(crate) constants: Vec<Constant>,
    /// Position translation when a lazy body was parsed inside a wrapper.
    pub(crate) span_shift: Option<crate::lazy::Shift>,
    /// First pool index of each distinct value. Keys borrow the pool.
    constant_index: hashbrown::HashTable<u32>,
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
    template_sites: Vec<Vec<otter_bytecode::TemplatePart>>,
}

impl<'unit> ModuleBuilder<'unit> {
    pub(crate) fn new(
        source: &'unit str,
        function_url: &'unit str,
        linked_source: bool,
        span_shift: Option<crate::lazy::Shift>,
    ) -> Self {
        Self {
            source,
            function_url,
            linked_source,
            span_shift,
            ..Self::default()
        }
    }

    /// Freeze the unit once, dropping the interner and scratch buffers.
    pub(crate) fn finish(self, url: String, kind: SyntaxSourceKind) -> BytecodeModule {
        BytecodeModule {
            module: url,
            source_kind: bytecode_source_kind(kind),
            functions: self.functions,
            constants: self.constants,
            template_sites: self.template_sites,
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: self.needs_snapshot.then(|| self.source.to_owned().into()),
        }
    }

    /// Template identity belongs to the parse node, even for equal text.
    pub(crate) fn push_template(&mut self, parts: Vec<otter_bytecode::TemplatePart>) -> u32 {
        let index = u32::try_from(self.template_sites.len()).expect("template table exceeds u32");
        self.template_sites.push(parts);
        index
    }

    /// Append `values` as one contiguous run of string constants and return
    /// the index of the first.
    pub(crate) fn push_string_constant_run(&mut self, values: &[&str]) -> u32 {
        let first = u32::try_from(self.constants.len()).expect("constant pool exceeds u32");
        for value in values {
            let constant = Constant::String {
                utf16: value.encode_utf16().collect(),
            };
            // Object keys occupy consecutive operands even if a spelling
            // already exists. Ordinary references keep the first index.
            PoolKey::of(&constant).index(&mut self.constant_index, &self.constants);
            self.constants.push(constant);
        }
        first
    }

    pub(crate) fn intern_number_constant(&mut self, value: f64) -> u32 {
        self.intern_constant(Constant::Number {
            bits: value.to_bits(),
        })
    }

    /// Reserve the final table position before compiling any nested bodies.
    pub(crate) fn push_function(&mut self, mut function: Function) -> u32 {
        let id = u32::try_from(self.functions.len()).expect("function table exceeds u32");
        function.id = id;
        function.module_url = self.function_url.into();
        // All definition ranges arrive in parser coordinates. A lazy
        // wrapper is the only unit whose parser and source offsets differ.
        if let Some(shift) = self.span_shift {
            shift.function(&mut function);
        }
        function.source_text_range = function.source_text_range.filter(|&(start, end)| {
            start < end && self.source.get(start as usize..end as usize).is_some()
        });
        self.needs_snapshot |= !self.linked_source && function.source_text_range.is_some();
        if function.lazy.is_some() {
            self.has_lazy = true;
            // The placeholder has no receiver reads. Its only PC uses the
            // same translated location as the function record.
            function.ignores_this = true;
            let (mut code, spans) = self.code_buffers();
            code.push(Op::ReturnUndefined, &[]);
            function.code = code.take_code(None);
            self.recycle_code_buffers(code, spans);
            function.spans = otter_bytecode::SpanTable::new(&[SpanEntry {
                pc: 0,
                span: function.span,
            }]);
        }
        self.functions.push(function);
        id
    }

    pub(crate) fn intern_constant(&mut self, constant: Constant) -> u32 {
        let index = PoolKey::of(&constant).index(&mut self.constant_index, &self.constants);
        if index as usize == self.constants.len() {
            self.constants.push(constant);
        }
        index
    }

    pub(crate) fn intern_name(&mut self, value: &str) -> u32 {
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
        let index =
            PoolKey::Text(&self.string_units).index(&mut self.constant_index, &self.constants);
        if index as usize == self.constants.len() {
            let utf16 = self.string_units.iter().copied().collect();
            self.constants.push(if as_name {
                Constant::String { utf16 }
            } else {
                Constant::StringLiteral { utf16 }
            });
        } else if as_name {
            let entry = &mut self.constants[index as usize];
            if let Constant::StringLiteral { utf16 } = entry {
                *entry = Constant::String {
                    utf16: std::mem::take(utf16),
                };
            }
        }
        index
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
}

/// A text operand can acquire a property atom after its first use as a
/// value. Its interning key must stay the same across this promotion.
#[derive(PartialEq, Eq, Hash)]
enum PoolKey<'a> {
    Text(&'a [u16]),
    Value(&'a Constant),
}

impl<'a> PoolKey<'a> {
    fn of(constant: &'a Constant) -> Self {
        match constant {
            Constant::String { utf16 } | Constant::StringLiteral { utf16 } => Self::Text(utf16),
            _ => Self::Value(constant),
        }
    }

    fn hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        Hash::hash(self, &mut hasher);
        hasher.finish()
    }

    /// On a miss reserve the next slot. The caller fills it before any
    /// further lookup. Hash collisions compare only candidate entries.
    fn index(self, table: &mut hashbrown::HashTable<u32>, pool: &[Constant]) -> u32 {
        let next = u32::try_from(pool.len()).expect("constant pool exceeds u32");
        *table
            .entry(
                self.hash(),
                |&i| PoolKey::of(&pool[i as usize]) == self,
                |&i| PoolKey::of(&pool[i as usize]).hash(),
            )
            .or_insert(next)
            .get()
    }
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

fn bytecode_source_kind(kind: SyntaxSourceKind) -> BytecodeSourceKind {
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

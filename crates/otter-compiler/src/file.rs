//! Parse a file once and consume its syntax in the selected compilation.
//!
//! # Contents
//! - [with_file] keeps parser storage local to the compiler.
//! - [ParsedFile] binds script, import and module lowering to the input kind.
//!
//! # Invariants
//! The host supplies file policy and may inspect the syntax decision before
//! checking its cache. Only one lowering can consume the parse. Neither AST
//! nodes nor the allocator leave the callback.
//!
//! # See also
//! - [crate::ModuleAnalysis] supplies requests before module lowering.

use crate::{
    CompileError, CompileOptions, CompiledModule, ModuleAnalysis, Program, SyntaxError,
    SyntaxSourceKind,
};
use std::time::Duration;

/// A file in the compiler's current arena. Dropping it after a cache hit
/// requires no capture analysis or other lowering work.
pub struct ParsedFile<'a> {
    program: &'a Program<'a>,
    kind: SyntaxSourceKind,
    module_syntax: bool,
}

/// Inspect the syntax decision and optionally compile the file. The duration
/// covers parsing alone and is zero when timing is disabled.
///
/// # Errors
/// Returns the parser diagnostics before the host chooses a lowering.
pub fn with_file<R>(
    text: &str,
    kind: SyntaxSourceKind,
    timed: bool,
    consume: impl for<'a> FnOnce(ParsedFile<'a>) -> R,
) -> Result<(R, Duration), SyntaxError> {
    otter_syntax::with_file_program(text, kind, timed, |program, module_syntax| {
        consume(ParsedFile {
            program,
            kind,
            module_syntax,
        })
    })
}

impl<'a> ParsedFile<'a> {
    /// Static imports, exports and import.meta select the module grammar.
    #[must_use]
    pub fn has_module_syntax(&self) -> bool {
        self.module_syntax
    }

    /// Compile a classic script against its retained input.
    ///
    /// # Errors
    /// Returns the compiler diagnostic for unsupported script constructs.
    pub fn script(
        self,
        url: &str,
        options: CompileOptions,
    ) -> Result<CompiledModule, CompileError> {
        let code = crate::compile_script_program(self.program, self.kind, url, options)?;
        CompiledModule::from_bytecode(code)
    }

    /// Collect lexical facts and static requests in the same walk.
    ///
    /// # Errors
    /// Rejects invalid module items or request attributes.
    pub fn module(self) -> Result<ModuleAnalysis<'a, 'a>, SyntaxError> {
        crate::analyze_module(self.program, self.kind)
    }

    /// Publish the named and default exports of an imported CommonJS file.
    ///
    /// # Errors
    /// Returns a compile error if the initializer cannot be represented.
    pub fn commonjs_import(self, url: &str, path: &str) -> Result<CompiledModule, CompileError> {
        crate::commonjs::compile_import(self.program, self.kind, url, path)
    }
}

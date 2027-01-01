//! Exact classic-script text admission before bytecode publication.
//!
//! # Contents
//! - `Runtime::link_script` binds a verified script to its admitted text.
//! - `Runtime::script_registry` admits the script independently of the target realm.
//!
//! # Invariants
//! Every linked body carries its defining text; reusing a URL cannot change an
//! earlier body. Source leases precede publication. Line indexes are built on demand.
//! Compile-only operations do not retain a source registry. Existing nonempty
//! function URLs remain authoritative.
//!
//! # See also
//! - `crate::realm` for additional-realm classic scripts.
//! - `otter_vm::source_registry` for the sole immutable source owner.

use crate::{Runtime, SourceInput, error::OtterError, module_loader};
use otter_bytecode::VerifiedBytecodeModule;
use otter_vm::source_registry::SourceRegistry;

impl Runtime {
    pub(super) fn admit_script_text(
        &self,
        source: SourceInput,
        specifier: &str,
    ) -> Result<otter_resource::SharedSource, OtterError> {
        module_loader::admit_source(&self.config.resource_account, specifier, source.text)
            .map_err(module_loader::LoaderError::into_otter_error)
    }

    pub(super) fn script_registry(
        &self,
        module: &VerifiedBytecodeModule,
        text: otter_resource::SharedSource,
        specifier: &str,
    ) -> Result<SourceRegistry, OtterError> {
        Ok(SourceRegistry::for_script(
            module,
            specifier,
            text,
            0,
            false,
            &self.config.resource_account,
        )?)
    }

    pub(super) fn link_script(
        &mut self,
        module: VerifiedBytecodeModule,
        source: SourceInput,
        specifier: &str,
        metadata: &crate::CompiledModuleMetadata,
        kept: Option<crate::lazy_body_cache::KeptScript>,
    ) -> Result<otter_vm::ExecutionContext, OtterError> {
        let text = self.admit_script_text(source, specifier)?;
        let kept = kept.map(|script| (text.clone(), script));
        let sources = self.script_registry(&module, text, specifier)?;
        let context = self.interp.link_verified_module(module, sources)?;
        self.source_maps.record_compiled_metadata(metadata);
        if let Some((text, kept)) = kept {
            self.code_cache.keep(specifier, &text, kept);
        }
        Ok(context)
    }
}

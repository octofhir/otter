//! Exact classic-script text admission before bytecode publication.
//!
//! # Contents
//! - `Runtime::link_script` binds a verified script to its admitted text.
//! - `script_sources` builds the same registry for verified bootstrap bodies.
//!
//! # Invariants
//! Every linked body carries its defining text; reusing a URL cannot change an
//! earlier body. Source and line-index leases are admitted before publication.
//! Compile-only operations do not retain a source registry. Existing nonempty
//! function URLs remain authoritative.
//!
//! # See also
//! - `crate::realm` for additional-realm classic scripts.
//! - `otter_vm::source_registry` for the sole immutable source owner.

use crate::{Runtime, SourceInput, error::OtterError, module_loader};
use otter_bytecode::VerifiedBytecodeModule;
use otter_vm::source_registry::SourceRegistry;
use std::collections::BTreeMap;

pub(crate) fn script_sources(
    module: &VerifiedBytecodeModule,
    text: otter_resource::SharedSource,
    specifier: &str,
    account: &otter_resource::ResourceAccount,
) -> Result<SourceRegistry, OtterError> {
    let module = module.module();
    if module.module.is_empty() || module.module == specifier {
        return SourceRegistry::with_prologue(specifier.to_owned(), text, 0, account)
            .map_err(OtterError::from);
    }
    let mut sources = BTreeMap::new();
    sources.insert(specifier.to_owned(), text.clone());
    sources.insert(module.module.clone(), text);
    SourceRegistry::new(sources, account).map_err(OtterError::from)
}

impl Runtime {
    pub(super) fn link_script(
        &mut self,
        module: VerifiedBytecodeModule,
        source: SourceInput,
        specifier: &str,
    ) -> Result<otter_vm::ExecutionContext, OtterError> {
        let account = &self.config.resource_account;
        let text = module_loader::admit_source(account, specifier, source.text)
            .map_err(module_loader::LoaderError::into_otter_error)?;
        let sources = script_sources(&module, text, specifier, account)?;
        Ok(self.interp.link_verified_module(module, sources)?)
    }
}

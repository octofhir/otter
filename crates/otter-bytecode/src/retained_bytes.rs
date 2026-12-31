//! Retained capacity of bytecode tables and shared instruction bodies.
//!
//! # Contents
//! - [ModuleBytes] separates the table lease from independently leased words.
//! - [BytecodeModule::retained_bytes] measures compiler output before admission.
//!
//! # Invariants
//! Count each physical wordcode owner once, after any detach on admission.
//! Table capacities include unused slots. Totals saturate without subtraction.
//!
//! # See also
//! - [crate::VerifiedBytecodeModule::admit_wordcode]
//! - [crate::FunctionCode::admit_storage]

use crate::{
    BoilerplateElement, BytecodeModule, ClassHintSite, Constant, ExceptionHandler, Function,
    ImportBinding, LazyEnvironment, ModuleInit, ModuleRequests, ModuleResolution, ScopeDescriptor,
    SlotDescriptor, TemplateSite, text_heap_bytes,
};
use rustc_hash::FxHashSet;

/// Physical bytes retained by one module, excluding the inline module record.
pub struct ModuleBytes {
    /// Module tables, function metadata and any allocated verifier slots.
    pub metadata: u64,
    /// Shared bodies with their own physical leases.
    pub wordcode: u64,
}

impl ModuleBytes {
    pub(crate) fn tables(module: &BytecodeModule) -> Self {
        Self {
            metadata: module.table_bytes(),
            wordcode: 0,
        }
    }

    pub(crate) fn record(&mut self, function: &Function, owners: &mut FxHashSet<usize>) {
        self.metadata = self.metadata.saturating_add(function.metadata_bytes());
        if owners.insert(function.code.storage_identity()) {
            self.wordcode = self.wordcode.saturating_add(function.code.retained_bytes());
        }
    }
}

impl ScopeDescriptor {
    /// Heap bytes this descriptor retains beyond its own record.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.slots.iter().fold(
            (self.slots.capacity() as u64)
                .saturating_mul(std::mem::size_of::<SlotDescriptor>() as u64),
            |total, slot| total.saturating_add(text_heap_bytes(&slot.name)),
        )
    }
}

impl BytecodeModule {
    /// Heap bytes this module retains for its owner's lifetime: every
    /// function body, the constant pool, the shared source snapshot, and the
    /// linker tables, including unused Vec/String capacity and exception handlers.
    /// Excludes `size_of::<Self>()`, which the owning
    /// allocation accounts for. Saturating, so a saturated total still
    /// exceeds any real budget and fails admission closed.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        let mut bytes = ModuleBytes::tables(self);
        let mut owners = FxHashSet::default();
        for function in &self.functions {
            bytes.record(function, &mut owners);
        }
        bytes.metadata.saturating_add(bytes.wordcode)
    }

    fn table_bytes(&self) -> u64 {
        let mut total = self.module.capacity() as u64;
        total = total.saturating_add(
            (self.template_sites.capacity() as u64)
                .saturating_mul(std::mem::size_of::<TemplateSite>() as u64),
        );
        for site in &self.template_sites {
            total = total
                .saturating_add(
                    (site.cooked.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<Option<Vec<u16>>>() as u64),
                )
                .saturating_add(
                    (site.raw.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<String>() as u64),
                );
            for cooked in site.cooked.iter().flatten() {
                total = total.saturating_add((cooked.capacity() as u64).saturating_mul(2));
            }
            for raw in &site.raw {
                total = total.saturating_add(raw.capacity() as u64);
            }
        }
        total = total.saturating_add(
            (self.functions.capacity() as u64)
                .saturating_mul(std::mem::size_of::<Function>() as u64),
        );
        if let Some(std::borrow::Cow::Owned(source)) = &self.function_source {
            total = total.saturating_add(source.capacity() as u64);
        }
        total = total.saturating_add(
            (self.constants.capacity() as u64)
                .saturating_mul(std::mem::size_of::<Constant>() as u64),
        );
        for constant in &self.constants {
            total = total.saturating_add(constant.retained_bytes());
        }
        total = total.saturating_add(
            (self.module_resolutions.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ModuleRequests>() as u64),
        );
        for group in &self.module_resolutions {
            total = total
                .saturating_add(group.referrer.capacity() as u64)
                .saturating_add(
                    (group.edges.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<ModuleResolution>() as u64),
                );
            for edge in &group.edges {
                total = total
                    .saturating_add(edge.specifier.capacity() as u64)
                    .saturating_add(
                        edge.attr_type
                            .as_ref()
                            .map_or(0, |attr| attr.capacity() as u64),
                    )
                    .saturating_add(edge.target.capacity() as u64);
            }
        }
        total = total.saturating_add(
            (self.module_inits.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ModuleInit>() as u64),
        );
        for init in &self.module_inits {
            total = total.saturating_add(init.url.capacity() as u64);
        }
        total = total.saturating_add(
            (self.lazy_environments.capacity() as u64)
                .saturating_mul(std::mem::size_of::<LazyEnvironment>() as u64),
        );
        for env in &self.lazy_environments {
            total = total
                .saturating_add(env.module_url.capacity() as u64)
                .saturating_add(
                    (env.imports.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<(String, ImportBinding)>() as u64),
                )
                .saturating_add(
                    (env.script_lexicals.capacity() as u64)
                        .saturating_mul(std::mem::size_of::<String>() as u64),
                );
            for (local, binding) in &env.imports {
                total = total.saturating_add(local.capacity() as u64);
                let target = match binding {
                    ImportBinding::Named { target, name } => {
                        total = total.saturating_add(name.capacity() as u64);
                        target
                    }
                    ImportBinding::Namespace { target, .. } => target,
                };
                total = total.saturating_add(target.capacity() as u64);
            }
            for name in &env.script_lexicals {
                total = total.saturating_add(name.capacity() as u64);
            }
        }
        total
    }
}

impl Function {
    /// Heap bytes this compiled function retains: name, wordcode body, span
    /// table, exception handlers, scope descriptors, mapped-arguments table,
    /// and annotation-hint tables, including retained Vec/String capacity. Excludes `size_of::<Self>()`, which the owning function table
    /// accounts for.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.metadata_bytes()
            .saturating_add(self.code.retained_bytes())
    }

    fn metadata_bytes(&self) -> u64 {
        let mut total =
            text_heap_bytes(&self.name).saturating_add(text_heap_bytes(&self.module_url));
        total = total.saturating_add(
            (self.scopes.capacity() as u64)
                .saturating_mul(std::mem::size_of::<ScopeDescriptor>() as u64),
        );
        for scope in &self.scopes {
            total = total.saturating_add(scope.retained_bytes());
        }
        total
            .saturating_add(
                (self.handlers.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<ExceptionHandler>() as u64),
            )
            .saturating_add(self.spans.retained_bytes())
            .saturating_add(
                (self.number_hint_sites.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<u32>() as u64),
            )
            .saturating_add(
                (self.class_hint_sites.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<ClassHintSite>() as u64),
            )
    }
}

impl Constant {
    /// Heap bytes this constant retains beyond its pool slot.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        match self {
            Self::String { utf16 } | Self::StringLiteral { utf16 } => {
                if utf16.spilled() {
                    (utf16.capacity() as u64).saturating_mul(std::mem::size_of::<u16>() as u64)
                } else {
                    0
                }
            }
            Self::Number { .. } | Self::FunctionId { .. } => 0,
            Self::BigInt { decimal } => decimal.capacity() as u64,
            Self::RegExp {
                pattern_utf16,
                flags,
            } => ((pattern_utf16.capacity() as u64)
                .saturating_mul(std::mem::size_of::<u16>() as u64))
            .saturating_add(flags.capacity() as u64),
            Self::ArrayBoilerplate { elements } => elements.iter().fold(
                (elements.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<BoilerplateElement>() as u64),
                |total, element| match element {
                    BoilerplateElement::String { utf16 } => total.saturating_add(
                        (utf16.capacity() as u64).saturating_mul(std::mem::size_of::<u16>() as u64),
                    ),
                    _ => total,
                },
            ),
        }
    }
}

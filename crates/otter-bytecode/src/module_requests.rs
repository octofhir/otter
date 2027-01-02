//! Source-local module requests shared by lowering, linking and execution.
//!
//! # Contents
//! - [ModuleRequests] maps local bindings to ordered dependency edges.
//! - [BytecodeModule::requests_for] selects the source after linking.
//!
//! # Invariants
//! - Binding and re-export indices stay local when a fragment moves.
//! - Unlinked fragments carry no target URLs. After linking every static
//!   request has a target, while dynamic preloads remain optional.
//! - Static dependencies precede dynamic preloads. Local names are sorted
//!   independently of observable dependency order.
//!
//! # See also
//! - [crate::verifier] admits request groups before execution.

use crate::BytecodeModule;
use serde::{Deserialize, Serialize};

/// One local import. The index is local to the containing [`ModuleRequests`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImportBinding {
    /// Local binding name, used for binary search during lowering.
    pub local: String,
    /// Edge that supplies the target URL and the evaluation phase.
    pub request: u32,
    /// Exported name, including the empty string. None denotes a namespace.
    pub name: Option<String>,
}

/// Requests of one source, moved as a unit from its fragment into the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleRequests {
    /// Canonical URL shared by all requests in this list.
    pub referrer: String,
    /// Source order is observable during module evaluation.
    pub edges: Vec<ModuleResolution>,
    /// Static bindings in strictly increasing local-name order.
    pub bindings: Vec<ImportBinding>,
}

impl ModuleRequests {
    /// Source-local binding before lexical shadowing is considered.
    #[must_use]
    pub fn binding(&self, local: &str) -> Option<&ImportBinding> {
        let index = self
            .bindings
            .binary_search_by(|binding| binding.local.as_str().cmp(local))
            .ok()?;
        Some(&self.bindings[index])
    }

    /// The compiler needs only the phase and source-local request index.
    /// A deferred binding is always a namespace.
    #[must_use]
    pub fn binding_request(&self, binding: &ImportBinding) -> Option<&ModuleResolution> {
        let edge = self.edges.get(binding.request as usize)?;
        match edge.kind {
            ModuleRequestKind::Eager => Some(edge),
            ModuleRequestKind::Deferred if binding.name.is_none() => Some(edge),
            _ => None,
        }
    }

    /// Validate the layout before a decoded fragment is admitted.
    /// Dynamic preloads are a suffix, never dependencies of static bindings.
    pub(crate) fn valid_layout(&self, fragment: bool) -> bool {
        let mut dynamic = false;
        for edge in &self.edges {
            if fragment && edge.target.is_some() {
                return false;
            }
            if edge.kind == ModuleRequestKind::Dynamic {
                dynamic = true;
            } else if dynamic || (!fragment && edge.target.is_none()) {
                return false;
            }
        }
        let mut last = None;
        for binding in &self.bindings {
            if last.is_some_and(|name: &str| name >= binding.local.as_str())
                || self.binding_request(binding).is_none()
            {
                return false;
            }
            last = Some(binding.local.as_str());
        }
        true
    }

    /// Resolve a complete dynamic request in a linked source.
    #[must_use]
    pub fn target_for(&self, specifier: &str, attr_type: Option<&str>) -> Option<&str> {
        self.edges
            .iter()
            .find(|edge| {
                edge.specifier.as_ref() == specifier && edge.attr_type.as_deref() == attr_type
            })
            .and_then(|edge| edge.target.as_deref())
    }
}

/// How a resolved request participates in graph evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleRequestKind {
    /// An ordinary static import or re-export.
    Eager,
    /// A static deferred namespace. Its async dependencies still run eagerly.
    Deferred,
    /// A literal dynamic import preloaded for lookup only.
    Dynamic,
}

/// One target within its referrer's request list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleResolution {
    /// Raw specifier text from the import statement
    /// (`"./other.ts"`).
    pub specifier: std::sync::Arc<str>,
    /// `type` import attribute of the request, when it carries one:
    /// `import … with { type: "xml" }`. Part of the edge's key, not
    /// decoration — one specifier imported under two types in one
    /// module is two requests with two targets.
    #[serde(default)]
    pub attr_type: Option<String>,
    /// Empty in an unlinked fragment. Only dynamic literals may stay unresolved after linking.
    pub target: Option<String>,
    /// Static evaluation phase or dynamic preload.
    pub kind: ModuleRequestKind,
}

impl ModuleResolution {
    /// Static dependency and whether it is deferred. Dynamic preloads do not
    /// participate in instantiation or evaluation of the importer.
    #[must_use]
    pub fn static_target(&self) -> Option<(&str, bool)> {
        match self.kind {
            ModuleRequestKind::Dynamic => None,
            kind => Some((self.target.as_deref()?, kind == ModuleRequestKind::Deferred)),
        }
    }
}

impl BytecodeModule {
    /// A relocation is always relative to one unlinked source. Neither
    /// another fragment's table nor an unresolved preload may supply it.
    pub(crate) fn static_request(&self, index: u32) -> Option<&ModuleResolution> {
        let [group] = self.module_resolutions.as_slice() else {
            return None;
        };
        (group.referrer == self.module).then_some(())?;
        group
            .edges
            .get(index as usize)
            .filter(|edge| edge.kind != ModuleRequestKind::Dynamic)
    }

    /// Position of a source's requests in this immutable linked module.
    /// Request groups are sorted by URL independently of initializer order.
    #[must_use]
    pub fn request_index(&self, referrer: &str) -> Option<usize> {
        self.module_resolutions
            .binary_search_by(|group| group.referrer.as_str().cmp(referrer))
            .ok()
    }

    /// The owning source's complete request table, including local names.
    #[must_use]
    pub fn requests_for(&self, referrer: &str) -> Option<&ModuleRequests> {
        self.module_resolutions.get(self.request_index(referrer)?)
    }
}

//! Lower a resolved module graph into one executable bytecode module.
//!
//! # Contents
//! - [CompiledModule::failed_import] defers a loader diagnostic to evaluation.
//! - [link_modules] assigns final fragment order and records the entry URL.
//!
//! # Invariants
//! The runtime supplies resolved requests and validates exports before linking.
//! Removing each node on discovery cuts cycles and converging paths. A node
//! moves directly from the explicit traversal stack into its final tables.
//! Preloaded dynamic roots follow the entry tree in canonical URL order.
//! Host leaves contribute only a URL in traversal order.
//!
//! # See also
//! - [BytecodeModule::append_fragment] owns index relocation.
//! - [crate::ModuleAnalysis::compile] lowers a single source.

use std::collections::BTreeMap;

use crate::{
    BytecodeModule, BytecodeSourceKind, CompiledModule, CompiledModuleMetadata, Function, Op,
    Operand,
};
use otter_bytecode::BytecodeRebaseError;

impl<'a> crate::Compiler<'a> {
    /// Synthetic initializers defer require calls and loader errors to evaluation.
    pub(crate) fn module_initializer(url: &'a str) -> Self {
        let mut module = crate::ModuleBuilder::new("", url, true, None);
        module.push_function(Function {
            name: "<module-init>".into(),
            module_plan: Some(Box::default()),
            is_strict: true,
            ..Default::default()
        });
        let top = crate::FunctionContext::new(&mut module).with_strict(true);
        Self::new(module, top, crate::capture::CaptureFacts::default())
    }
}

impl CompiledModule {
    /// A failed speculative import rejects only if its initializer is reached.
    /// The intrinsic error class cannot be replaced by writes to globalThis.
    ///
    /// # Errors
    /// Returns a compile error if the initializer cannot be represented.
    pub fn failed_import(
        url: &str,
        kind: otter_bytecode::ErrorKind,
        message: &str,
        code: Option<&str>,
    ) -> Result<Self, crate::CompileError> {
        use Operand::Register as R;
        let mut cx = crate::Compiler::module_initializer(url);
        let span = (0, 0);
        let error = cx.emit_new_error(kind, message, span);
        if let Some(code) = code {
            let key = cx.emit_string("code", span);
            let value = cx.emit_string(code, span);
            cx.emit(Op::DefineDataProperty, [R(error), R(key), R(value)], span);
        }
        cx.emit(Op::Throw, [R(error)], span);
        let module = cx
            .finish_entry("failed import")?
            .finish(url.to_owned(), crate::SyntaxSourceKind::JavaScript);
        Self::from_bytecode(module)
    }
}

/// Ordered results of linking. Host installations have no executable body,
/// source map or synthetic function index.
pub struct LinkedModules {
    /// Relocated sources and the canonical entry URL.
    pub module: BytecodeModule,
    /// One map per source, in initializer order.
    pub metadata: Vec<CompiledModuleMetadata>,
    /// Host installer order, independent of evaluation and source placement.
    pub hosts: Vec<String>,
}

/// Link a resolved graph, preserving source metadata in initializer order.
/// Each URL is present once. A host leaf has no compiled fragment.
///
/// # Errors
/// Rejects a missing entry, malformed fragment or unrepresentable table.
pub fn link_modules(
    entry: &str,
    mut nodes: BTreeMap<String, Option<CompiledModule>>,
) -> Result<LinkedModules, BytecodeRebaseError> {
    let mut module = BytecodeModule {
        module: entry.to_owned(),
        template_sites: Vec::new(),
        source_kind: BytecodeSourceKind::TypeScript,
        functions: Vec::new(),
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Some(Vec::with_capacity(nodes.len())),
        function_source: None,
        lazy_environments: Vec::new(),
    };
    let mut metadata = Vec::with_capacity(nodes.len());
    let mut hosts = Vec::new();

    let root = nodes
        .remove_entry(entry)
        .ok_or(BytecodeRebaseError::InvalidFragment)?;
    let mut path = vec![(root, 0)];
    loop {
        let Some(((url, node), cursor)) = path.last_mut() else {
            let Some(root) = nodes.pop_first() else { break };
            path.push((root, 0));
            continue;
        };
        // A fragment contains only its own source's request group.
        let edge = node
            .as_ref()
            .and_then(|m| m.bytecode.module_resolutions.first())
            .and_then(|group| {
                debug_assert_eq!(&group.referrer, url);
                group.edges.get(*cursor)
            });
        if let Some(edge) = edge {
            *cursor += 1;
            if let Some((target, _)) = edge.static_target()
                && let Some(child) = nodes.remove_entry(target)
            {
                path.push((child, 0));
            }
            continue;
        }
        let ((url, node), _) = path.pop().unwrap();
        let Some(node) = node else {
            hosts.push(url);
            continue;
        };
        module.append_fragment(url, node.bytecode)?;
        metadata.push(node.metadata);
    }

    // Only source groups move. Within each group import order is observable.
    module
        .module_resolutions
        .sort_unstable_by(|a, b| a.referrer.cmp(&b.referrer));
    Ok(LinkedModules {
        module,
        metadata,
        hosts,
    })
}

//! Lower a resolved module graph into one executable bytecode module.
//!
//! # Contents
//! - [CompiledModule::hosted] supplies the initializer for host exports.
//! - [link_modules] assigns final fragment order and emits the entry driver.
//!
//! # Invariants
//! The runtime supplies resolved requests and validates exports before linking.
//! Removing each node on discovery cuts cycles and converging paths. A node
//! moves directly from the explicit traversal stack into its final tables.
//! Preloaded dynamic roots follow the entry tree in canonical URL order.
//! Only the entry tree can make the driver asynchronous.
//!
//! # See also
//! - [BytecodeModule::append_fragment] owns index relocation.
//! - [crate::compile_module_program] lowers a single source.

use std::collections::BTreeMap;

use crate::{
    BytecodeModule, BytecodeSourceKind, CompiledModule, CompiledModuleMetadata, Constant, Function,
    FunctionCodeBuilder, Op, Operand, SpanEntry,
};
use otter_bytecode::{BytecodeRebaseError, ModuleRequestKind};

impl CompiledModule {
    /// Emit the empty initializer for a module whose exports the host installs.
    #[must_use]
    pub fn hosted(url: &str) -> Self {
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::ReturnUndefined, &[]);
        let bytecode = BytecodeModule {
            module: url.to_string(),
            template_sites: Vec::new(),
            source_kind: BytecodeSourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "<hosted-module-init>".into(),
                param_count: 2,
                is_module: true,
                module_url: url.into(),
                code: code.finish(),
                spans: otter_bytecode::SpanTable::default(),
                ..Default::default()
            }],
            constants: Vec::new(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        };
        Self::new(bytecode, CompiledModuleMetadata::default())
    }
}

/// Link a resolved graph, preserving source metadata in initializer order.
/// Function zero is reserved for the driver before assigning fragment IDs.
///
/// # Errors
/// Rejects a missing entry, malformed fragment or unrepresentable table.
pub fn link_modules(
    entry: &str,
    mut nodes: BTreeMap<String, CompiledModule>,
) -> Result<(BytecodeModule, Vec<CompiledModuleMetadata>), BytecodeRebaseError> {
    let mut module = BytecodeModule {
        module: entry.to_owned(),
        template_sites: Vec::new(),
        source_kind: BytecodeSourceKind::TypeScript,
        functions: vec![Function::default()],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::with_capacity(nodes.len()),
        function_source: None,
        lazy_environments: Vec::new(),
    };
    let mut metadata = Vec::with_capacity(nodes.len());

    let mut is_async = false;
    let root = nodes
        .remove_entry(entry)
        .ok_or(BytecodeRebaseError::InvalidFragment)?;
    let mut path = vec![(root, 0)];
    let mut in_entry = true;
    loop {
        let Some(((url, node), cursor)) = path.last_mut() else {
            let Some(root) = nodes.pop_first() else { break };
            in_entry = false;
            path.push((root, 0));
            continue;
        };
        // A fragment contains only its own source's request group.
        let edge = node.bytecode.module_resolutions.first().and_then(|group| {
            debug_assert_eq!(&group.referrer, url);
            group.edges.get(*cursor)
        });
        if let Some(edge) = edge {
            *cursor += 1;
            if edge.kind != ModuleRequestKind::Dynamic
                && let Some(child) = nodes.remove_entry(&edge.target)
            {
                path.push((child, 0));
            }
            continue;
        }
        let ((url, node), _) = path.pop().unwrap();
        is_async |= in_entry
            && node
                .bytecode
                .functions
                .first()
                .is_some_and(|main| main.is_async);
        module.append_fragment(url, node.bytecode)?;
        if !node.metadata.source_url.is_empty() {
            metadata.push(node.metadata);
        }
    }

    // Only source groups move. Within each group import order is observable.
    module
        .module_resolutions
        .sort_unstable_by(|a, b| a.referrer.cmp(&b.referrer));
    module
        .lazy_environments
        .sort_unstable_by(|a, b| a.module_url.cmp(&b.module_url));
    module.functions[0] = entry_function(entry, &mut module.constants, is_async)?;
    Ok((module, metadata))
}

/// Evaluate the root exactly once. Its gate covers every async dependency.
fn entry_function(
    url: &str,
    constants: &mut Vec<Constant>,
    is_async: bool,
) -> Result<Function, BytecodeRebaseError> {
    let mut code = FunctionCodeBuilder::new();
    let mut spans = Vec::new();
    let mut emit = |op, args: &[Operand]| {
        spans.push(SpanEntry {
            pc: code.next_pc(),
            span: (0, 0),
        });
        code.push(op, args);
    };
    let target = u32::try_from(constants.len()).map_err(|_| BytecodeRebaseError::PoolOverflow)?;
    constants.push(Constant::String {
        utf16: url.encode_utf16().collect(),
    });
    emit(
        Op::EvaluateModule,
        &[Operand::Register(0), Operand::ConstIndex(target)],
    );
    if is_async {
        emit(Op::Await, &[Operand::Register(0), Operand::Register(0)]);
    }
    emit(Op::ReturnUndefined, &[]);
    Ok(Function {
        id: 0,
        name: "<entry>".into(),
        code: code.finish(),
        spans: otter_bytecode::SpanTable::new(&spans),
        scratch: 1,
        is_async,
        ..Default::default()
    })
}

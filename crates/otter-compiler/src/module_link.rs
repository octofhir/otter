//! Lower a resolved module graph into one executable bytecode module.
//!
//! # Contents
//! - [CompiledModule::failed_import] defers a loader diagnostic to evaluation.
//! - [link_modules] assigns final fragment order and emits the entry driver.
//!
//! # Invariants
//! The runtime supplies resolved requests and validates exports before linking.
//! Removing each node on discovery cuts cycles and converging paths. A node
//! moves directly from the explicit traversal stack into its final tables.
//! Preloaded dynamic roots follow the entry tree in canonical URL order.
//! Host leaves contribute only a URL in traversal order.
//! Only the entry tree can make the driver asynchronous.
//!
//! # See also
//! - [BytecodeModule::append_fragment] owns index relocation.
//! - [crate::ModuleAnalysis::compile] lowers a single source.

use std::collections::BTreeMap;

use crate::{
    BytecodeModule, BytecodeSourceKind, CompiledModule, CompiledModuleMetadata, Constant, Function,
    FunctionCodeBuilder, Op, Operand, SpanEntry,
};
use otter_bytecode::{BytecodeRebaseError, ModuleInit};

impl<'a> crate::Compiler<'a> {
    /// A source-free module has no declarations or context slots. The link
    /// invocation returns before any loader effects or errors can occur.
    pub(crate) fn module_initializer(url: &'a str) -> Self {
        let mut module = crate::ModuleBuilder::new("", url, true, None);
        module.push_function(Function {
            name: "<module-init>".into(),
            is_module: true,
            is_strict: true,
            param_count: ModuleInit::arity(false),
            ..Default::default()
        });
        let top = crate::FunctionContext::new(&mut module).with_strict(true);
        let mut cx = Self::new(module, top, crate::capture::CaptureFacts::default());
        cx.scratch = ModuleInit::arity(false);
        let evaluate =
            cx.emit_branch_placeholder(Op::JumpIfFalse, Some(ModuleInit::LINK_PHASE), (0, 0));
        cx.emit(Op::ReturnUndefined, [], (0, 0));
        cx.patch_branch_to_here(evaluate);
        cx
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
    /// Relocated sources and the entry driver.
    pub module: BytecodeModule,
    /// One map per source, in initializer order.
    pub metadata: Vec<CompiledModuleMetadata>,
    /// Host installer order, independent of evaluation and source placement.
    pub hosts: Vec<String>,
}

/// Link a resolved graph, preserving source metadata in initializer order.
/// Each URL is present once. A host leaf has no compiled fragment.
/// Function zero is reserved for the driver before assigning fragment IDs.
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
        functions: vec![Function::default()],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::with_capacity(nodes.len()),
        function_source: None,
        lazy_environments: Vec::new(),
    };
    let mut metadata = Vec::with_capacity(nodes.len());
    let mut hosts = Vec::new();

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
        is_async |= in_entry
            && node
                .bytecode
                .functions
                .first()
                .is_some_and(|main| main.is_async);
        module.append_fragment(url, node.bytecode)?;
        metadata.push(node.metadata);
    }

    // Only source groups move. Within each group import order is observable.
    module
        .module_resolutions
        .sort_unstable_by(|a, b| a.referrer.cmp(&b.referrer));
    module.functions[0] = entry_function(entry, &mut module.constants, is_async)?;
    Ok(LinkedModules {
        module,
        metadata,
        hosts,
    })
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

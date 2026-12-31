//! Verified execution over the compiler's shared immutable wordcode.
//!
//! `otter-bytecode` owns the sole opcode/operand storage. CodeBlock adds
//! isolate-local feedback and IC numbering and binds function-specific handlers.
//! Instruction fetches borrow canonical words without translating or copying them.
//!
//! # Contents
//! - [`ExecutableModule`] — VM-owned function table whose CodeBlocks are
//!   verified and built on first use.
//! - [`CodeBlock`] — one verified function body: immutable wordcode/control
//!   flow plus dense advisory feedback cells keyed by logical PC.
//! - [`CodeBlockInstruction`] — allocation-free borrowed fetch view with its
//!   canonical index and exact source owner.
//!
//! # Invariants
//! - `frame.pc` is the dense instruction index into `CodeBlock::code`.
//! - Frozen wordcode provides byte checkpoints, normal flow and property site order.
//!   Building a block never walks the instruction stream.
//! - Diagnostics and native metadata translate byte PCs through the executable
//!   layout. Source spans are read directly in logical instruction coordinates.
//! - Operand payloads use schema-selected layouts already covered by the
//!   [`otter_bytecode::VerifiedBytecodeModule`] proof. Typed hot accessors read them without
//!   repeating schema or function-table lookup.
//! - Executable construction consumes the retained byte-PC range and register
//!   window; it never re-runs hostile-input validation.
//! - Register pairs share a word. Wide operands and variable tails
//!   use the same shared body's overflow table; CodeBlock owns no second stream.
//! - Branch-class `Imm32` operands hold instruction-index deltas relative to
//!   the next instruction.
//! - Named property IC sites receive dense VM-local ids from frozen
//!   per-function counts. Only the property bank retains those linked ids.
//! - A function's CodeBlock exists only after the function was asked for; it
//!   is built from its admitted bytecode once its own proof is established.
//!   Passes over a module's code (IC sweeps, statistics) see built blocks only.
//! - The verified body supplies constructor stores and work before publication.
//! - Argument forwarding and materialization are summarized when
//!   wordcode freezes. Admission decides window eligibility once per body.
//! - Annotation lists stay with the source function. Snapshot creation consumes
//!   them directly, without a per-block bitmap or a second class table.
//! - A tier-neutral [`crate::feedback::FeedbackVector`] owns both dense
//!   instruction cells and their monotonic material-transition epoch. JIT
//!   snapshots freeze the observed bits and name live cells from this owner.
//! - Snapshot restore starts with empty function slots. Even functions built
//!   by the donor acquire feedback and source-work leases only on first use.
//! - A lazy record's slot holds a placeholder body until its first call
//!   compiles the real one into a chunk of its own; the slot's forward then
//!   names that chunk, whose function 0 answers to the record's id
//!   ([`ExecutableModule::alias`]) and builds its CodeBlock under it.
//! - Each escapable CodeBlock owns its metadata lease and retains the exact
//!   shared wordcode/lease owner. Function tables and source-work cells own
//!   separate leases; no escaped body depends on a donor module charge.
//!
//! # See also
//! - [`crate::execution_context`]
//! - [`otter_bytecode::WordInstruction`]

#[path = "execution_code.rs"]
mod execution_code;
pub use execution_code::{CodeBlockInstruction, ExecutableCode};

#[path = "executable_allocation.rs"]
pub(crate) mod allocation;
pub use otter_bytecode::wordcode::OperandView;
use otter_bytecode::{
    ArgumentsObjectKind, Function, FunctionCodeBuilder, Op, Operand, VerifiedFunction,
    encoding::verify_wordcode_storage,
};
use otter_resource::{ResourceAccount, ResourceClass, ResourceError, ResourceLease};
use std::sync::{Arc, OnceLock};

use crate::feedback::FeedbackVector;
use otter_bytecode::wordcode::ExceptionTable;

/// VM-owned executable view of a bytecode module: one [`CodeBlock`] per
/// function, verified and built the first time the function is asked for.
#[derive(Debug)]
pub(crate) struct ExecutableModule {
    functions: Box<[OnceLock<Arc<CodeBlock>>]>,
    bytecode: Arc<crate::code_space::LinkedBytecode>,
    /// For each function linked as a lazy record, the base id of the chunk
    /// its first call compiled the body into. Empty when the module has no
    /// lazy record.
    forwards: Box<[OnceLock<u32>]>,
    /// Call identity and module-table owner of a first-call compilation.
    pub(crate) lazy_link: Option<crate::code_space::LazyLink>,
    /// The account every built block's lease is charged to.
    account: ResourceAccount,
    _table_lease: ResourceLease,
}

impl ExecutableModule {
    /// Build a lazy execution view from the compiler/debug module DTO.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_bytecode(module: &otter_bytecode::BytecodeModule) -> Self {
        let verified = otter_bytecode::VerifiedBytecodeModule::new(module.clone())
            .expect("executable test fixture must be valid bytecode");
        let account = ResourceAccount::default();
        let linked = crate::code_space::LinkedBytecode::new(verified, 0, &account)
            .expect("admit executable fixture bytecode");
        Self::lazy(linked, None, &[], &account).expect("admit executable fixture table")
    }

    /// Install only the private slots and any existing lazy-body links.
    /// The shared module already fixes the IC numbering for every body.
    pub(crate) fn lazy(
        bytecode: Arc<crate::code_space::LinkedBytecode>,
        lazy_link: Option<crate::code_space::LazyLink>,
        captured_forwards: &[u32],
        account: &ResourceAccount,
    ) -> Result<Self, ResourceError> {
        let count = bytecode.functions.len();
        let forward_count = if bytecode.verified().has_lazy_functions() {
            count
        } else {
            0
        };
        let mut table_lease = account.reserve_exact(
            ResourceClass::SourceModuleBytes,
            (size_of::<Self>() as u64)
                .saturating_add(allocation::array_bytes::<OnceLock<Arc<CodeBlock>>>(count))
                .saturating_add(allocation::array_bytes::<OnceLock<u32>>(forward_count)),
        )?;
        let mut functions = allocation::try_vec(count, &mut table_lease)?;
        functions.resize_with(count, OnceLock::new);
        let mut forwards = allocation::try_vec(forward_count, &mut table_lease)?;
        forwards.resize_with(forward_count, OnceLock::new);
        for (slot, &base) in forwards.iter().zip(captured_forwards) {
            if base != u32::MAX {
                let _ = slot.set(base);
            }
        }
        Ok(Self {
            functions: functions.into_boxed_slice(),
            bytecode,
            forwards: forwards.into_boxed_slice(),
            lazy_link,
            account: account.clone(),
            _table_lease: table_lease,
        })
    }

    /// Freeze lazy-record destinations without inspecting or building a body.
    pub(crate) fn snapshot_forwards(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.forwards
            .iter()
            .map(|slot| slot.get().copied().unwrap_or(u32::MAX))
    }

    /// The id function 0 also answers to, when this chunk holds a lazily
    /// compiled body.
    #[must_use]
    pub(crate) fn alias(&self) -> Option<u32> {
        self.lazy_link.map(|link| link.record)
    }

    /// Whether function `local_index` is a lazy record whose body has not
    /// been compiled.
    #[must_use]
    pub(crate) fn lazy_pending(&self, local_index: u32) -> bool {
        self.forwards
            .get(local_index as usize)
            .is_some_and(|forward| forward.get().is_none())
            && self
                .bytecode
                .functions
                .get(local_index as usize)
                .is_some_and(|function| function.lazy.is_some())
    }

    /// Whether function `local_index` is a lazy record: its slot holds the
    /// placeholder body whatever its forward says, and the compiled body
    /// lives in the forwarded chunk.
    #[must_use]
    pub(crate) fn is_lazy_record(&self, local_index: u32) -> bool {
        !self.forwards.is_empty()
            && self
                .bytecode
                .functions
                .get(local_index as usize)
                .is_some_and(|function| function.lazy.is_some())
    }

    /// Base id of the chunk holding the compiled body of lazy record
    /// `local_index`, once its first call compiled it.
    #[inline]
    #[must_use]
    pub(crate) fn forward(&self, local_index: u32) -> Option<u32> {
        self.forwards.get(local_index as usize)?.get().copied()
    }

    /// Record where the body of lazy record `local_index` was compiled.
    /// The first recording wins; a later one is ignored.
    pub(crate) fn set_forward(&self, local_index: u32, base: u32) {
        if let Some(forward) = self.forwards.get(local_index as usize) {
            let _ = forward.set(base);
        }
    }

    /// Function-table lookup by chunk-local function index, building the
    /// function's CodeBlock on first use. `None` for a missing index or a
    /// function that fails verification or admission.
    #[inline]
    #[must_use]
    pub(crate) fn function(&self, local_index: u32) -> Option<&CodeBlock> {
        self.try_function(local_index).ok().flatten()
    }

    /// Preserve first-use allocation failures for callers that must report
    /// an admission refusal to the host.
    #[inline]
    pub(crate) fn try_function(
        &self,
        local_index: u32,
    ) -> Result<Option<&CodeBlock>, ResourceError> {
        Ok(self.function_slot(local_index)?.map(Arc::as_ref))
    }

    /// Shared immutable CodeBlock handle for native compilation.
    #[must_use]
    pub(crate) fn function_arc(&self, local_index: u32) -> Option<Arc<CodeBlock>> {
        self.function_slot(local_index).ok().flatten().cloned()
    }

    /// Share the verified executable with a physical owner while preserving
    /// first-use admission errors. A refused build leaves the slot empty.
    #[inline]
    pub(crate) fn function_slot(
        &self,
        local_index: u32,
    ) -> Result<Option<&Arc<CodeBlock>>, ResourceError> {
        let index = local_index as usize;
        let Some(slot) = self.functions.get(index) else {
            return Ok(None);
        };
        match slot.get() {
            Some(block) => Ok(Some(block)),
            None => self.build_function_slot(index, slot),
        }
    }

    /// Only the first execution or compilation prepares the admitted body.
    #[cold]
    fn build_function_slot<'a>(
        &self,
        index: usize,
        slot: &'a OnceLock<Arc<CodeBlock>>,
    ) -> Result<Option<&'a Arc<CodeBlock>>, ResourceError> {
        let Ok(proof) = self.bytecode.verified().function(index) else {
            return Ok(None);
        };
        let mut block = CodeBlock::from_verified_bytecode(
            &self.bytecode.functions[index],
            proof,
            &self.bytecode.module,
            self.bytecode.property_ic_base + proof.named_site_offset(),
            &self.account,
        )?;
        // A lazily compiled body runs under the id of the record it replaces.
        if index == 0
            && let Some(alias) = self.alias()
        {
            block.id = alias;
        }
        Ok(Some(slot.get_or_init(|| Arc::new(block))))
    }

    /// The CodeBlocks built so far.
    fn built(&self) -> impl Iterator<Item = &Arc<CodeBlock>> {
        self.functions.iter().filter_map(OnceLock::get)
    }

    /// One past the highest dense named-property IC site id in this
    /// module (equals the site count when the IC base is zero).
    #[must_use]
    pub(crate) fn property_ic_site_end(&self) -> u32 {
        self.bytecode.property_ic_site_end
    }

    /// Exact physical leases retained by this view and its shared block/counter
    /// allocations. A block/counter keeps its charge after this table drops.
    #[must_use]
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.built()
            .fold(self._table_lease.amount(), |total, block| {
                total
                    .saturating_add(block._lease.amount())
                    .saturating_add(block.source_work.retained_bytes())
            })
    }

    #[cfg(test)]
    pub(crate) fn property_ic_sites(&self) -> std::ops::Range<usize> {
        self.bytecode.property_ic_base as usize..self.property_ic_site_end() as usize
    }

    /// Full-collector weak pass over every property IC of these functions.
    pub(crate) fn sweep_property_ics(&self, heap: &otter_gc::GcHeap) {
        for code_block in self.built() {
            code_block.code.feedback.sweep_property_ics(heap);
        }
    }

    pub(crate) fn property_ic_stats(&self) -> crate::property_ic::PropertyIcStats {
        let mut total = crate::property_ic::PropertyIcStats::default();
        for code_block in self.built() {
            total.add(code_block.code.feedback.property_stats());
        }
        total
    }

    #[cfg(test)]
    pub(crate) fn polymorphic_property_count(
        &self,
        kind: crate::property_ic::PropertyIcKind,
    ) -> usize {
        self.built()
            .map(|code_block| code_block.code.feedback.polymorphic_property_count(kind))
            .sum()
    }

    pub(crate) fn property_ic_snapshots(&self) -> Vec<crate::inspect::IcSiteSnapshot> {
        let mut out = Vec::new();
        for code_block in self.built() {
            for (instruction_index, instruction) in code_block.code.iter().enumerate() {
                let Some(site) = instruction.property_ic_site() else {
                    continue;
                };
                let (kind, inspect_kind) = match code_block.op(instruction) {
                    Op::LoadProperty | Op::HasNamedProperty | Op::CallMethodValue => (
                        crate::property_ic::PropertyIcKind::Load,
                        crate::inspect::IcSiteKind::Load,
                    ),
                    Op::StoreProperty | Op::StorePropertyStrict => (
                        crate::property_ic::PropertyIcKind::Store,
                        crate::inspect::IcSiteKind::Store,
                    ),
                    _ => continue,
                };
                let Some(slot) = code_block.property_feedback_at(instruction_index, kind) else {
                    continue;
                };
                out.push(crate::inspect::IcSiteSnapshot {
                    site_index: site as u32,
                    kind: inspect_kind,
                    state: slot.snapshot_state(),
                });
            }
        }
        out
    }
}

impl CodeBlock {
    /// The exact shared source-work allocation retained by compiled code.
    #[must_use]
    pub fn source_work(&self) -> &Arc<crate::native_abi::SourceWork> {
        &self.source_work
    }

    /// Whether the function materializes `arguments`, so its activation
    /// observes its actual arguments.
    #[must_use]
    pub fn needs_arguments(&self) -> bool {
        self.needs_arguments
    }

    /// Heap bytes beyond the inline block, excluding independently leased wordcode.
    #[must_use]
    pub(crate) fn retained_bytes(&self) -> u64 {
        otter_bytecode::text_heap_bytes(&self.module_url)
            .saturating_add(allocation::scopes_bytes(
                self.scopes.iter().map(|scope| scope.descriptor()),
                otter_bytecode::ScopeDescriptor::retained_bytes,
            ))
            .saturating_add(self.constructor.retained_bytes())
            .saturating_add(self.code.retained_bytes())
            .saturating_add(self.control_flow.retained_bytes())
            .saturating_add(size_of_val(&*self.fixture_pcs) as u64)
    }

    /// Whether execution observes this activation's actual-argument window.
    /// A body spliced without that window cannot represent these operations.
    #[must_use]
    pub fn requires_argument_frame(&self) -> bool {
        self.needs_arguments || self.has_rest || self.forwards_arguments()
    }

    /// Whether the function takes a rest parameter.
    #[must_use]
    pub fn takes_rest(&self) -> bool {
        self.has_rest
    }

    /// Whether the body forwards its actual arguments to a call
    /// (`f.apply(thisArg, arguments)`).
    #[must_use]
    pub fn forwards_arguments(&self) -> bool {
        self.code.wordcode().facts().forwards_arguments
    }

    /// Whether a body spliced into its caller still serves every read of its
    /// actual arguments: it never materializes `arguments`, and reads it only
    /// as an elided `arguments.length` or `arguments[i]`, or forwards it to a
    /// call, and builds a rest list from the call's trailing values, which
    /// the splice answers from the call's argument values (and a deopt from
    /// the recorded actuals).
    #[must_use]
    pub fn splices_without_argument_frame(&self) -> bool {
        !self.code.wordcode().facts().collects_arguments
    }

    /// The physical activation owns one strict arguments object created at
    /// entry. No other bytecode implicitly reads or forwards this identity.
    /// The graph must still establish that the object never escapes.
    #[must_use]
    pub fn has_strict_entry_arguments(&self) -> bool {
        self.code.wordcode().facts().entry_arguments
            && self.is_strict
            && self.arguments_object_kind == ArgumentsObjectKind::Unmapped
            && !self.contains_direct_eval
            && !self.is_arrow
            && !self.is_generator
            && !self.is_async
            && !self.is_async_generator
            && !self.control_flow().has_handlers()
    }

    /// Build JIT feedback/layout metadata over this exact immutable CodeBlock.
    #[must_use]
    pub(crate) fn jit_compile_snapshot(
        self: &Arc<Self>,
        context: Option<&crate::ExecutionContext>,
    ) -> crate::jit::JitCompileSnapshot {
        let gc_header_bytes = otter_gc::header::HEADER_SIZE as u32;
        crate::jit::JitCompileSnapshot {
            code_block: Arc::clone(self),
            derived_constructor: self.is_derived_constructor,
            literal_allocations: crate::jit::JitLiteralAllocationPlans::default(),
            // Baked by `Interpreter::compile_jit_function`, which holds the
            // cage base and the live property-IC tables.
            cage_base: 0,
            backedge_fuel_cell: 0,
            unit_string_table: 0,
            typeof_string_table: 0,
            // Baked alongside `cage_base` by `compile_jit_function`; the
            // all-zero default is never read because the emitter gates inline
            // element access on `cage_base != 0`.
            array_layout: crate::jit::JitArrayLayout::default(),
            typed_array_length: crate::jit::JitTypedArrayLengthLayout::default(),
            element_accesses: rustc_hash::FxHashMap::default(),
            string_element_sites: rustc_hash::FxHashSet::default(),
            keyed_accesses: rustc_hash::FxHashMap::default(),
            symbol_layout: crate::jit::JitSymbolLayout::current(),
            array_iteration: None,
            unseen_element_sites: rustc_hash::FxHashSet::default(),
            out_of_bounds_element_sites: rustc_hash::FxHashSet::default(),
            string_layout: crate::jit::JitStringLayout::default(),
            // `#[repr(C)]` constant: offset from the decompressed object
            // pointer to its shape handle for native CacheIR guards.
            object_shape_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::OBJECT_BODY_SHAPE_OFFSET as u32,
            exotic_dictionary_layout_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::EXOTIC_SLOTS_DICTIONARY_LAYOUT_OFFSET as u32,
            exotic_instance_root_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::EXOTIC_SLOTS_INSTANCE_ROOT_OFFSET as u32,
            field_layout: crate::object::FieldLayout::current(),
            shape_lookup: crate::object::ShapeLookupLayout::current(),
            shape_property_count_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::SHAPE_BODY_PROPERTY_COUNT_OFFSET as u32,
            object_exotic_handle_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::OBJECT_BODY_EXOTIC_HANDLE_OFFSET as u32,
            gc_barrier: crate::jit::JitGcBarrierLayout::current(),
            shape_prototype_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::SHAPE_BODY_PROTOTYPE_OFFSET as u32,
            shape_stable_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::shape_body::SHAPE_BODY_STABLE_OFFSET as u32,
            shape_field_type_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::shape_body::SHAPE_BODY_FIELD_TYPE_OFFSET as u32,
            shape_watched_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::shape_body::SHAPE_BODY_WATCHED_OFFSET as u32,
            dependency_flag: crate::code_dependencies::DependencyFlag::new(),
            shape_id_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::shape_body::SHAPE_BODY_ID_OFFSET as u32,
            field_types: rustc_hash::FxHashMap::default(),
            stable_shapes: rustc_hash::FxHashSet::default(),
            left_shapes: rustc_hash::FxHashSet::default(),
            shape_inline_capacity_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::SHAPE_BODY_INLINE_CAPACITY_OFFSET as u32,
            shape_state_byte: otter_gc::header::HEADER_SIZE as u32
                + crate::object::SHAPE_BODY_STATE_OFFSET as u32,
            closure_call_layout: crate::jit::JitClosureCallLayout {
                function_id_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET as u32,
                flags_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_CALL_FLAGS_OFFSET as u32,
                context_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_CONTEXT_OFFSET as u32,
                bound_this_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_BOUND_THIS_OFFSET as u32,
                bound_new_target_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_BOUND_NEW_TARGET_OFFSET as u32,
                bound_this_flag: crate::closure::CLOSURE_CALL_FLAG_BOUND_THIS,
                bound_new_target_flag: crate::closure::CLOSURE_CALL_FLAG_BOUND_NEW_TARGET,
                runtime_setup_flags: crate::closure::CLOSURE_CALL_RUNTIME_SETUP_FLAGS,
                rare_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_RARE_OFFSET as u32,
                map_byte: gc_header_bytes,
                own_props_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_OWN_PROPS_OFFSET as u32,
                prototype_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_PROTOTYPE_OFFSET as u32,
                constructor_layouts_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_CONSTRUCTOR_LAYOUTS_OFFSET as u32,
                prototype_ordinary_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_PROTOTYPE_ORDINARY_OFFSET as u32,
                instanceof_cached_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_INSTANCEOF_CACHED_OFFSET as u32,
            },
            class_constructor_layout: crate::jit::JitClassConstructorLayout {
                type_tag: crate::class_constructor::CLASS_CONSTRUCTOR_BODY_TYPE_TAG,
                constructor_layouts_byte: gc_header_bytes
                    + crate::class_constructor::CLASS_CONSTRUCTOR_BODY_LAYOUTS_OFFSET as u32,
                ctor_byte: gc_header_bytes
                    + crate::class_constructor::CLASS_CONSTRUCTOR_BODY_CTOR_OFFSET as u32,
                statics_byte: gc_header_bytes
                    + crate::class_constructor::CLASS_CONSTRUCTOR_BODY_STATICS_OFFSET as u32,
            },
            constructor_layout: crate::jit::JitConstructorLayout {
                family_id_byte: gc_header_bytes
                    + crate::constructor_layout::CONSTRUCTOR_LAYOUT_FAMILY_ID_OFFSET as u32,
                root_byte: gc_header_bytes
                    + crate::constructor_layout::CONSTRUCTOR_LAYOUT_ROOT_OFFSET as u32,
            },
            primitive_cell_type_tags: [
                crate::string::JS_STRING_BODY_TYPE_TAG,
                crate::symbol::SYMBOL_BODY_TYPE_TAG,
                crate::bigint::BIG_INT_BODY_TYPE_TAG,
            ],
            global_lexical_value_byte: otter_gc::header::HEADER_SIZE as u32
                + std::mem::offset_of!(crate::upvalue::UpvalueCellBody, value) as u32,
            context_layout: crate::jit::JitContextLayout::current(),
            closure_constants: Vec::new(),
            unique_closure_context: None,
            collection_layout: crate::jit::JitCollectionLayout {
                map_type_tag: crate::collections::MAP_BODY_TYPE_TAG,
                set_type_tag: crate::collections::SET_BODY_TYPE_TAG,
                guard_flags_byte: otter_gc::header::HEADER_SIZE as u32
                    + crate::collections::MAP_BODY_JIT_GUARD_FLAGS_OFFSET as u32,
                native_function_type_tag: crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
                map_table: crate::jit::JitMapTableLayout {
                    map_table_byte: gc_header_bytes
                        + crate::collections::MAP_BODY_TABLE_OFFSET as u32,
                    table_type_tag: crate::collections::MAP_TABLE_BODY_TYPE_TAG,
                    table_len_byte: gc_header_bytes
                        + crate::collections::table::ORDERED_TABLE_LEN_OFFSET as u32,
                    table_bucket_mask_byte: gc_header_bytes
                        + crate::collections::table::ORDERED_TABLE_BUCKET_MASK_OFFSET as u32,
                    table_buckets_byte: gc_header_bytes
                        + crate::collections::table::ORDERED_TABLE_BODY_SIZE as u32,
                    entry_size: crate::collections::MAP_ENTRY_SIZE as u32,
                    entry_key_byte: crate::collections::MAP_ENTRY_KEY_OFFSET as u32,
                    entry_value_byte: crate::collections::MAP_ENTRY_VALUE_OFFSET as u32,
                    entry_next_byte: crate::collections::MAP_ENTRY_NEXT_OFFSET as u32,
                    entry_flags_byte: crate::collections::MAP_ENTRY_FLAGS_OFFSET as u32,
                    entry_live_flag: crate::collections::MAP_ENTRY_LIVE_FLAG,
                    number_hash_tag: crate::collections::MAP_NUMBER_HASH_TAG,
                    fx_hash_multiplier: crate::collections::MAP_FX_HASH_MULTIPLIER,
                    hash_avalanche_1: crate::collections::MAP_HASH_AVALANCHE_1,
                    hash_avalanche_2: crate::collections::MAP_HASH_AVALANCHE_2,
                },
            },
            native_call_layout: crate::jit::JitNativeCallLayout::current(),
            instructions: {
                let mut next = 0u32;
                let mut numeric_pcs = context
                    .and_then(|ctx| ctx.function(self.id))
                    .map_or(&[][..], |f| f.number_hint_sites.as_slice())
                    .iter()
                    .copied()
                    .peekable();
                self.code
                    .iter()
                    .map(|instruction| {
                        let index = instruction.instruction_pc;
                        let pc = if self.fixture_pcs.is_empty() {
                            let pc = next;
                            next +=
                                u32::from(otter_bytecode::encoding::wordcode_instruction_bytes(
                                    instruction.source,
                                ));
                            pc
                        } else {
                            self.fixture_pcs[index as usize]
                        };
                        let hinted = numeric_pcs.next_if_eq(&index).is_some();
                        self.jit_instruction_metadata(instruction, pc, hinted, context)
                    })
                    .collect()
            },
            has_live_feedback: true,
            array_buffer_detach_protected: false,
            array_index_push_protected: false,
            // Baked from stable isolate-owned, GC-traced cells.
            literal_cells: rustc_hash::FxHashMap::default(),
            // Baked from the authoritative typed `Op::Call` distribution by
            // `Interpreter::bake_inline_callees`.
            native_calls: rustc_hash::FxHashMap::default(),
            // Baked by `Interpreter::bake_inline_callees` (it holds the live
            // per-site feedback and can resolve callee bodies); the raw snapshot
            // carries none.
            direct_callees: rustc_hash::FxHashMap::default(),
            direct_constructs: rustc_hash::FxHashMap::default(),
            method_targets: rustc_hash::FxHashMap::default(),
            inline_callees: rustc_hash::FxHashMap::default(),
            deferred_inline_sites: Default::default(),
            invokes: 0.0,
            inline_frequency: None,
            guarded_method_calls: rustc_hash::FxHashMap::default(),
            function_prototype_calls: rustc_hash::FxHashMap::default(),
            instanceof_cells: rustc_hash::FxHashMap::default(),
            array_instanceof: None,
            forward_apply_native_ref: None,
            property_programs: rustc_hash::FxHashMap::default(),
            proved_store_programs: Default::default(),
            own_receiver_plan: None,
            property_action_cache: None,
            property_accesses: rustc_hash::FxHashMap::default(),
            element_ic_slots: rustc_hash::FxHashMap::default(),
            binding_hit_proofs: rustc_hash::FxHashMap::default(),
            closure_allocations: rustc_hash::FxHashMap::default(),
            optimized_exit_reasons: std::collections::BTreeMap::new(),
            feedback_exits: std::collections::BTreeSet::new(),
            parameter_widening: Box::default(),
            safepoints: rustc_hash::FxHashMap::default(),
        }
    }

    /// Observe only the facts the current opcode uses, in the same scan
    /// that resolves its optional source-module constant.
    fn jit_instruction_metadata(
        &self,
        instruction: CodeBlockInstruction<'_>,
        byte_pc: u32,
        number_hint: bool,
        context: Option<&crate::ExecutionContext>,
    ) -> crate::jit::JitInstructionMetadata {
        use crate::feedback::{ArithFeedback, InstructionFeedback, PropertyFeedbackSlot};
        use crate::property_ic::PropertyIcKind;

        let index = instruction.instruction_pc as usize;
        let op = instruction.op;
        let mut overlay = crate::jit::JitInstructionMetadata::without_feedback(
            instruction.instruction_pc,
            byte_pc,
        );
        let feedback = self.feedback_at(index);
        let property = match op {
            Op::LoadProperty | Op::HasNamedProperty | Op::CallMethodValue => {
                self.property_feedback_at(index, PropertyIcKind::Load)
            }
            Op::StoreProperty | Op::StorePropertyStrict => {
                self.property_feedback_at(index, PropertyIcKind::Store)
            }
            _ => None,
        };
        // An ordinary call attempt is recorded before callable resolution;
        // even a throwing or unsupported call proves the site was reached.
        overlay.call_attempted = feedback.is_some_and(InstructionFeedback::call_attempted);
        overlay.property_attempted = property.is_some_and(PropertyFeedbackSlot::attempted);
        // A live observation supersedes the compiler's numeric annotation.
        overlay.arith_feedback = match feedback.map_or(0, InstructionFeedback::arith_bits) {
            0 if number_hint => ArithFeedback::number_annotation_seed(),
            bits => ArithFeedback::from_bits(bits),
        };

        if let Some(context) = context {
            match op {
                Op::LoadProperty
                    if context
                        .string_constant_str_for_function(self.id, instruction.const_word(2))
                        == Some("length") =>
                {
                    overlay.load_array_length = true;
                    overlay.length_reads_arrays_only =
                        property.is_some_and(PropertyFeedbackSlot::length_reads_arrays_only);
                    overlay.length_reads_typed_arrays_only =
                        property.is_some_and(PropertyFeedbackSlot::length_reads_typed_arrays_only);
                    overlay.length_reads_strings_only =
                        property.is_some_and(PropertyFeedbackSlot::length_reads_strings_only);
                }
                Op::LoadNumber => {
                    if let Some(bits) = context
                        .number_constant_bits_for_function(self.id, instruction.const_word(1))
                    {
                        overlay.set_number_constant(bits);
                    }
                }
                _ => {}
            }
        }
        overlay
    }

    /// Construct the authoritative executable body used by a backend unit-test
    /// snapshot. Kept crate-private so production callers can only obtain a
    /// snapshot from a verified compiler `CodeBlock`.
    #[doc(hidden)]
    #[must_use]
    pub(crate) fn jit_test_stub(
        id: u32,
        param_count: u16,
        register_count: u16,
        instructions: &[crate::jit::JitTestInstruction],
        handlers: &[otter_bytecode::ExceptionHandler],
    ) -> Arc<Self> {
        let mut wordcode_builder = FunctionCodeBuilder::new();
        for (index, instr) in instructions.iter().enumerate() {
            assert_eq!(
                instr.instruction_pc as usize, index,
                "fixture PC is its canonical index"
            );
            wordcode_builder.push(instr.op, &instr.operands);
        }
        let wordcode = wordcode_builder.finish();
        verify_wordcode_storage(&wordcode).expect("test bytecode fits the schema");
        let byte_pcs: Vec<_> = instructions.iter().map(|instr| instr.byte_pc).collect();
        let account = ResourceAccount::default();
        let mut wordcode = wordcode;
        wordcode
            .admit_storage(&account)
            .expect("admit fixture wordcode");
        let requested = FeedbackVector::storage_bytes(&wordcode)
            .saturating_add(ExceptionTable::storage_bytes(&wordcode, handlers))
            .saturating_add(allocation::array_bytes::<u32>(byte_pcs.len()))
            .saturating_add(size_of::<Self>() as u64);
        let mut lease = account
            .reserve_exact(ResourceClass::SourceModuleBytes, requested)
            .expect("admit fixture metadata");
        let code = ExecutableCode::new(
            FeedbackVector::new(&wordcode, 0, &mut lease).expect("admit feedback"),
        );
        let control_flow =
            ExceptionTable::new(&wordcode, handlers, &mut lease).expect("admit handlers");
        let mut body = Self {
            _lease: lease,
            id,
            param_count,
            register_count,
            is_strict: false,
            is_arrow: false,
            asm_module: false,
            is_method: false,
            has_rest: false,
            is_async: false,
            is_generator: false,
            is_async_generator: false,
            is_derived_constructor: false,
            constructor: Default::default(),
            makes_function: wordcode.facts().makes_function,
            observes_this: true,
            needs_arguments: false,
            arguments_object_kind: ArgumentsObjectKind::Unmapped,
            is_module: false,
            module_url: Default::default(),
            scopes: Box::new([]),
            contains_direct_eval: false,
            primordial_iteration: false,
            code,
            control_flow,
            source_work: Arc::new(
                crate::native_abi::SourceWork::new(&account).expect("admit fixture work cell"),
            ),
            fixture_pcs: byte_pcs.into_boxed_slice(),
        };
        body._lease
            .resize((std::mem::size_of::<Self>() as u64).saturating_add(body.retained_bytes()))
            .expect("admit fixture body tables");
        Arc::new(body)
    }

    /// Backend tests can supply parameter aliases after constructing a fixture.
    pub(crate) fn seed_argument_bindings_for_test(
        &mut self,
        bindings: &[(u16, otter_bytecode::ArgumentBindingStorage)],
    ) {
        self.code
            .feedback
            .seed_argument_bindings_for_test(bindings, &self._lease.account());
    }

    /// Fetch an instruction by its dense `code` index.
    #[must_use]
    pub fn instr_at_index(&self, index: usize) -> Option<CodeBlockInstruction<'_>> {
        self.code.get(index)
    }

    /// Dense feedback cell at canonical logical `index`.
    #[must_use]
    pub(crate) fn feedback_at(
        &self,
        index: usize,
    ) -> Option<&crate::feedback::InstructionFeedback> {
        self.code.feedback.cell(index)
    }

    /// Allocation-site cell of the object or array literal at `index`.
    #[must_use]
    pub(crate) fn allocation_site_at(&self, index: usize) -> Option<&std::sync::atomic::AtomicU16> {
        self.code.feedback.allocation_site(index)
    }

    /// CodeBlock-wide version of material feedback transitions.
    ///
    /// The baseline tier ignores this telemetry; optimizing promotion samples
    /// it to require stable feedback before compilation.
    #[must_use]
    pub fn feedback_epoch(&self) -> u32 {
        self.code.feedback.epoch()
    }

    /// Pair one dense feedback cell with this CodeBlock's transition epoch.
    #[must_use]
    pub(crate) fn feedback_recorder_at(
        &self,
        index: usize,
    ) -> Option<crate::feedback::InstructionFeedbackRecorder<'_>> {
        self.code.feedback.recorder(index)
    }

    #[inline]
    #[must_use]
    pub(crate) fn property_feedback_at(
        &self,
        index: usize,
        kind: crate::property_ic::PropertyIcKind,
    ) -> Option<crate::feedback::PropertyFeedbackSlot<'_>> {
        self.code.feedback.property_slot(index, kind)
    }

    /// Receiver programs the inline cache of the named property site at
    /// instruction `index` holds ([`crate::feedback::PropertyFeedbackSlot::population`]);
    /// `None` when the instruction is not a named property access.
    #[must_use]
    pub(crate) fn property_site_population(&self, index: usize) -> Option<u32> {
        let kind = match self.op_at(index)? {
            Op::LoadProperty | Op::HasNamedProperty | Op::CallMethodValue => {
                crate::property_ic::PropertyIcKind::Load
            }
            Op::StoreProperty | Op::StorePropertyStrict => {
                crate::property_ic::PropertyIcKind::Store
            }
            _ => return None,
        };
        Some(self.property_feedback_at(index, kind)?.population())
    }

    /// Advance the shared epoch for isolate-owned feedback that changed
    /// outside the dense CodeBlock cells.
    pub(crate) fn bump_feedback_epoch(&self) {
        self.code.feedback.bump_epoch();
    }

    /// Count one interpreted entry of this function.
    #[inline]
    pub(crate) fn note_interpreted_entry(&self) {
        self.source_work.note_entry();
    }

    /// Count one execution of the call at one canonical instruction.
    #[inline]
    pub(crate) fn note_call_execution(&self, index: usize) {
        if let Some(slot) = self.code.feedback.call_slot(index) {
            slot.note_execution();
        }
    }

    /// Read the counters behind a call frequency without charging another execution.
    pub(crate) fn call_sample_at(&self, index: usize) -> Option<crate::jit_debug::JitCallSample> {
        Some(crate::jit_debug::JitCallSample {
            executions: self.code.feedback.call_slot(index)?.executions(),
            caller_entries: self.source_work.entries(),
        })
    }

    /// Calls per entry of this function of the call at one canonical
    /// instruction.
    #[must_use]
    pub(crate) fn call_frequency_at(&self, index: usize) -> Option<f32> {
        self.code
            .feedback
            .call_frequency(index, self.source_work.entries())
    }

    /// Bounded ordinary-call distribution at one canonical instruction.
    #[must_use]
    pub(crate) fn call_distribution_at(
        &self,
        index: usize,
    ) -> Option<crate::feedback::CallSiteDistribution> {
        self.code.feedback.call_slot(index)?.distribution()
    }

    pub(crate) fn call_execution_address(&self, index: usize) -> Option<u64> {
        self.code
            .feedback
            .call_slot(index)
            .map(crate::feedback::CallFeedbackSlot::executions_address)
    }

    /// Resolve an empty baseline site against this body's own call bank.
    pub(crate) fn observe_baseline_call(
        &self,
        pc: u32,
        resolve: impl FnOnce() -> Option<crate::feedback::OrdinaryCallTarget>,
    ) {
        self.code
            .feedback
            .observe_baseline_call(pc as usize, resolve);
    }

    /// Record one ordinary bytecode target through the feedback facade.
    #[cfg(test)]
    pub(crate) fn record_call_feedback(
        &self,
        instruction_index: usize,
        callee_fid: u32,
    ) -> crate::feedback::CallTargetTransition {
        self.code.feedback.record_call(
            instruction_index,
            crate::feedback::OrdinaryCallTarget::Bytecode(callee_fid),
        )
    }

    /// Record one typed ordinary-call target through the feedback facade.
    pub(crate) fn record_call_target_feedback(
        &self,
        instruction_index: usize,
        target: crate::feedback::OrdinaryCallTarget,
    ) -> crate::feedback::CallTargetTransition {
        self.code.feedback.record_call(instruction_index, target)
    }

    /// Last finalized actual constructor family selected at this exact source
    /// site. No GC value or template-id alias is recorded here.
    pub(crate) fn construct_family_at(&self, index: usize) -> Option<u64> {
        self.code.feedback.call_slot(index)?.construct_family()
    }

    /// Canonical byte PC for one logical instruction index.
    #[must_use]
    pub fn instruction_byte_pc(&self, index: usize) -> Option<u32> {
        if self.fixture_pcs.is_empty() {
            self.code.wordcode().instruction_byte_pc(index)
        } else {
            self.fixture_pcs.get(index).copied()
        }
    }

    /// The logical instruction index whose canonical byte PC is `byte_pc`.
    /// Byte PCs ascend with the index.
    #[must_use]
    pub(crate) fn instruction_at_byte_pc(&self, byte_pc: u32) -> Option<usize> {
        if self.fixture_pcs.is_empty() {
            self.code.wordcode().instruction_at_byte_pc(byte_pc)
        } else {
            self.fixture_pcs.binary_search(&byte_pc).ok()
        }
    }

    /// Operands in schema declaration order.
    #[cfg(test)]
    #[must_use]
    pub fn operands(&self, instr: CodeBlockInstruction<'_>) -> smallvec::SmallVec<[Operand; 4]> {
        (0..self.operand_count(instr))
            .map(|index| {
                self.operand(instr, index)
                    .expect("verified CodeBlock operand must decode")
            })
            .collect()
    }

    /// Opcode from the active VM execution record.
    #[must_use]
    pub fn op(&self, instr: CodeBlockInstruction<'_>) -> Op {
        instr.op
    }

    /// Opcode at one canonical instruction index.
    #[must_use]
    pub fn op_at(&self, index: usize) -> Option<Op> {
        self.code.get(index).map(|instruction| instruction.op)
    }

    /// End of the canonical byte-PC range for this function.
    #[must_use]
    pub fn bytecode_byte_len(&self) -> u32 {
        self.code
            .wordcode()
            .byte_len()
            .expect("admitted bytecode length")
    }

    /// Number of bytecode instructions, the unit of inlining budgets: the
    /// encoded length weighs operand widths a compiled body does not pay.
    #[must_use]
    pub fn instruction_count(&self) -> u32 {
        u32::try_from(self.code.len()).expect("instruction count fits the schema")
    }

    /// `true` when this function is an arrow function.
    #[must_use]
    pub const fn is_arrow(&self) -> bool {
        self.is_arrow
    }

    /// Whether an activation's `this` binding is observable: the body reads
    /// it, creates a closure or holds a direct eval.
    #[must_use]
    pub const fn observes_this(&self) -> bool {
        self.observes_this
    }

    /// Source module URL carried by this function.
    #[must_use]
    pub fn module_url(&self) -> &str {
        &self.module_url
    }

    /// Sorted logical PCs beginning basic blocks in this function.
    #[must_use]
    pub fn block_starts(&self) -> &[u32] {
        self.control_flow().block_starts()
    }

    /// Borrow the immutable logical control-flow tables for this function.
    #[must_use]
    pub fn control_flow(&self) -> crate::CodeBlockControlFlowView<'_> {
        self.control_flow.view(self.code.wordcode())
    }

    /// Sorted logical PCs targeted by backwards normal-flow edges.
    #[must_use]
    pub fn loop_headers(&self) -> &[u32] {
        self.code.wordcode().loop_headers()
    }

    /// Whether an optimizing caller may build this body in place of a call:
    /// without handlers and at most
    /// [`crate::jit::JIT_MAX_INLINED_INSTRUCTIONS`] long. Its callers
    /// prepare inline snapshots only for such bodies.
    #[must_use]
    pub fn admits_graph_inlining(&self) -> bool {
        self.instruction_count() <= crate::jit::JIT_MAX_INLINED_INSTRUCTIONS
            && !self.control_flow().has_handlers()
    }

    /// Whether a call at this logical PC can own an inlined Graph activation.
    /// A protected call must keep its own activation for the caller's handler.
    #[must_use]
    pub fn admits_graph_splice_at(&self, pc: u32) -> bool {
        self.control_flow().handler_at(pc).is_none()
    }

    /// Whether legacy `fn.arguments` reads an activation of this body: an
    /// ordinary sloppy function (not arrow, method, generator or async), as
    /// `Interpreter::legacy_function_metadata_eligible` admits. An inlined
    /// frame of such a body records its actual arguments for deopt.
    #[must_use]
    pub fn exposes_legacy_arguments(&self) -> bool {
        !self.is_strict
            && !self.is_arrow
            && !self.is_method
            && !self.is_generator
            && !self.is_async
            && !self.is_async_generator
    }

    /// Last logical backedge PC for a loop header.
    #[must_use]
    pub(crate) fn loop_latch(&self, header_pc: u32) -> Option<u32> {
        self.code.wordcode().loop_latch(header_pc)
    }

    /// Number of schema-typed operands on this instruction.
    #[must_use]
    pub fn operand_count(&self, instr: CodeBlockInstruction<'_>) -> usize {
        instr.operand_count()
    }

    /// Whether every operand word lives in the instruction record.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn operands_are_inline(&self, instr: CodeBlockInstruction<'_>) -> bool {
        instr.operands_are_inline()
    }

    /// Borrowed schema-decoded operand view with no materialisation.
    #[must_use]
    pub fn operand_view<'a>(&'a self, instr: CodeBlockInstruction<'a>) -> OperandView<'a> {
        instr.code.wordcode().operands(instr.source)
    }

    /// One schema-typed operand.
    #[must_use]
    pub fn operand(&self, instr: CodeBlockInstruction<'_>, index: usize) -> Option<Operand> {
        self.operand_view(instr).get(index)
    }

    /// Decode one register operand.
    #[must_use]
    pub fn register(&self, instr: CodeBlockInstruction<'_>, index: usize) -> Option<u16> {
        let word = self.operand_word(instr, index)?;
        debug_assert_eq!(
            otter_bytecode::opcode_schema::operand_kind_at(instr.op, index),
            Some(otter_bytecode::opcode_schema::OperandKind::Register)
        );
        u16::try_from(word).ok()
    }

    /// Decode the common `dst, lhs, rhs` register triple.
    #[must_use]
    pub fn register3(&self, instr: CodeBlockInstruction<'_>) -> Option<(u16, u16, u16)> {
        Some((
            self.register(instr, 0)?,
            self.register(instr, 1)?,
            self.register(instr, 2)?,
        ))
    }

    /// Decode one constant-pool index operand.
    #[must_use]
    pub fn const_index(&self, instr: CodeBlockInstruction<'_>, index: usize) -> Option<u32> {
        let word = self.operand_word(instr, index)?;
        debug_assert_eq!(
            otter_bytecode::opcode_schema::operand_kind_at(instr.op, index),
            Some(otter_bytecode::opcode_schema::OperandKind::ConstIndex)
        );
        Some(word)
    }

    /// Decode one signed immediate operand.
    #[must_use]
    pub fn imm32(&self, instr: CodeBlockInstruction<'_>, index: usize) -> Option<i32> {
        let word = self.operand_word(instr, index)?;
        debug_assert_eq!(
            otter_bytecode::opcode_schema::operand_kind_at(instr.op, index),
            Some(otter_bytecode::opcode_schema::OperandKind::Imm32)
        );
        Some(word as i32)
    }

    #[inline]
    fn operand_word(&self, instr: CodeBlockInstruction<'_>, index: usize) -> Option<u32> {
        instr.word(index)
    }
}

/// One immutable, schema-verified executable function body.
///
/// Construction consumes verified compiler wordcode in logical instruction
/// coordinates. Diagnostic byte PCs follow schema widths independently of
/// the compressed module representation.
#[derive(Debug)]
pub struct CodeBlock {
    pub(crate) constructor: otter_bytecode::constructor::ConstructorSource,
    /// Global VM function id (chunk base + local table index).
    pub id: u32,
    /// Number of parameter registers at the start of the frame.
    pub param_count: u16,
    /// Total register window size: params + locals + scratch.
    pub register_count: u16,
    /// `true` when this function uses strict-mode call semantics.
    pub is_strict: bool,
    /// `true` when this function is an arrow function.
    pub(crate) is_arrow: bool,
    /// `true` when the body declares `"use asm"`: its first interpreted entry
    /// offers it to the host asm.js linker.
    pub(crate) asm_module: bool,
    /// `true` when this function is a MethodDefinition body (class
    /// or object-literal method / accessor) — never a constructor,
    /// carries no implicit `prototype` property.
    pub(crate) is_method: bool,
    /// `true` when this function declares a rest parameter.
    pub(crate) has_rest: bool,
    /// `true` when this function is async.
    pub is_async: bool,
    /// `true` when this function is a generator.
    pub is_generator: bool,
    /// `true` when this function is an async generator.
    pub is_async_generator: bool,
    /// `true` when this function is a derived-class constructor whose
    /// `this` is bound by `super(...)` (§10.2.2). Frame setup starts
    /// it in the TDZ.
    pub(crate) is_derived_constructor: bool,
    /// `true` when this function body contains an `Op::MakeFunction` or
    /// `Op::MakeClosure`.
    pub(crate) makes_function: bool,
    /// Whether an activation's `this` binding is observable: the bytecode
    /// does not declare it ignored ([`Function::ignores_this`], checked
    /// against the body). Callers skip receiver conversion otherwise.
    pub(crate) observes_this: bool,
    /// `true` when this function body needs an `arguments` object.
    pub(crate) needs_arguments: bool,
    /// Arguments object shape requested by the compiler.
    pub(crate) arguments_object_kind: ArgumentsObjectKind,
    /// `true` when this function is an ES module body.
    pub(crate) is_module: bool,
    /// Source module URL carried by frames for module resolution.
    pub(crate) module_url: otter_bytecode::CompactString,
    /// Scope descriptors of every context this function creates, indexed by
    /// `Op::CreateContext`'s scope operand. A live context names one entry by
    /// `(id, scope index)`; run-time TDZ messages and direct eval read slot
    /// names and kinds from here.
    pub(crate) scopes: Box<[std::sync::Arc<otter_bytecode::SharedScope>]>,
    /// `true` when this function's own code contains a direct eval call
    /// site, so its activation stays materialized.
    pub(crate) contains_direct_eval: bool,
    /// Runtime-internal code iterating with intrinsic algorithms
    /// (see [`otter_bytecode::Function::primordial_iteration`]).
    pub(crate) primordial_iteration: bool,
    /// Isolate-local execution metadata over the shared canonical wordcode.
    pub code: ExecutableCode,
    /// Function-specific handlers and any extra exceptional block starts.
    control_flow: ExceptionTable,
    /// Address-stable entered-opcode attempts; policy and native code retain
    /// this same allocation, never a copied execution ledger.
    source_work: Arc<crate::native_abi::SourceWork>,
    /// Only synthetic backend fixtures can override canonical byte offsets.
    fixture_pcs: Box<[u32]>,
    _lease: ResourceLease,
}

/// `FUNCTION_CALL_*` bits of an admitted bytecode function: exactly the
/// bits [`CodeBlock::call_flags`] reports once its body is built, so module
/// linking publishes them without building it.
pub(crate) fn bytecode_call_flags(function: &Function) -> u32 {
    call_flags(
        function.is_strict,
        function.is_arrow,
        function.is_method,
        !function.ignores_this,
        function.is_derived_constructor,
        function.is_async || function.is_generator || function.is_async_generator,
    )
}

const fn call_flags(
    is_strict: bool,
    is_arrow: bool,
    is_method: bool,
    observes_this: bool,
    is_derived_constructor: bool,
    suspendable: bool,
) -> u32 {
    use crate::native_abi::{
        FUNCTION_CALL_CONSTRUCTIBLE, FUNCTION_CALL_DERIVED_CONSTRUCTOR, FUNCTION_CALL_LEXICAL_THIS,
        FUNCTION_CALL_NO_RECEIVER_CONVERSION, FUNCTION_CALL_SUSPENDABLE,
    };
    let mut flags = 0;
    if is_strict || is_arrow || !observes_this {
        flags |= FUNCTION_CALL_NO_RECEIVER_CONVERSION;
    }
    if is_derived_constructor {
        flags |= FUNCTION_CALL_DERIVED_CONSTRUCTOR;
    }
    if !is_arrow && !is_method && !suspendable {
        flags |= FUNCTION_CALL_CONSTRUCTIBLE;
    }
    if suspendable {
        flags |= FUNCTION_CALL_SUSPENDABLE;
    }
    if is_arrow {
        flags |= FUNCTION_CALL_LEXICAL_THIS;
    }
    flags
}

impl CodeBlock {
    /// Immutable call flags of this function, the `FUNCTION_CALL_*` bits
    /// its [`crate::native_abi::FunctionEntryCell`] publishes: receiver
    /// conversion, derived constructor, `[[Construct]]`, suspendable body and
    /// lexical `this`.
    /// The call trampoline and every generated call entry bind by these bits.
    #[must_use]
    pub fn call_flags(&self) -> u32 {
        call_flags(
            self.is_strict,
            self.is_arrow,
            self.is_method,
            self.observes_this,
            self.is_derived_constructor,
            self.is_async || self.is_generator || self.is_async_generator,
        )
    }

    fn from_verified_bytecode(
        function: &Function,
        proof: &VerifiedFunction,
        module_url: &str,
        property_ic_site_base: u32,
        account: &ResourceAccount,
    ) -> Result<Self, ResourceError> {
        let register_count = proof.register_count();
        let module_url = if function.module_url.is_empty() {
            module_url
        } else {
            &function.module_url
        };
        let requested = (std::mem::size_of::<Self>() as u64)
            .saturating_add(FeedbackVector::storage_bytes(&function.code))
            .saturating_add(ExceptionTable::storage_bytes(
                &function.code,
                &function.handlers,
            ))
            .saturating_add(proof.constructor().retained_bytes())
            .saturating_add(allocation::scopes_bytes(
                function.scopes.iter(),
                allocation::scope_copy_bytes,
            ))
            .saturating_add(allocation::text_bytes(module_url));
        let mut lease = account.reserve_exact(ResourceClass::SourceModuleBytes, requested)?;
        let code = ExecutableCode::new(FeedbackVector::new(
            &function.code,
            property_ic_site_base,
            &mut lease,
        )?);
        let control_flow = ExceptionTable::new(&function.code, &function.handlers, &mut lease)?;
        let module_url = allocation::try_text(module_url, &mut lease)?;
        let scopes = allocation::try_scopes(function.scopes.iter(), &mut lease)?;
        let observes_this = !function.ignores_this;
        let mut body = Self {
            _lease: lease,
            id: function.id,
            constructor: proof.constructor().clone(),
            makes_function: function.code.facts().makes_function,
            observes_this,
            param_count: function.param_count,
            register_count,
            is_strict: function.is_strict,
            is_arrow: function.is_arrow,
            asm_module: function.asm_module,
            is_method: function.is_method,
            has_rest: function.has_rest,
            is_derived_constructor: function.is_derived_constructor,
            is_async: function.is_async,
            is_generator: function.is_generator,
            is_async_generator: function.is_async_generator,
            needs_arguments: function.needs_arguments,
            arguments_object_kind: function.arguments_object_kind,
            is_module: function.is_module,
            module_url,
            scopes,
            contains_direct_eval: function.contains_direct_eval,
            primordial_iteration: function.primordial_iteration,
            code,
            control_flow,
            source_work: Arc::new(crate::native_abi::SourceWork::new(account)?),
            fixture_pcs: Box::default(),
        };
        body._lease
            .resize((std::mem::size_of::<Self>() as u64).saturating_add(body.retained_bytes()))?;
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use otter_bytecode::{BytecodeModule, Instruction, SourceKind};

    fn function(mut code: Vec<Instruction>) -> Function {
        // Size the register window to the operands the test actually uses, so
        // the build-time register verifier accepts these hand-written bodies.
        let mut max_register = 0u32;
        for instruction in &code {
            for index in 0..instruction.operands.len() {
                let access =
                    otter_bytecode::opcode_schema::register_access_at(instruction.op, index);
                if access == otter_bytecode::opcode_schema::RegisterAccess::None {
                    continue;
                }
                let register = match instruction.operands[index] {
                    Operand::Register(value) => u32::from(value),
                    Operand::Imm32(value) => u32::try_from(value).unwrap_or(0),
                    Operand::ConstIndex(value) => value,
                };
                max_register = max_register.max(register + u32::from(access.width()));
            }
        }
        code.push(Instruction {
            pc: code.len() as u32,
            op: Op::ReturnUndefined,
            operands: Vec::new(),
        });
        Function {
            id: 0,
            name: "exec-test".into(),
            locals: u16::try_from(max_register).expect("test register index fits the window"),
            code: code.into(),
            ..Function::default()
        }
    }

    fn module(function: Function) -> BytecodeModule {
        BytecodeModule {
            module: "exec-test".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![function],
            constants: (0..8)
                .map(|index| otter_bytecode::Constant::String {
                    utf16: format!("name-{index}").encode_utf16().collect(),
                })
                .collect(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    #[test]
    fn shared_scope_index_is_admitted_before_a_body_is_published() {
        use otter_bytecode::{ScopeDescriptor, ScopeKind, SharedScope, SlotDescriptor, SlotKind};
        let mut source = function(vec![]);
        source.scopes.push(ScopeDescriptor {
            kind: ScopeKind::Body,
            flags: Default::default(),
            slots: (0..64)
                .map(|i| SlotDescriptor {
                    name: format!("v{i}").into(),
                    kind: SlotKind::Let,
                    exported: false,
                })
                .collect(),
        });
        let reference = ExecutableModule::from_bytecode(&module(source));
        let table = reference._table_lease.amount();
        let shared_bytes = (size_of::<Arc<SharedScope>>()
            + size_of::<SharedScope>()
            + 2 * size_of::<usize>()
            + 64 * (size_of::<SlotDescriptor>() + size_of::<u16>()))
            as u64;
        let minimum = size_of::<CodeBlock>() as u64 + shared_bytes;
        let limit = table + minimum - 1;
        let class = ResourceClass::SourceModuleBytes;
        let account = ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(class, limit)
                .build(),
        );
        let bounded =
            ExecutableModule::lazy(reference.bytecode.clone(), None, &[], &account).unwrap();
        for attempt in 1..=2 {
            assert!(matches!(bounded.function_slot(0),
                Err(ResourceError::Exhausted{class:ResourceClass::SourceModuleBytes,requested,in_use,..}) if requested>=minimum && in_use==table));
            assert!(bounded.functions[0].get().is_none());
            let snapshot = account.snapshot();
            let usage = snapshot.get(class);
            assert_eq!(
                (usage.current(), usage.peak(), usage.rejections()),
                (table, table, attempt)
            );
        }
        drop(bounded);
        assert_eq!(account.snapshot().get(class).current(), 0);
    }

    #[test]
    fn number_annotation_seeds_only_unrecorded_arithmetic() {
        let mut hinted = function(vec![
            Instruction {
                pc: 0,
                op: Op::Add,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            },
            Instruction {
                pc: 1,
                op: Op::Mul,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            },
        ]);
        hinted.number_hint_sites = vec![0];
        let context =
            crate::ExecutionContext::from_module(module(hinted), Default::default()).unwrap();
        let code_block = context.exec_function(0).expect("function");

        // The unrecorded hinted site reads as numeric, so the optimizing tier
        // lowers it under a guard instead of treating it as unreachable.
        let snapshot = context.jit_compile_snapshot(0).unwrap();
        assert!(snapshot.feedback_at(0).is_numeric_only());
        assert!(!snapshot.feedback_at(0).is_int32_only());
        // An unhinted site keeps reporting that it never executed.
        assert!(snapshot.feedback_at(1).is_unseen());

        // A real observation supersedes the annotation, including the
        // narrower `int32` case the annotation cannot express.
        code_block
            .feedback_at(0)
            .expect("arith cell")
            .record_arith(Value::number_i32(1), Value::number_i32(2));
        let snapshot = context.jit_compile_snapshot(0).unwrap();
        assert!(snapshot.feedback_at(0).is_int32_only());
    }

    #[test]
    fn jit_snapshot_publishes_typed_closure_call_layout() {
        let executable = ExecutableModule::from_bytecode(&module(function(Vec::new())));
        let function = executable.function_arc(0).expect("function");
        let snapshot = function.jit_compile_snapshot(None);
        let gc_header_bytes = otter_gc::header::HEADER_SIZE as u32;

        assert_eq!(
            snapshot.closure_call_layout,
            crate::jit::JitClosureCallLayout {
                function_id_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_FUNCTION_ID_OFFSET as u32,
                flags_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_CALL_FLAGS_OFFSET as u32,
                context_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_CONTEXT_OFFSET as u32,
                bound_this_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_BOUND_THIS_OFFSET as u32,
                bound_new_target_byte: gc_header_bytes
                    + crate::closure::CLOSURE_BODY_BOUND_NEW_TARGET_OFFSET as u32,
                bound_this_flag: crate::closure::CLOSURE_CALL_FLAG_BOUND_THIS,
                bound_new_target_flag: crate::closure::CLOSURE_CALL_FLAG_BOUND_NEW_TARGET,
                runtime_setup_flags: crate::closure::CLOSURE_CALL_RUNTIME_SETUP_FLAGS,
                rare_byte: gc_header_bytes + crate::closure::CLOSURE_BODY_RARE_OFFSET as u32,
                map_byte: gc_header_bytes,
                own_props_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_OWN_PROPS_OFFSET as u32,
                prototype_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_PROTOTYPE_OFFSET as u32,
                constructor_layouts_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_CONSTRUCTOR_LAYOUTS_OFFSET as u32,
                prototype_ordinary_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_PROTOTYPE_ORDINARY_OFFSET as u32,
                instanceof_cached_byte: gc_header_bytes
                    + crate::closure_construct::CLOSURE_RARE_INSTANCEOF_CACHED_OFFSET as u32,
            }
        );
    }

    #[test]
    fn jit_snapshot_publishes_property_semantic_guard_layout() {
        let executable = ExecutableModule::from_bytecode(&module(function(Vec::new())));
        let function = executable.function_arc(0).expect("function");
        let snapshot = function.jit_compile_snapshot(None);
        let header = otter_gc::header::HEADER_SIZE as u32;

        assert_eq!(
            snapshot.shape_state_byte,
            header + crate::object::SHAPE_BODY_STATE_OFFSET as u32
        );
        assert_eq!(
            snapshot.shape_inline_capacity_byte,
            otter_gc::header::HEADER_SIZE as u32
                + crate::object::SHAPE_BODY_INLINE_CAPACITY_OFFSET as u32
        );
        assert_eq!(
            snapshot.object_exotic_handle_byte,
            header + crate::object::OBJECT_BODY_EXOTIC_HANDLE_OFFSET as u32
        );
    }

    #[test]
    fn register_triples_stay_inline() {
        let function = function(vec![Instruction {
            pc: 99,
            op: Op::Add,
            operands: vec![
                Operand::Register(0),
                Operand::Register(1),
                Operand::Register(2),
            ],
        }]);
        let module = module(function);

        let executable = ExecutableModule::from_bytecode(&module);
        let function = executable.function(0).unwrap();
        let instr = function.code.get(0).unwrap();

        assert_eq!(function.op(instr), Op::Add);
        assert!(function.operands_are_inline(instr));
        assert_eq!(std::mem::size_of::<otter_bytecode::WordInstruction>(), 12);
        assert!(
            function
                .code
                .wordcode()
                .shares_storage(&executable.bytecode.functions[0].code)
        );
        assert_eq!(function.register(instr, 0), Some(0));
        assert_eq!(function.register(instr, 1), Some(1));
        assert_eq!(function.register(instr, 2), Some(2));
        assert_eq!(function.register(instr, 3), None);
        assert_eq!(
            function.operands(instr).as_slice(),
            &[
                Operand::Register(0),
                Operand::Register(1),
                Operand::Register(2)
            ]
        );
    }

    #[test]
    fn schema_accessors_round_trip_full_word_payloads() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(
            Op::LoadInt32,
            &[Operand::Register(60000), Operand::Imm32(i32::MIN)],
        );
        builder.push(
            Op::LoadNumber,
            &[Operand::Register(7), Operand::ConstIndex(u32::MAX)],
        );
        let mut wordcode = builder.finish();
        let account = ResourceAccount::default();
        wordcode.admit_storage(&account).unwrap();
        let feedback = crate::feedback::FeedbackVector::for_fixture(&wordcode, 0);
        let code = ExecutableCode::new(feedback);
        let load_int = code.get(0).unwrap();
        let load_number = code.get(1).unwrap();

        assert_eq!(load_int.reg(0), 60000);
        assert_eq!(load_int.imm(1), i32::MIN);
        assert_eq!(load_number.reg(0), 7);
        assert_eq!(load_number.const_word(1), u32::MAX);
    }

    #[test]
    fn long_variadic_operands_use_shared_wordcode_table() {
        let operands = vec![
            Operand::Register(0),
            Operand::Register(1),
            Operand::ConstIndex(2),
            Operand::Register(2),
            Operand::Register(3),
        ];
        let function = function(vec![Instruction {
            pc: 7,
            op: Op::Call,
            operands: operands.clone(),
        }]);
        let module = module(function);

        let executable = ExecutableModule::from_bytecode(&module);
        let function = executable.function(0).unwrap();
        let instr = function.code.get(0).unwrap();

        assert_eq!(function.op(instr), Op::Call);
        assert!(!function.operands_are_inline(instr));
        assert_eq!(function.register(instr, 0), Some(0));
        assert_eq!(function.register(instr, 1), Some(1));
        assert_eq!(function.const_index(instr, 2), Some(2));
        assert_eq!(function.register(instr, 3), Some(2));
        assert_eq!(function.register(instr, 4), Some(3));
        assert_eq!(function.register(instr, 5), None);
        assert_eq!(function.operands(instr).as_slice(), operands.as_slice());
    }

    #[test]
    fn long_fixed_operands_use_shared_wordcode_overflow() {
        let operands = vec![
            Operand::Register(0),
            Operand::Register(1),
            Operand::Register(2),
            Operand::Register(3),
            Operand::Register(4),
        ];
        let function = function(vec![Instruction {
            pc: 0,
            op: Op::MakeClass,
            operands: operands.clone(),
        }]);
        let executable = ExecutableModule::from_bytecode(&module(function));
        let function = executable.function(0).unwrap();
        let instr = function.code.get(0).unwrap();

        assert!(!function.operands_are_inline(instr));
        assert_eq!(function.operands(instr).as_slice(), operands.as_slice());
    }

    #[test]
    fn only_cache_owning_property_ops_get_dense_ic_sites() {
        let function = function(vec![
            Instruction {
                pc: 0,
                op: Op::LoadProperty,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(0),
                ],
            },
            Instruction {
                pc: 1,
                op: Op::StoreProperty,
                operands: vec![
                    Operand::Register(1),
                    Operand::ConstIndex(0),
                    Operand::Register(0),
                    Operand::Register(2),
                ],
            },
            Instruction {
                pc: 2,
                op: Op::HasProperty,
                operands: vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            },
        ]);
        let module = module(function);

        let executable = ExecutableModule::from_bytecode(&module);
        let function = executable.function(0).unwrap();

        assert_eq!(executable.property_ic_site_end(), 2);
        assert_eq!(function.code.get(0).unwrap().property_ic_site(), Some(0));
        assert_eq!(function.code.get(1).unwrap().property_ic_site(), Some(1));
        assert_eq!(function.code.get(2).unwrap().property_ic_site(), None);
    }

    #[test]
    fn jit_snapshot_reuses_codeblock_instruction_metadata() {
        let function = function(vec![
            Instruction {
                pc: 0,
                op: Op::LoadProperty,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(7),
                ],
            },
            Instruction {
                pc: 1,
                op: Op::Add,
                operands: vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(3),
                ],
            },
        ]);
        let module = module(function);

        let executable = ExecutableModule::from_bytecode(&module);
        let block = executable.function_arc(0).unwrap();
        let view = block.jit_compile_snapshot(None);

        assert_eq!(view.code_block.id, 0);
        assert!(Arc::ptr_eq(&view.code_block, &block));
        assert_eq!(view.instructions.len(), 3);
        assert_eq!(view.instructions[0].op(&view.code_block), Op::LoadProperty);
        assert_eq!(view.instructions[0].byte_pc, 0);
        assert_eq!(
            view.instructions[0].property_ic_site(&view.code_block),
            Some(0)
        );
        assert_eq!(
            view.code_block
                .operands(view.instructions[0].resolve(&view.code_block))
                .as_slice(),
            &[
                Operand::Register(0),
                Operand::Register(1),
                Operand::ConstIndex(7),
            ]
        );
        assert_eq!(view.instructions[1].op(&view.code_block), Op::Add);
        assert_eq!(
            view.instructions[1].property_ic_site(&view.code_block),
            None
        );
        assert!(std::ptr::eq::<otter_bytecode::WordInstruction>(
            view.instructions[0].resolve(&view.code_block).source,
            block.code.get(0).unwrap().source
        ));
    }

    #[test]
    fn builder_assigns_ic_sites_and_carries_variadic_operands() {
        let function = function(vec![
            Instruction {
                pc: 0,
                op: Op::LoadProperty,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(0),
                ],
            },
            Instruction {
                pc: 1,
                op: Op::Call,
                operands: vec![
                    Operand::Register(2),
                    Operand::Register(3),
                    Operand::ConstIndex(1),
                    Operand::Register(5),
                ],
            },
        ]);
        let module = module(function);

        let executable = ExecutableModule::from_bytecode(&module);
        assert_eq!(executable.functions.len(), 1);
        assert!(
            executable.functions[0].get().is_none(),
            "built on first use"
        );
        let exec_fn = executable.function(0).unwrap();
        assert_eq!(exec_fn.code.len(), 3);
        assert_eq!(executable.property_ic_site_end(), 1);
        assert_eq!(
            exec_fn.operands(exec_fn.code.get(1).unwrap()).as_slice(),
            &[
                Operand::Register(2),
                Operand::Register(3),
                Operand::ConstIndex(1),
                Operand::Register(5)
            ]
        );
    }

    #[test]
    #[should_panic(expected = "invalid Call wordcode operands")]
    fn wordcode_builder_rejects_unverified_variadic_layout() {
        let function = function(vec![Instruction {
            pc: 0,
            op: Op::Call,
            operands: vec![
                Operand::Register(0),
                Operand::Register(1),
                Operand::ConstIndex(2),
                Operand::Register(2),
            ],
        }]);

        let _ = ExecutableModule::from_bytecode(&module(function));
    }
}

//! Isolate-local execution context handles.
//!
//! A queued JS job must know which compiled code table owns its
//! callback. Production engines get that from their internal
//! function / realm / module records; Otter keeps the same boundary
//! explicit with this small handle.
//!
//! # Contents
//!
//! - [`ExecutionContext`] — cloneable VM-owned dispatch context.
//! - [`ResolvedFunction`] — owning chunk and validated index for one lookup.
//! - [`OwnerCache`] — bounded foreign chunk lookup.
//! - [`CallFeedbackStats`] — owned diagnostic summary of retained call sites.
//!
//! # Invariants
//! - Resolving a lazy record whose body is compiled reaches the body's
//!   chunk; that chunk resolves the record's id as its function 0.
//! - Host schedulers never receive an [`ExecutionContext`]. They
//!   only see opaque tokens and wake the isolate.
//! - JS-visible work queued inside the VM carries its context with
//!   the job, so dispatch never depends on ambient runtime state.
//! - The bytecode module is an implementation detail of the
//!   context. Callers use narrow accessors for function-table,
//!   constant-pool, and module-resolution reads.
//! - One context owns one live chunk payload in the interpreter's shared
//!   [`crate::code_space::CodeSpace`]. Table reads are chunk-local; callers
//!   resolve a foreign function id to its owning context before reading.
//! - Source labels resolve only within that payload's immutable registry.
//!   Compiled functions with validated ranges use that text when the
//!   bytecode carries no separate source snapshot.
//!
//! # See also
//!
//! - [`crate::code_space`]
//! - [`crate::microtask`]
//! - [`crate::timers`]
//! - [`crate::dynamic_import`]

mod owner_cache;
pub(crate) use owner_cache::OwnerCache;

use otter_bytecode::{BytecodeModule, Constant, Function, ModuleInit};
use std::borrow::Cow;
use std::sync::Arc;

use crate::code_space::{ChunkPayload, ChunkResolution, CodeSpace};
use crate::executable::{CodeBlock, ExecutableModule};
use crate::property_atom::AtomizedPropertyKey;

/// Resolution selects a chunk and its local slot together, including for
/// aliases. Reading immutable source metadata never admits executable code.
pub(crate) struct ResolvedFunction<'a> {
    pub(crate) owner: Cow<'a, ExecutionContext>,
    local: u32,
}

impl ResolvedFunction<'_> {
    pub(crate) fn source(&self) -> &Function {
        &self.owner.payload.module.functions[self.local as usize]
    }

    pub(crate) fn source_text(&self) -> Option<&str> {
        self.owner.source_text(self.source())
    }

    pub(crate) fn scope(
        &self,
        index: u16,
    ) -> Result<&Arc<otter_bytecode::SharedScope>, crate::VmError> {
        self.source()
            .scopes
            .get(usize::from(index))
            .ok_or(crate::VmError::InvalidOperand)
    }

    pub(crate) fn body(&self) -> Result<Option<&CodeBlock>, otter_resource::ResourceError> {
        Ok(self.owner.body_at(self.local)?.map(Arc::as_ref))
    }

    pub(crate) fn publish_lazy_body(&self, base: u32) {
        self.owner.payload.executable.set_forward(self.local, base);
    }
}

/// Owned snapshot of bounded ordinary-call feedback in one execution context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallFeedbackStats {
    /// Retained observations across mono/poly sites; megamorphic sites saturate.
    pub retained_observations: u64,
    /// Sites retaining exactly one target.
    pub monomorphic_sites: u64,
    /// Sites retaining multiple bounded targets.
    pub polymorphic_sites: u64,
    /// Sites whose bounded target population saturated.
    pub megamorphic_sites: u64,
}

/// Typed failure to resolve a global function id to a live chunk context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FunctionResolutionError {
    /// The id belonged to a linked range whose payload was reclaimed.
    Evicted {
        function_id: u32,
        function_base: u32,
        function_count: u32,
    },
    /// No linked chunk ever covered this id.
    Unlinked { function_id: u32 },
}

/// Cloneable dispatch context for VM-owned JS jobs.
#[derive(Clone)]
pub struct ExecutionContext {
    payload: Arc<ChunkPayload>,
    /// First global function id owned by this chunk. Function-table
    /// lookups subtract this before indexing; ids below the base or
    /// past the table belong to sibling chunks in `space`.
    function_base: u32,
    /// Shared registry of every chunk linked into the owning
    /// interpreter. Foreign function ids (closures escaped from
    /// `eval` / `new Function` / other scripts) resolve through it.
    space: Arc<CodeSpace>,
}

impl std::fmt::Debug for ExecutionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionContext")
            .field("module", &self.payload.module.module)
            .field("function_base", &self.function_base())
            .finish_non_exhaustive()
    }
}

impl ExecutionContext {
    /// Build a context from an owned bytecode module, linked into a
    /// fresh single-chunk code space. Embedders that execute several
    /// modules on one interpreter must use
    /// [`crate::Interpreter::link_module`] instead so all chunks share
    /// one function-id space.
    ///
    /// # Errors
    /// Returns [`crate::BytecodeLinkError`] before constructing a context when
    /// the module is malformed.
    pub fn from_module(
        module: BytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<Self, crate::BytecodeLinkError> {
        Arc::new(CodeSpace::default()).link_module(
            module,
            sources,
            &otter_resource::ResourceAccount::default(),
        )
    }

    /// Build a standalone context from decoded/cache bytecode while retaining
    /// its mandatory verification proof through executable construction.
    /// Embedders that execute several modules on one interpreter should use
    /// [`crate::Interpreter::link_verified_module`] so their function ids share
    /// one code space.
    ///
    /// # Errors
    /// Returns [`crate::BytecodeLinkError`] before constructing a context when
    /// the retained proof cannot fit the fresh code space.
    pub fn from_verified_module(
        module: otter_bytecode::VerifiedBytecodeModule,
        sources: crate::source_registry::SourceRegistry,
    ) -> Result<Self, crate::BytecodeLinkError> {
        Arc::new(CodeSpace::default()).link_verified_module(
            module,
            sources,
            &otter_resource::ResourceAccount::default(),
        )
    }

    /// Retain the linked payload and its namespace for a dispatch extent.
    #[must_use]
    pub(crate) fn from_chunk_payload(
        payload: Arc<ChunkPayload>,
        function_base: u32,
        space: Arc<CodeSpace>,
    ) -> Self {
        Self {
            payload,
            function_base,
            space,
        }
    }

    /// Resolve this chunk's property-name atoms against an isolate's interner.
    ///
    /// A chunk is linked with no atom ids; the interpreter that links it (or
    /// adopts its code space) publishes the ids, so every id a running isolate
    /// sees comes from that isolate's interner.
    pub(crate) fn resolve_atoms(&self, names: &mut crate::property_atom::NameInterner) {
        self.payload.atoms.resolve(names);
    }

    /// First global function id owned by this chunk.
    #[must_use]
    pub(crate) fn function_base(&self) -> u32 {
        self.function_base
    }

    /// This chunk's admitted functions in id order; their headers are
    /// admitted, their bodies verify on first use.
    pub(crate) fn linked_functions(&self) -> &[Function] {
        &self.payload.module.functions
    }

    /// Stable cache key prefix for constant-pool values owned by this linked
    /// chunk. Separately linked standalone modules can both start at function
    /// id zero, so constant caches must key by the shared module allocation
    /// rather than by function id alone.
    #[must_use]
    pub(crate) fn constant_cache_key(&self, idx: u32) -> (usize, u32) {
        (Arc::as_ptr(&self.payload.module) as usize, idx)
    }

    /// Shared code-space registry this chunk was linked into.
    #[must_use]
    pub(crate) fn space(&self) -> &Arc<CodeSpace> {
        &self.space
    }

    /// On a miss, continue with the forwarded id when this chunk already
    /// knows it. The defining chunk need not be woken a second time.
    #[inline]
    fn local_entry(&self, id: u32) -> Result<ResolvedFunction<'_>, u32> {
        let local = self.local_function_index(id).ok_or(id)?;
        if let Some(body) = self.payload.executable.forward(local) {
            return Err(body);
        }
        Ok(ResolvedFunction {
            owner: Cow::Borrowed(self),
            local,
        })
    }

    pub(crate) fn resolves_locally(&self, function_id: u32) -> bool {
        self.local_entry(function_id).is_ok()
    }

    /// Ordinary chunks already own their tables. A lazy body reaches the
    /// defining module in one directory access, regardless of nesting.
    #[must_use]
    pub(crate) fn module_owner(&self) -> Cow<'_, ExecutionContext> {
        if let Some(link) = self.payload.executable.lazy_link
            && let ChunkResolution::Live {
                function_base,
                payload,
            } = self.space.resolve_module(link)
        {
            return Cow::Owned(Self::from_chunk_payload(
                payload,
                function_base,
                Arc::clone(&self.space),
            ));
        }
        Cow::Borrowed(self)
    }

    /// Resolve the context owning `function_id`: this chunk on the hot
    /// in-chunk path, otherwise an owned context for the matching live sibling.
    /// Evicted and never-linked ids remain distinct typed failures.
    pub(crate) fn for_function(
        &self,
        function_id: u32,
    ) -> Result<Cow<'_, ExecutionContext>, FunctionResolutionError> {
        self.resolve_function(function_id).map(|entry| entry.owner)
    }

    pub(crate) fn resolve_function(
        &self,
        id: u32,
    ) -> Result<ResolvedFunction<'_>, FunctionResolutionError> {
        self.local_entry(id)
            .or_else(|target| Self::resolve_in(&self.space, target))
    }

    pub(crate) fn for_function_in(
        space: &Arc<CodeSpace>,
        function_id: u32,
    ) -> Result<Self, FunctionResolutionError> {
        Self::resolve_in(space, function_id).map(|entry| entry.owner.into_owned())
    }

    /// Follow lazy links in the selected namespace. The destination's
    /// local slot is independent of the id used to call the original record.
    fn resolve_in<'a>(
        space: &Arc<CodeSpace>,
        mut function_id: u32,
    ) -> Result<ResolvedFunction<'a>, FunctionResolutionError> {
        loop {
            match space.resolve_chunk(function_id) {
                ChunkResolution::Live {
                    function_base,
                    payload,
                } => {
                    let local = function_id - function_base;
                    if let Some(body) = payload.executable.forward(local) {
                        function_id = body;
                        continue;
                    }
                    return Ok(ResolvedFunction {
                        owner: Cow::Owned(Self::from_chunk_payload(
                            payload,
                            function_base,
                            Arc::clone(space),
                        )),
                        local,
                    });
                }
                ChunkResolution::Evicted {
                    function_base,
                    function_count,
                } => {
                    return Err(FunctionResolutionError::Evicted {
                        function_id,
                        function_base,
                        function_count,
                    });
                }
                ChunkResolution::Unlinked => {
                    return Err(FunctionResolutionError::Unlinked { function_id });
                }
            }
        }
    }

    /// Translate a global function id to this chunk's local table
    /// index.
    #[inline]
    fn local_function_index(&self, function_id: u32) -> Option<u32> {
        if let Some(local) = function_id.checked_sub(self.function_base)
            && (local as usize) < self.payload.module.functions.len()
        {
            return Some(local);
        }
        (self.payload.executable.alias() == Some(function_id)).then_some(0)
    }

    /// A linked lazy body answers to the creating chunk's original id.
    /// A frame reserved before that publication may still have the old size.
    pub(crate) fn is_linked_lazy_body(&self, function_id: u32) -> bool {
        self.payload.executable.alias() == Some(function_id)
    }

    /// Source texts of this chunk.
    #[must_use]
    pub(crate) fn sources(&self) -> &crate::source_registry::SourceRegistry {
        &self.payload.sources
    }

    /// Canonical source URLs available to this chunk, in URL order.
    pub fn source_urls(&self) -> impl Iterator<Item = &str> {
        self.sources().entries().map(|(url, _, _)| url)
    }

    /// This chunk's admitted bytecode module.
    #[must_use]
    pub(crate) fn linked_module(&self) -> &otter_bytecode::BytecodeModule {
        &self.payload.module
    }

    /// Synthetic bytecode module name.
    #[must_use]
    pub fn module_name(&self) -> &str {
        &self.payload.module.module
    }

    /// Read immutable source belonging to this exact linked chunk.
    /// Callers resolve foreign function IDs before using this accessor.
    #[must_use]
    pub(crate) fn source(&self, module_url: &str) -> Option<&crate::source_registry::ModuleSource> {
        self.payload.sources.get(module_url)
    }

    /// Entry function for a script/module turn.
    #[must_use]
    pub fn main(&self) -> &Function {
        self.payload.module.main()
    }

    /// Shared executable chunk this context runs, for identity comparisons.
    #[must_use]
    pub(crate) fn executable_module(&self) -> &Arc<ExecutableModule> {
        &self.payload.executable
    }

    /// Entry executable function for a script/module turn.
    #[must_use]
    pub(crate) fn exec_main(&self) -> &CodeBlock {
        self.payload
            .executable
            .function(0)
            .expect("bytecode modules always carry main function 0")
    }

    /// Tagged-template site descriptor (§13.2.8.4).
    #[must_use]
    pub fn template_site(&self, idx: u32) -> Option<&otter_bytecode::TemplateSite> {
        self.payload.module.template_sites.get(idx as usize)
    }

    /// Resolve a tagged-template site in the chunk that owns `function_id`.
    ///
    /// Compiled frames may re-enter through an ambient sibling context, while
    /// template-site indices remain local to the frame's owning chunk.
    #[must_use]
    pub(crate) fn template_site_for_function(
        &self,
        function_id: u32,
        idx: u32,
    ) -> Option<&otter_bytecode::TemplateSite> {
        self.local_function_index(function_id)?;
        self.payload.module.template_sites.get(idx as usize)
    }

    /// Return the stable linked-chunk base that owns `function_id`.
    #[must_use]
    pub(crate) fn function_base_for_function(&self, function_id: u32) -> Option<u32> {
        self.local_function_index(function_id)
            .map(|_| self.function_base)
    }

    /// Module initialization records for linked module graphs.
    #[must_use]
    pub fn module_inits(&self) -> &[ModuleInit] {
        &self.payload.module.module_inits
    }

    /// Function-table lookup by global VM function id in this context's chunk.
    /// Callers holding a foreign id must use [`Self::for_function`] first.
    #[must_use]
    pub fn function(&self, function_id: u32) -> Option<&Function> {
        let local = self.local_function_index(function_id)?;
        self.payload.module.functions.get(local as usize)
    }

    /// §20.2.3.5 [[SourceText]] for a function: its validated range
    /// sliced from this chunk's shared source snapshot.
    #[must_use]
    pub fn function_source_text(&self, function_id: u32) -> Option<&str> {
        self.source_text(self.function(function_id)?)
    }

    fn source_text(&self, function: &Function) -> Option<&str> {
        let module = &self.payload.module;
        let (start, end) = function.source_text_range?;
        let source = module.function_source.as_deref().or_else(|| {
            let url = if function.module_url.is_empty() {
                module.module.as_str()
            } else {
                function.module_url.as_str()
            };
            self.payload.sources.get(url).map(|source| source.text())
        })?;
        source.get(start as usize..end as usize)
    }

    /// Executable lookup by global VM function id in this context's chunk.
    #[inline]
    #[must_use]
    pub(crate) fn exec_function(&self, function_id: u32) -> Option<&CodeBlock> {
        let local = self.local_function_index(function_id)?;
        self.payload.executable.function(local)
    }

    /// Whether `function_id` resolves here to a lazy record, whose slot
    /// holds the placeholder body: a compiler thread meets one when call
    /// feedback named the target before the mutator linked its body.
    pub(crate) fn is_lazy_record(&self, function_id: u32) -> bool {
        self.local_function_index(function_id)
            .is_some_and(|local| self.payload.executable.is_lazy_record(local))
    }

    /// The single admitted body for an executable entry. A lazy placeholder
    /// has no body until its forward points to the compiled chunk. Admission
    /// failures retain their resource class and byte counts for the mutator.
    pub(crate) fn body_slot(
        &self,
        function_id: u32,
    ) -> Result<Option<&Arc<CodeBlock>>, otter_resource::ResourceError> {
        let Some(local) = self.local_function_index(function_id) else {
            return Ok(None);
        };
        self.body_at(local)
    }

    fn body_at(
        &self,
        local: u32,
    ) -> Result<Option<&Arc<CodeBlock>>, otter_resource::ResourceError> {
        let executable = &self.payload.executable;
        if executable.is_lazy_record(local) {
            return Ok(None);
        }
        executable.function_slot(local)
    }

    /// Optional compiler probes can decline on a missing body or a resource refusal.
    pub(crate) fn compiled_function(&self, function_id: u32) -> Option<&CodeBlock> {
        self.body_slot(function_id).ok().flatten().map(Arc::as_ref)
    }

    pub(crate) fn code_block_arc(&self, function_id: u32) -> Option<std::sync::Arc<CodeBlock>> {
        let local = self.local_function_index(function_id)?;
        self.payload.executable.function_arc(local)
    }

    /// Build an owned JIT compile-input snapshot for a global VM function id.
    ///
    /// The returned DTO carries rewritten byte-PC branch deltas and dense
    /// property-IC site ids, matching the interpreter's executable view without
    /// exposing mutable VM execution state. It is safe to retain across nested
    /// compilation and moving collection: all heap identities are pinned
    /// offsets, permanent cells, or address-stable traced-cell addresses, never
    /// an untraced moving `Value` or GC handle.
    #[must_use]
    pub fn jit_compile_snapshot(&self, function_id: u32) -> Option<crate::jit::JitCompileSnapshot> {
        let body = self.body_slot(function_id).ok()??;
        body.code.prepare_tier_feedback().ok()?;
        Some(body.jit_compile_snapshot(Some(self)))
    }

    /// One past the highest dense named-property IC site id used by
    /// this chunk. The range remains globally unique for generated property
    /// cells and method-only feedback identities.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn property_ic_site_end(&self) -> usize {
        self.payload.executable.property_ic_site_end() as usize
    }

    /// Summarize bounded ordinary-call feedback without exposing VM cells.
    #[must_use]
    pub fn call_feedback_stats(&self) -> CallFeedbackStats {
        let mut stats = CallFeedbackStats::default();
        for local_index in 0..self.payload.module.functions.len() {
            let Some(function) = self.payload.executable.function(local_index as u32) else {
                continue;
            };
            for instruction_index in 0..function.code.len() {
                match function.call_distribution_at(instruction_index) {
                    Some(crate::feedback::CallSiteDistribution::Mono(target)) => {
                        stats.monomorphic_sites += 1;
                        stats.retained_observations += u64::from(target.hits);
                    }
                    Some(crate::feedback::CallSiteDistribution::Poly(targets)) => {
                        stats.polymorphic_sites += 1;
                        stats.retained_observations += targets
                            .iter()
                            .map(|target| u64::from(target.hits))
                            .sum::<u64>();
                    }
                    Some(crate::feedback::CallSiteDistribution::Megamorphic) => {
                        stats.megamorphic_sites += 1;
                    }
                    None => {}
                }
            }
        }
        stats
    }

    #[cfg(test)]
    pub(crate) fn property_ic_sites(&self) -> std::ops::Range<usize> {
        self.payload.executable.property_ic_sites()
    }

    /// Dense property IC site for a named property instruction at the
    /// given canonical instruction-index PC.
    #[must_use]
    pub(crate) fn property_ic_site(&self, function_id: u32, pc: u32) -> Option<usize> {
        self.exec_function(function_id)?
            .instr_at_index(pc as usize)?
            .property_ic_site()
    }

    /// Executable property-program slot at one function-local logical PC.
    #[must_use]
    pub(crate) fn property_feedback_slot(
        &self,
        function_id: u32,
        pc: u32,
        kind: crate::property_ic::PropertyIcKind,
    ) -> Option<crate::feedback::PropertyFeedbackSlot<'_>> {
        self.exec_function(function_id)?
            .property_feedback_at(pc as usize, kind)
    }

    /// `true` when the function id points at an arrow function.
    #[must_use]
    pub fn function_is_arrow(&self, function_id: u32) -> bool {
        self.function(function_id).is_some_and(|f| f.is_arrow)
    }

    /// `true` when this function id carries an implicit `prototype`
    /// own property: normal function declarations / expressions
    /// (§10.2.5 MakeConstructor), and every generator / async
    /// generator including generator *methods* (§15.5.5 / §15.6.5
    /// give each one a fresh `.prototype` for its instances).
    /// Arrows, non-generator methods, and plain async functions
    /// never receive one.
    #[must_use]
    pub fn function_has_prototype_property(&self, function_id: u32) -> bool {
        self.function(function_id)
            .is_none_or(|f| f.is_generator || (!f.is_arrow && !f.is_method && !f.is_async))
    }

    /// `true` when the function id points at a strict function.
    #[must_use]
    pub fn function_is_strict(&self, function_id: u32) -> bool {
        self.function(function_id).is_some_and(|f| f.is_strict)
    }

    /// Resolve a function-id constant.
    #[must_use]
    pub fn function_id_constant(&self, idx: u32) -> Option<u32> {
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::FunctionId { index }) => Some(*index),
            _ => None,
        }
    }

    /// Resolve a string constant as WTF-16 code units.
    #[must_use]
    pub fn string_constant_units(&self, idx: u32) -> Option<&[u16]> {
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::String { utf16 } | Constant::StringLiteral { utf16 }) => {
                Some(utf16.as_slice())
            }
            _ => None,
        }
    }

    /// Borrow the encoded spelling of a name operand. Value-only literals
    /// expose their original units through [`Self::string_constant_units`].
    #[must_use]
    pub fn string_constant_str(&self, idx: u32) -> Option<&str> {
        self.payload.atoms.string_constant_str(idx)
    }

    /// Resolve a name operand in the chunk that owns `function_id`.
    ///
    /// JIT runtime helpers execute with an ambient caller context, but compiled
    /// frames may belong to sibling chunks (Node shims, eval chunks, dynamic
    /// modules). Operand constant indices are local to the function's owning
    /// chunk, so method/property names must be resolved through that chunk's
    /// atom table rather than `self.atoms`.
    #[must_use]
    pub fn string_constant_str_for_function(&self, function_id: u32, idx: u32) -> Option<&str> {
        self.local_function_index(function_id)?;
        self.payload.atoms.string_constant_str(idx)
    }

    /// Resolve a string constant as an atomized property key.
    #[must_use]
    pub(crate) fn property_atom(&self, idx: u32) -> Option<AtomizedPropertyKey<'_>> {
        self.payload.atoms.property_atom(idx)
    }

    /// Resolve an atomized property key in the chunk that owns `function_id`.
    #[must_use]
    pub(crate) fn property_atom_for_function(
        &self,
        function_id: u32,
        idx: u32,
    ) -> Option<AtomizedPropertyKey<'_>> {
        self.local_function_index(function_id)?;
        self.payload.atoms.property_atom(idx)
    }

    /// Read a Number in this chunk, preserving negative zero and NaN.
    #[inline]
    pub(crate) fn number_constant(&self, index: u32) -> Option<crate::Value> {
        let bits = self.number_constant_bits(index)?;
        Some(crate::Value::number(crate::NumberValue::from_f64(
            f64::from_bits(bits),
        )))
    }

    /// Resolve a numeric constant's raw IEEE-754 bits.
    #[must_use]
    pub fn number_constant_bits(&self, idx: u32) -> Option<u64> {
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::Number { bits }) => Some(*bits),
            _ => None,
        }
    }

    /// Resolve a numeric constant in the chunk that owns `function_id`.
    ///
    /// Feedback invalidation may request recompilation while an unrelated
    /// sibling script is the ambient execution context. Bytecode constant
    /// indices remain local to their owning chunk, so JIT snapshots must not
    /// read the ambient module's pool.
    #[must_use]
    pub(crate) fn number_constant_bits_for_function(
        &self,
        function_id: u32,
        idx: u32,
    ) -> Option<u64> {
        self.local_function_index(function_id)?;
        self.number_constant_bits(idx)
    }

    /// Resolve a BigInt decimal literal constant.
    #[must_use]
    pub fn bigint_decimal_constant(&self, idx: u32) -> Option<&str> {
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::BigInt { decimal }) => Some(decimal.as_str()),
            _ => None,
        }
    }

    /// Resolve a RegExp literal constant.
    #[must_use]
    pub fn regexp_constant(&self, idx: u32) -> Option<(&[u16], &str)> {
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::RegExp {
                pattern_utf16,
                flags,
            }) => Some((pattern_utf16.as_slice(), flags.as_str())),
            _ => None,
        }
    }

    /// Resolve an array-literal boilerplate constant in the chunk that owns
    /// `function_id`, with the key that caches its shared slab.
    #[must_use]
    pub(crate) fn array_boilerplate_for_function(
        &self,
        function_id: u32,
        idx: u32,
    ) -> Option<((usize, u32), &[otter_bytecode::BoilerplateElement])> {
        self.local_function_index(function_id)?;
        match self.payload.module.constants.get(idx as usize) {
            Some(Constant::ArrayBoilerplate { elements }) => {
                Some((self.constant_cache_key(idx), elements.as_slice()))
            }
            _ => None,
        }
    }

    /// Resolve a RegExp literal constant in the chunk that owns
    /// `function_id`.
    ///
    /// A frame can run under an ambient caller context rather than its own:
    /// a builtin re-entering a callback keeps the caller's context for every
    /// frame it drives, and JIT runtime helpers do the same. Constant indices
    /// are local to the owning chunk, so a literal in a sibling chunk (a
    /// vendored module, an eval chunk) must be read from that chunk's pool.
    #[must_use]
    pub(crate) fn regexp_constant_for_function(
        &self,
        function_id: u32,
        idx: u32,
    ) -> Option<(&[u16], &str)> {
        self.local_function_index(function_id)?;
        self.regexp_constant(idx)
    }

    /// Resolve a module import edge from the bytecode resolution table.
    /// The key is the whole request — referrer, specifier, and the `type`
    /// import attribute — because one module may import one specifier under
    /// several types, each resolving to its own target.
    #[must_use]
    pub fn module_resolution_target(
        &self,
        referrer: &str,
        specifier: &str,
        attr_type: Option<&str>,
    ) -> Option<&str> {
        otter_bytecode::ModuleResolution::target_for(
            self.payload.module.resolutions_for(referrer),
            specifier,
            attr_type,
        )
    }
}

#[cfg(test)]
mod tests {
    use otter_bytecode::{
        ArgumentsObjectKind, BytecodeModule, Constant, Function, Instruction, Op, Operand,
        SourceKind,
    };

    use super::ExecutionContext;
    use crate::{Interpreter, Value};

    fn instr(pc: u32, op: Op, operands: impl AsRef<[Operand]>) -> Instruction {
        Instruction {
            pc,
            op,
            operands: operands.as_ref().to_vec(),
        }
    }

    pub(super) fn module_with(
        code: Vec<Instruction>,
        constants: Vec<Constant>,
        scratch: u16,
    ) -> BytecodeModule {
        BytecodeModule {
            module: "<test>".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".into(),
                span: (0, 0),
                locals: 0,
                scratch,
                param_count: 0,
                length: 0,
                scopes: Default::default(),
                is_strict: false,
                is_arrow: false,
                is_method: false,
                has_rest: false,
                is_async: false,
                is_generator: false,
                is_async_generator: false,
                is_derived_constructor: false,
                is_module: false,
                needs_arguments: false,
                arguments_object_kind: ArgumentsObjectKind::Unmapped,
                source_text_range: None,
                source_text_span: None,
                module_url: Default::default(),
                contains_direct_eval: false,
                primordial_iteration: false,
                ignores_this: false,
                asm_module: false,
                lazy: None,
                preparse: None,
                code: code.into(),
                spans: otter_bytecode::SpanTable::default(),

                number_hint_sites: Vec::new(),
                class_hint_sites: Vec::new(),
            }],
            constants,
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    fn string_constant(text: &str) -> Constant {
        Constant::String {
            utf16: text.encode_utf16().collect(),
        }
    }

    fn run_module(module: BytecodeModule) -> Value {
        run_module_with_interpreter(module).0
    }

    fn run_module_with_interpreter(module: BytecodeModule) -> (Value, Interpreter) {
        let context = ExecutionContext::from_module(
            module,
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let value = interp.run(&context).expect("test bytecode runs");
        (value, interp)
    }

    #[test]
    fn string_constants_have_stable_property_atoms() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let context = interp
            .link_module(
                module_with(
                    vec![instr(0, Op::ReturnUndefined, [])],
                    vec![string_constant("foo")],
                    1,
                ),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");

        let key = context
            .property_atom(0)
            .expect("string constant is atomized");
        assert_eq!(key.name(), "foo");
        assert!(context.property_atom(1).is_none());
    }

    #[test]
    fn jit_snapshot_marks_array_length_loads() {
        let context = ExecutionContext::from_module(
            module_with(
                vec![
                    instr(
                        0,
                        Op::LoadProperty,
                        [
                            Operand::Register(0),
                            Operand::Register(1),
                            Operand::ConstIndex(0),
                        ],
                    ),
                    instr(
                        1,
                        Op::LoadProperty,
                        [
                            Operand::Register(2),
                            Operand::Register(1),
                            Operand::ConstIndex(1),
                        ],
                    ),
                    instr(2, Op::ReturnUndefined, []),
                ],
                vec![string_constant("length"), string_constant("value")],
                3,
            ),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");

        let view = context.jit_compile_snapshot(0).expect("function exists");

        assert!(view.instructions[0].load_array_length);
        assert!(!view.instructions[1].load_array_length);
    }

    #[test]
    fn sibling_jit_snapshot_resolves_load_number_from_its_own_chunk() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let owner = interp
            .link_module(
                module_with(
                    vec![
                        instr(
                            0,
                            Op::LoadNumber,
                            [Operand::Register(0), Operand::ConstIndex(0)],
                        ),
                        instr(1, Op::Return, [Operand::Register(0)]),
                    ],
                    vec![Constant::Number {
                        bits: 17.25_f64.to_bits(),
                    }],
                    1,
                ),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let owner_function = owner.function_base();
        let ambient = interp
            .link_module(
                module_with(
                    vec![instr(0, Op::ReturnUndefined, [])],
                    vec![Constant::Number {
                        bits: (-99.0_f64).to_bits(),
                    }],
                    0,
                ),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");

        let owner = ambient
            .for_function(owner_function)
            .expect("sibling function owner");
        let snapshot = owner
            .jit_compile_snapshot(owner_function)
            .expect("sibling function snapshot");
        assert_eq!(snapshot.instructions[0].load_number(), Some(17.25));
    }

    #[test]
    fn atomized_named_store_then_load_keeps_semantics() {
        let module = module_with(
            vec![
                instr(0, Op::NewObject, [Operand::Register(0)]),
                instr(
                    1,
                    Op::LoadPrimitive,
                    otter_bytecode::PrimitiveLiteral::True.operands(1),
                ),
                instr(
                    2,
                    Op::StoreProperty,
                    [
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                ),
                instr(
                    3,
                    Op::LoadProperty,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                instr(4, Op::Return, [Operand::Register(3)]),
            ],
            vec![string_constant("foo")],
            4,
        );

        assert_eq!(run_module(module), Value::boolean(true));
    }

    #[test]
    fn named_load_installs_ordinary_own_data_ic() {
        let module = module_with(
            vec![
                instr(0, Op::NewObject, [Operand::Register(0)]),
                instr(
                    1,
                    Op::LoadPrimitive,
                    otter_bytecode::PrimitiveLiteral::True.operands(1),
                ),
                instr(
                    2,
                    Op::StoreProperty,
                    [
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                ),
                instr(
                    3,
                    Op::LoadProperty,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                instr(4, Op::Return, [Operand::Register(3)]),
            ],
            vec![string_constant("foo")],
            4,
        );

        let (value, interp) = run_module_with_interpreter(module);

        assert_eq!(value, Value::boolean(true));
        assert_eq!(interp.load_property_ic_count(), 1);
    }

    #[test]
    fn named_store_installs_ordinary_own_data_ic() {
        let module = module_with(
            vec![
                instr(0, Op::NewObject, [Operand::Register(0)]),
                instr(
                    1,
                    Op::LoadPrimitive,
                    otter_bytecode::PrimitiveLiteral::True.operands(1),
                ),
                instr(
                    2,
                    Op::StoreProperty,
                    [
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                ),
                instr(
                    3,
                    Op::LoadProperty,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                instr(4, Op::Return, [Operand::Register(3)]),
            ],
            vec![string_constant("foo")],
            4,
        );

        let (value, interp) = run_module_with_interpreter(module);

        assert_eq!(value, Value::boolean(true));
        assert_eq!(interp.store_property_ic_count(), 1);
    }

    /// Each run adds `foo` to a fresh receiver. The IC only holds a weak
    /// transition, so keep the first result live across the second allocation.
    /// Otherwise a full collection may legitimately discard the unused shape.
    fn replay_foo_sites(delete_and_restore: bool) -> Interpreter {
        let store = |pc| {
            instr(
                pc,
                Op::StoreProperty,
                [
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            )
        };
        let mut code = vec![
            instr(0, Op::NewObject, [Operand::Register(0)]),
            instr(
                1,
                Op::LoadPrimitive,
                otter_bytecode::PrimitiveLiteral::True.operands(1),
            ),
            store(2),
        ];
        if delete_and_restore {
            code.extend([
                instr(
                    3,
                    Op::DeleteProperty,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                store(4),
            ]);
        }
        // Only return the receiver when the loaded value is exactly true.
        let pc = code.len() as u32;
        code.extend([
            instr(
                pc,
                Op::LoadProperty,
                [
                    Operand::Register(4),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                ],
            ),
            instr(
                pc + 1,
                Op::Equal,
                [
                    Operand::Register(4),
                    Operand::Register(4),
                    Operand::Register(1),
                ],
            ),
            instr(
                pc + 2,
                Op::JumpIfTrue,
                [Operand::Imm32(1), Operand::Register(4)],
            ),
            instr(pc + 3, Op::ReturnUndefined, []),
            instr(pc + 4, Op::Return, [Operand::Register(0)]),
        ]);
        let context = ExecutionContext::from_module(
            module_with(code, vec![string_constant("foo")], 5),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        // The trailing load can prepare Object.prototype on its first miss.
        // Stabilize that shared guard before measuring replay of the same
        // add-store site; otherwise the second store correctly relearns it.
        let prototype_shape = {
            let mut prototype = interp
                .object_prototype_object_opt()
                .expect("Object.prototype");
            interp.migrate_slow_to_fast(&mut prototype);
            crate::object::shape_id(prototype, interp.gc_heap())
        };
        interp.with_handle_scope(|interp, scope| {
            let mut first = None;
            for run in ["first run", "second run"] {
                let receiver = interp.run(&context).expect(run);
                let object = receiver.as_object().expect("foo must load true");
                if let Some(root) = first {
                    let previous = interp
                        .escape_scoped(root)
                        .as_object()
                        .expect("first receiver");
                    assert_ne!(previous, object);
                    assert_eq!(
                        crate::object::shape_id(previous, interp.gc_heap()),
                        crate::object::shape_id(object, interp.gc_heap()),
                        "distinct receivers share the same live shape"
                    );
                } else {
                    first = Some(interp.scoped_value(scope, receiver));
                }
                let prototype = interp
                    .object_prototype_object_opt()
                    .expect("Object.prototype");
                assert_eq!(
                    crate::object::shape_id(prototype, interp.gc_heap()),
                    prototype_shape
                );
                let first_store = context
                    .property_feedback_slot(
                        context.function_base(),
                        2,
                        crate::property_ic::PropertyIcKind::Store,
                    )
                    .expect("initial store site");
                assert_eq!(first_store.entry_count(), 1, "{run}: initial store bank");
                if delete_and_restore {
                    let deleted_store = context
                        .property_feedback_slot(
                            context.function_base(),
                            4,
                            crate::property_ic::PropertyIcKind::Store,
                        )
                        .expect("post-delete store site");
                    assert_eq!(
                        deleted_store.entry_count(),
                        1,
                        "{run}: post-delete store bank"
                    );
                    assert!(
                        matches!(
                            deleted_store.state(),
                            crate::feedback::PropertyFeedbackState::MonomorphicOwnData { .. }
                                | crate::feedback::PropertyFeedbackState::Polymorphic
                        ),
                        "{run}: exact parent-shape transition owns one replay proof"
                    );
                    assert!(deleted_store.attempted(), "{run}: store reached dispatch");
                }
            }
        });
        interp
    }

    #[test]
    fn property_ic_stats_record_load_hit_after_warmup() {
        let interp = replay_foo_sites(false);
        let stats = interp.property_ic_stats();
        assert_eq!(stats.load_hits, 1);
        assert_eq!(stats.load_misses, 1);
        assert_eq!(stats.load_installs, 1);
    }

    #[test]
    fn property_ic_stats_record_direct_prototype_load_hit_after_warmup() {
        // Two receivers share one prototype, so they share its instance
        // root: the second pass through the load site hits the prototype hop
        // its first pass installed.
        let context = ExecutionContext::from_module(
            module_with(
                vec![
                    instr(0, Op::NewObject, [Operand::Register(0)]),
                    instr(
                        1,
                        Op::LoadPrimitive,
                        otter_bytecode::PrimitiveLiteral::True.operands(1),
                    ),
                    instr(
                        2,
                        Op::StoreProperty,
                        [
                            Operand::Register(0),
                            Operand::ConstIndex(0),
                            Operand::Register(1),
                            Operand::Register(2),
                        ],
                    ),
                    instr(
                        3,
                        Op::LoadPrimitive,
                        otter_bytecode::PrimitiveLiteral::False.operands(5),
                    ),
                    instr(4, Op::NewObject, [Operand::Register(3)]),
                    instr(
                        5,
                        Op::SetPrototype,
                        [Operand::Register(3), Operand::Register(0)],
                    ),
                    instr(
                        6,
                        Op::LoadProperty,
                        [
                            Operand::Register(4),
                            Operand::Register(3),
                            Operand::ConstIndex(0),
                        ],
                    ),
                    instr(7, Op::JumpIfTrue, [Operand::Imm32(2), Operand::Register(5)]),
                    instr(
                        8,
                        Op::LoadPrimitive,
                        otter_bytecode::PrimitiveLiteral::True.operands(5),
                    ),
                    instr(9, Op::Jump, [Operand::Imm32(-6)]),
                    instr(10, Op::Return, [Operand::Register(4)]),
                ],
                vec![string_constant("foo")],
                6,
            ),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

        assert_eq!(interp.run(&context).expect("run"), Value::boolean(true));

        let stats = interp.property_ic_stats();
        assert_eq!(stats.load_hits, 1);
        assert_eq!(stats.load_misses, 1);
        assert_eq!(stats.load_installs, 1);
    }

    #[test]
    fn property_ic_stats_record_store_hit_on_same_site() {
        let interp = replay_foo_sites(false);
        let stats = interp.property_ic_stats();
        assert_eq!(stats.store_hits, 1);
        assert_eq!(stats.store_misses, 1);
        assert_eq!(stats.store_installs, 1);
    }

    #[test]
    fn final_property_deletion_restores_cacheable_parent_shape_for_later_store() {
        let interp = replay_foo_sites(true);
        let stats = interp.property_ic_stats();
        assert_eq!(stats.store_installs, 2);
        assert_eq!(interp.store_property_ic_count(), 2);
    }

    #[test]
    fn final_property_deletion_restores_cacheable_parent_shape_for_later_load() {
        let context = ExecutionContext::from_module(
            module_with(
                vec![
                    instr(0, Op::NewObject, [Operand::Register(0)]),
                    instr(
                        1,
                        Op::LoadPrimitive,
                        otter_bytecode::PrimitiveLiteral::True.operands(1),
                    ),
                    instr(
                        2,
                        Op::StoreProperty,
                        [
                            Operand::Register(0),
                            Operand::ConstIndex(0),
                            Operand::Register(1),
                            Operand::Register(2),
                        ],
                    ),
                    instr(
                        3,
                        Op::DeleteProperty,
                        [
                            Operand::Register(3),
                            Operand::Register(0),
                            Operand::ConstIndex(0),
                        ],
                    ),
                    instr(
                        4,
                        Op::StoreProperty,
                        [
                            Operand::Register(0),
                            Operand::ConstIndex(1),
                            Operand::Register(1),
                            Operand::Register(2),
                        ],
                    ),
                    instr(
                        5,
                        Op::LoadProperty,
                        [
                            Operand::Register(4),
                            Operand::Register(0),
                            Operand::ConstIndex(1),
                        ],
                    ),
                    instr(6, Op::Return, [Operand::Register(4)]),
                ],
                vec![string_constant("foo"), string_constant("bar")],
                5,
            ),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

        assert_eq!(
            interp.run(&context).expect("first run"),
            Value::boolean(true)
        );
        assert_eq!(
            interp.run(&context).expect("second run"),
            Value::boolean(true)
        );

        assert_eq!(interp.load_property_ic_count(), 1);
        let load = context
            .property_feedback_slot(
                context.function_base(),
                5,
                crate::property_ic::PropertyIcKind::Load,
            )
            .expect("post-delete load site");
        assert_eq!(load.entry_count(), 1);
        assert!(load.attempted());
    }

    #[test]
    fn atomized_named_delete_removes_property() {
        let module = module_with(
            vec![
                instr(0, Op::NewObject, [Operand::Register(0)]),
                instr(
                    1,
                    Op::LoadPrimitive,
                    otter_bytecode::PrimitiveLiteral::True.operands(1),
                ),
                instr(
                    2,
                    Op::StoreProperty,
                    [
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                ),
                instr(
                    3,
                    Op::DeleteProperty,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                instr(
                    4,
                    Op::LoadProperty,
                    [
                        Operand::Register(4),
                        Operand::Register(0),
                        Operand::ConstIndex(0),
                    ],
                ),
                instr(5, Op::LoadUndefined, [Operand::Register(5)]),
                instr(
                    6,
                    Op::Equal,
                    [
                        Operand::Register(6),
                        Operand::Register(4),
                        Operand::Register(5),
                    ],
                ),
                instr(7, Op::Return, [Operand::Register(6)]),
            ],
            vec![string_constant("foo")],
            7,
        );

        assert_eq!(run_module(module), Value::boolean(true));
    }

    #[test]
    fn computed_string_property_path_is_unchanged() {
        let module = module_with(
            vec![
                instr(0, Op::NewObject, [Operand::Register(0)]),
                instr(
                    1,
                    Op::LoadString,
                    [Operand::Register(1), Operand::ConstIndex(0)],
                ),
                instr(
                    2,
                    Op::LoadPrimitive,
                    otter_bytecode::PrimitiveLiteral::True.operands(2),
                ),
                instr(
                    3,
                    Op::StoreElement,
                    [
                        Operand::Register(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                ),
                instr(
                    4,
                    Op::LoadElement,
                    [
                        Operand::Register(3),
                        Operand::Register(0),
                        Operand::Register(1),
                    ],
                ),
                instr(5, Op::Return, [Operand::Register(3)]),
            ],
            vec![string_constant("foo")],
            5,
        );

        assert_eq!(run_module(module), Value::boolean(true));
    }
}

#[cfg(test)]
mod send_probe_tests {
    #[test]
    fn execution_context_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<super::ExecutionContext>();
    }
}

//! What each graph node reads and writes, as abstract heaps: the alias model
//! code motion and redundancy elimination decide on.
//!
//! An abstract heap names a set of memory locations. The heaps form a tree:
//! a heap overlaps another when one contains the other, and siblings never
//! overlap. Two own-field heaps overlap only when they name the same atom,
//! even when different shapes store it at different offsets.
//! Context slots overlap at the same offset.
//!
//! # Contents
//! - [`AbstractHeap`] — the heap tree and [`AbstractHeap::overlaps`].
//! - [`Effects`] / [`clobberize`] — one node's reads and writes, and whether
//!   it dereferences an input whose type a guard before it proves.
//! - [`HeapSet`] — the union of the writes of a region, such as a loop body.
//!
//! # Invariants
//! - A node that may run JavaScript ([`super::ir::Properties::runs_js`])
//!   reads and writes [`AbstractHeap::World`], even for a conditional stub.
//!   Leaf calls observe only the heaps named by their operation.
//! - A node that may collect writes [`AbstractHeap::Movement`]: a collection
//!   can move a slab, so a raw element base read before it is stale after.
//!   Tagged values stay valid; the collector rewrites them in place.
//! - A node whose result depends on memory reads every heap that holds that
//!   memory; immutable state (type tags, a closure's context and function,
//!   a context's parent, literal and identity cells) is read by no heap.
//! - `derefs` marks a node that addresses memory through an input whose
//!   type only an earlier guard or branch proves: such a node must not run
//!   where that proof does not hold.
//!
//! # See also
//! - [`super::licm`] — moves invariant nodes out of loops with this model.
//! - [`super::ir::Kind::properties`] — the register and deopt view of a node.

use smallvec::SmallVec;

use super::ir::{Kind, NamedLoadMemory};

/// A set of memory locations, in a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AbstractHeap {
    /// Everything: the root.
    World,
    /// JavaScript-visible heap state.
    Heap,
    /// Every own named field of every ordinary object.
    Fields,
    /// The own data fields of one property name (its atom).
    Field(u32),
    /// The map word of every cell: object shapes, and the object state a
    /// shape fixes (prototype role, extensibility, slot layout).
    MapWords,
    /// The logical `length` of every Array.
    ArrayLengths,
    /// Dense element storage geometry: count, capacity, kind, base, and the
    /// guards over them.
    ElementStorage,
    /// Element values.
    Elements,
    /// Every word of every context and closure-shaped record read through a
    /// raw byte offset.
    ContextSlots,
    /// The words at one byte offset.
    ContextSlot(i32),
    /// Exotic body slots of non-ordinary receivers (a RegExp's `lastIndex`).
    BodySlots,
    /// Map and Set insertion order, keys and values.
    Collections,
    /// The named-property bag of every Array.
    ArrayExpandos,
    /// The own-property bag of every function and the lookup facts that
    /// route a named load to it.
    FunctionBags,
    /// The activation: its `this`, window registers and actual arguments.
    Frame,
    /// The dependency flag of the generation and the facts it subscribes to.
    Dependencies,
    /// The watched field types of shapes: an own-field store may widen one.
    FieldTypes,
    /// Structural facts: prototype chains, holder slots and the stability
    /// of shapes. Only an appending store or the runtime changes them; an
    /// in-graph store never writes a prototype-role object.
    ChainFacts,
    /// Watched context slots, which a context write may change.
    ContextFacts,
    /// Where movable storage lives; a collection rewrites it.
    Movement,
    /// Source-owned inline admission counter, outside the JavaScript heap.
    InlineCallBudget,
    /// One-way array buffer detachment protector, changed by JavaScript.
    ArrayBufferProtector,
}

impl AbstractHeap {
    /// The heap containing this one; `None` for [`Self::World`].
    #[must_use]
    pub(crate) fn parent(self) -> Option<Self> {
        Some(match self {
            Self::World => return None,
            Self::Heap
            | Self::Frame
            | Self::Dependencies
            | Self::Movement
            | Self::ArrayBufferProtector
            | Self::InlineCallBudget => Self::World,
            Self::FieldTypes | Self::ChainFacts | Self::ContextFacts => Self::Dependencies,
            Self::Field(_) => Self::Fields,
            Self::ContextSlot(_) => Self::ContextSlots,
            Self::Fields
            | Self::MapWords
            | Self::ArrayLengths
            | Self::ElementStorage
            | Self::Elements
            | Self::ContextSlots
            | Self::BodySlots
            | Self::Collections
            | Self::ArrayExpandos
            | Self::FunctionBags => Self::Heap,
        })
    }

    /// Whether `self` contains `other` (or is it).
    #[must_use]
    pub(crate) fn contains(self, other: Self) -> bool {
        let mut current = Some(other);
        while let Some(heap) = current {
            if heap == self {
                return true;
            }
            current = heap.parent();
        }
        false
    }

    /// Whether some location is in both heaps.
    #[must_use]
    pub(crate) fn overlaps(self, other: Self) -> bool {
        self.contains(other) || other.contains(self)
    }
}

/// One node's memory effects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Effects {
    pub(crate) reads: SmallVec<[AbstractHeap; 2]>,
    pub(crate) writes: SmallVec<[AbstractHeap; 2]>,
    /// The node addresses memory through an input whose type an earlier
    /// guard or branch proves.
    pub(crate) derefs: bool,
    /// The node's success proves a fact about its inputs (a type, shape,
    /// layout, range or identity) that later nodes may address memory by.
    pub(crate) guard: bool,
}

impl Effects {
    fn reads(heaps: &[AbstractHeap]) -> Self {
        Self {
            reads: heaps.iter().copied().collect(),
            ..Self::default()
        }
    }

    fn deref(heaps: &[AbstractHeap]) -> Self {
        Self {
            derefs: true,
            ..Self::reads(heaps)
        }
    }

    fn writes(reads: &[AbstractHeap], writes: &[AbstractHeap]) -> Self {
        Self {
            reads: reads.iter().copied().collect(),
            writes: writes.iter().copied().collect(),
            derefs: true,
            guard: false,
        }
    }

    fn guard(mut self) -> Self {
        self.guard = true;
        self
    }

    fn world() -> Self {
        Self::writes(&[AbstractHeap::World], &[AbstractHeap::World])
    }

    /// Whether any read overlaps a heap in `writes`.
    #[must_use]
    pub(crate) fn reads_overlap(&self, writes: &HeapSet) -> bool {
        self.reads.iter().any(|&read| writes.overlaps(read))
    }
}

/// A union of heaps.
#[derive(Debug, Clone, Default)]
pub(crate) struct HeapSet {
    heaps: SmallVec<[AbstractHeap; 8]>,
}

impl HeapSet {
    /// Add `heap`, dropping members it contains.
    pub(crate) fn add(&mut self, heap: AbstractHeap) {
        if self.heaps.iter().any(|&member| member.contains(heap)) {
            return;
        }
        self.heaps.retain(|member| !heap.contains(*member));
        self.heaps.push(heap);
    }

    /// Whether some member overlaps `heap`.
    #[must_use]
    pub(crate) fn overlaps(&self, heap: AbstractHeap) -> bool {
        self.heaps.iter().any(|&member| member.overlaps(heap))
    }

    /// Whether the set holds nothing.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.heaps.is_empty()
    }

    /// The members.
    pub(crate) fn iter(&self) -> impl Iterator<Item = AbstractHeap> + '_ {
        self.heaps.iter().copied()
    }

    /// Whether the set holds the whole world.
    #[must_use]
    pub(crate) fn is_world(&self) -> bool {
        self.heaps.contains(&AbstractHeap::World)
    }
}

/// The memory effects of `kind`.
#[must_use]
pub(crate) fn clobberize(kind: &Kind) -> Effects {
    // Apply the same call and collection contract as the allocator. In
    // particular, a store with a returning growth stub can reenter JS
    // even though the inline arm only changes one shape and its fields.
    let properties = kind.properties();
    if properties.runs_js {
        return Effects::world();
    }
    let mut effects = heap_effects(kind);
    if properties.may_collect && !effects.writes.contains(&AbstractHeap::World) {
        effects.writes.push(AbstractHeap::Movement);
    }
    if proves_inputs(kind) {
        effects.guard()
    } else {
        effects
    }
}

/// Whether the success of `kind` proves a fact about its inputs.
fn proves_inputs(kind: &Kind) -> bool {
    match kind {
        Kind::CheckShapes { .. }
        | Kind::CheckArrayBufferProtector
        | Kind::CheckArrayIteration(_)
        | Kind::CheckArrayIndexProtector
        | Kind::CheckPackedAppendEntry
        | Kind::CheckElements { .. }
        | Kind::LoadTypedElementsBase { .. }
        | Kind::CheckElementPresent
        | Kind::LoadPresentElement { .. }
        | Kind::LoadElementOrUndefined
        | Kind::CheckHoleyElementPresent(_)
        | Kind::CheckBounds
        | Kind::CheckLoopTripCount { .. }
        | Kind::CheckLoopIndexRange { .. }
        | Kind::LoadOwnInt32Element
        | Kind::CheckNumber
        | Kind::CheckString
        | Kind::CheckNotNullish { .. }
        | Kind::CheckNotHole
        | Kind::CheckedNumberToInt32
        | Kind::CheckedTaggedToFloat64
        | Kind::CheckedFloat64ToInt32
        | Kind::CheckedTaggedToIndex
        | Kind::CheckedFloat64ToIndex
        | Kind::CheckFunction { .. }
        | Kind::LoadClassConstructor
        | Kind::CheckCellValue(_)
        | Kind::CheckKeyAtom(_)
        | Kind::CheckTaggedBits(_)
        | Kind::CheckBoolean
        | Kind::CheckFloat64Bits(_)
        | Kind::CheckNative(..)
        | Kind::CheckFunctionPrototypeCall(_)
        | Kind::CheckGuardedMethod(_)
        | Kind::CheckClosureContext(_) => true,
        Kind::LoadGuardedMethod {
            receiver_proved, ..
        } => !receiver_proved,
        Kind::LoadArrayLength { array_proved } => !array_proved,
        Kind::LoadTypedArrayLength => true,
        Kind::LoadNamedProperty { memory, .. } => !matches!(memory, NamedLoadMemory::General),
        Kind::LoadArrayExpando(_)
        | Kind::LoadFunctionBag
        | Kind::LoadFunctionBagCell(_)
        | Kind::StringFromCharCode
        | Kind::StringCharCodeAt { .. }
        | Kind::LoadStringLength => true,
        _ => false,
    }
}

/// Direct access only. Reentry and collection are handled in [`clobberize`].
fn heap_effects(kind: &Kind) -> Effects {
    use AbstractHeap as H;
    match kind {
        // A receiver plan's proof reads a constructor's family head and its
        // prototype's validity cell, which any heap write may change.
        Kind::CheckReceiverPlan(_) => Effects::reads(&[H::Heap]),
        // The countdown cell is the polls' own word; no program reads it.
        Kind::LoadBackedgeFuel | Kind::StoreBackedgeFuel => Effects::default(),
        Kind::NativeLeaf(id) if *id == otter_vm::native_abi::STUB_ITERATOR_DENSE_VALUE_LEAF.id =>
            Effects::reads(&[H::Heap]),
        Kind::NativeLeaf(id) if *id == otter_vm::native_abi::STUB_HAS_PROPERTY_LEAF.id =>
            Effects::reads(&[H::Heap]),
        Kind::NativeLeaf(id) if [otter_vm::native_abi::STUB_COLLECTION_MAP_GET_LEAF.id,
            otter_vm::native_abi::STUB_COLLECTION_MAP_HAS_LEAF.id,
            otter_vm::native_abi::STUB_COLLECTION_SET_HAS_LEAF.id].contains(id) => Effects::reads(&[H::Collections]),
        Kind::NativeAllocLeaf(id) if super::native_leaf::is_collection_mutation(*id) => {
            Effects::writes(&[H::Collections], &[H::Collections])
        }
        // Values, conversions and checks of values alone.
        Kind::DecrementBackedgeFuel
        | Kind::ConstTagged(_)
        | Kind::ConstInt32(_)
        | Kind::ConstFloat64(_)
        | Kind::Virtual(_)
        | Kind::Phi
        | Kind::Select(_)
        | Kind::LoadNewTarget
        | Kind::LoadClosure
        | Kind::LoadLiteral { .. }
        | Kind::LoadCellValue(_)
        | Kind::AllocationProjection(_)
        | Kind::PrimitiveCompare(_)
        | Kind::Int32Add
        | Kind::Int32Sub
        | Kind::Int32AddWrapping
        | Kind::Int32SubWrapping
        | Kind::Int32WithShift { .. }
        | Kind::Int32Mul
        | Kind::Int32MulWrapping
        | Kind::Int32LoopStep { .. }
        | Kind::Int32MultiplyAccumulate { .. }
        | Kind::Int32MulIdentifyZeros
        | Kind::Int32Div
        | Kind::Int32Mod
        | Kind::Int32Negate
        | Kind::Int32BitAnd
        | Kind::Int32BitOr
        | Kind::Int32BitXor
        | Kind::TaggedInt32Bit { .. }
        | Kind::Int32BitNot
        | Kind::Int32ShiftLeft
        | Kind::Int32ShiftRight
        | Kind::Int32ShiftRightLogical
        | Kind::Int32ShiftRightLogicalWrapping
        | Kind::Uint32ShiftRightToFloat64
        | Kind::Int32Compare(_)
        | Kind::Float64Add
        | Kind::Float64Sub
        | Kind::Float64Mul
        | Kind::Float64Div
        | Kind::Float64Negate
        | Kind::Float64Mod
        | Kind::Float64Math(_)
        | Kind::Float64Compare(_)
        | Kind::CheckedNumberToInt32
        | Kind::CheckedTaggedToFloat64
        | Kind::Int32ToTagged
        | Kind::Float64ToTagged
        | Kind::Int32ToFloat64
        | Kind::TruncateFloat64ToInt32
        | Kind::CheckedFloat64ToInt32
        | Kind::CheckedTaggedToIndex
        | Kind::CheckedFloat64ToIndex
        | Kind::StrictEqual { .. }
        | Kind::StringEqualsLiteral { .. }
        | Kind::NumberTest(_)
        // A Proxy leaves; any other cell's type never changes.
        | Kind::IsArray
        | Kind::NullishEqual { .. }
        | Kind::ToBoolean
        | Kind::LogicalNot
        | Kind::TypeOfCode
        | Kind::TypeOfName
        | Kind::TestTypeOf { .. }
        | Kind::CheckNumber
        | Kind::CheckString
        | Kind::CheckNotNullish { .. }
        | Kind::CheckBounds
        | Kind::CheckLoopTripCount { .. }
        | Kind::CheckLoopIndexRange { .. }
        | Kind::CheckNative(..)
        | Kind::CheckFunction { .. }
        | Kind::LoadClassConstructor
        | Kind::CheckCellValue(_)
        | Kind::CheckKeyAtom(_)
        | Kind::CheckTaggedBits(_)
        | Kind::CheckBoolean
        | Kind::CheckFloat64Bits(_)
        | Kind::CheckClosureContext(_)
        | Kind::CheckNotHole
        | Kind::NativeLeaf(_)
        | Kind::ParseDecimalInt
        | Kind::BooleanToInt32
        // Identity, numbers and string or BigInt content, which never
        // changes; a pair that would convert leaves before reading more.
        | Kind::LooseEqual { .. }
        // String content never changes; the node tests its own receiver.
        | Kind::StringFromCharCode
        | Kind::StringLengthOrSentinel
        | Kind::StringUnitOrSentinel
        | Kind::LoadStringLength => Effects::default(),
        // A cell's map word decides the result. An unproved input is tested
        // for a cell first; a proved one is read directly.
        Kind::CheckShapes { cell_proved, .. } => {
            if *cell_proved {
                Effects::deref(&[H::MapWords])
            } else {
                Effects::reads(&[H::MapWords])
            }
        }
        Kind::LoadReceiverShape => Effects::reads(&[H::MapWords]),
        // A closure's context and a context's parent never change. Context
        // and closure words are read through values that are contexts or
        // closures by construction, never by a guard's proof.
        Kind::LoadContextParent | Kind::LoadClosureContext | Kind::LoadTaggedField(_) => Effects::default(),
        Kind::CheckFunctionPrototypeCall(_) | Kind::CheckGuardedMethod(_) => {
            Effects::reads(&[H::Fields, H::MapWords])
        }
        // The fused view check also defines the cached pointer, so it
        // observes the same invalidations as a standalone base reload.
        Kind::CheckElements { cached_base: Some(_), .. } => {
            Effects::reads(&[H::ElementStorage, H::MapWords, H::Movement, H::ArrayBufferProtector])
        }
        Kind::CheckElements { cached_base: None, .. } => Effects::reads(&[H::ElementStorage, H::MapWords]),
        // Kind, cache eligibility and construction count are immutable.
        // A live access relies separately on the detach protector.
        Kind::ProbeTypedView(_) => Effects::default(),
        Kind::LoadTypedElementsBase { .. } => {
            Effects::reads(&[H::ElementStorage, H::Movement, H::ArrayBufferProtector])
        }
        Kind::CheckArrayBufferProtector => Effects::reads(&[H::ArrayBufferProtector]),
        Kind::CheckArrayIndexProtector => Effects::reads(&[H::ChainFacts]),
        Kind::CheckArrayIteration(_) => Effects::reads(&[H::Frame, H::ArrayExpandos, H::ElementStorage, H::MapWords, H::ChainFacts]),
        Kind::CheckPackedAppendEntry => {
            Effects::reads(&[H::ChainFacts, H::MapWords, H::ElementStorage, H::ArrayLengths])
        }
        Kind::DenseInt32ReadMode => Effects::reads(&[H::MapWords, H::ElementStorage, H::ArrayLengths]),
        Kind::CanReuseArraySlice(_) => Effects::reads(&[H::MapWords, H::ChainFacts, H::ElementStorage, H::ArrayLengths]),
        Kind::PrivateArraySlice => Effects::writes(
            &[H::MapWords, H::ChainFacts, H::Elements, H::ElementStorage, H::ArrayLengths],
            &[H::Elements, H::ArrayLengths],
        ),
        Kind::CheckElementPresent
        | Kind::LoadPresentElement { .. }
        | Kind::LoadElementOrUndefined
        | Kind::CheckHoleyElementPresent(_) => Effects::deref(&[H::Elements]),
        Kind::LoadShapedProperty { atom } => Effects::reads(&[H::MapWords, H::Field(*atom)]),
        Kind::LoadOwnField { atom, .. } | Kind::LoadNumberOwnField { atom, .. } => Effects::deref(&[H::Field(*atom)]),
        Kind::LoadContextSlot(offset) => Effects::reads(&[H::ContextSlot(*offset)]),
        Kind::LoadArrayLength { array_proved } => {
            if *array_proved {
                Effects::deref(&[H::ArrayLengths])
            } else {
                Effects::reads(&[H::ArrayLengths])
            }
        }
        Kind::ArrayCharCodeSpan => Effects::reads(&[
            H::MapWords, H::ArrayLengths, H::ElementStorage,
        ]),
        Kind::AppendArrayCharCodes => Effects::writes(
            &[H::ArrayLengths, H::ElementStorage, H::Elements], &[],
        ),
        Kind::LoadOwnInt32Element => Effects::reads(&[
            H::MapWords, H::ElementStorage, H::ArrayLengths, H::Elements,
            H::ArrayBufferProtector,
        ]),
        Kind::LoadElementsLength { .. } => Effects::deref(&[H::ElementStorage]),
        // A view's count is fixed while its storage is; a named property
        // only appears through an appending store, which writes the map
        // words, or the runtime.
        Kind::LoadTypedArrayLength => Effects::reads(&[H::ElementStorage, H::MapWords]),
        Kind::LoadElementsBase { .. } => Effects::deref(&[H::ElementStorage, H::Movement]),
        Kind::LoadElement(_)
        | Kind::LoadElementUint32ToFloat64
        | Kind::LoadHoleyNumericElement { .. } => Effects::deref(&[H::Elements]),
        Kind::LoadArrayExpando(_) => Effects::reads(&[H::ArrayExpandos]),
        // The active realm changes only across a call.
        Kind::LoadFunctionBag | Kind::LoadFunctionBagCell(_) => {
            Effects::reads(&[H::FunctionBags])
        }
        Kind::LoadNamedProperty { receiver, memory, .. } => {
            // A successful shape guard selects one of the immutable field
            // locations. A discharged guard still depends on that proof.
            let heaps: &[H] = match memory {
                NamedLoadMemory::OwnField(atom) => &[H::MapWords, H::Field(*atom)],
                NamedLoadMemory::StringPrototype(atom) => &[H::MapWords, H::ChainFacts, H::Field(*atom)],
                NamedLoadMemory::GuardedObject | NamedLoadMemory::General => &[H::Heap, H::Dependencies],
            };
            if receiver.cell_proved() {
                Effects::deref(heaps)
            } else {
                Effects::reads(heaps)
            }
        }
        Kind::LoadGuardedMethod {
            receiver_proved,
            cell_read,
            ..
        } => {
            // A method a code-retained cell holds is fixed while the chain
            // facts hold; otherwise the holder's slot is read.
            let heaps: &[H] = match (*cell_read, *receiver_proved) {
                (true, true) => &[H::ChainFacts],
                (true, false) => &[H::MapWords, H::ChainFacts],
                (false, _) => &[H::Heap, H::ChainFacts],
            };
            if *receiver_proved {
                Effects::deref(heaps)
            } else {
                Effects::reads(heaps)
            }
        }
        Kind::CountInlineCall => Effects::writes(&[H::InlineCallBudget], &[H::InlineCallBudget]),
        Kind::LoadGlobalBinding(_) => Effects::reads(&[H::Fields, H::MapWords]),
        // The active realm changes only across a call.
        Kind::LoadGlobalThis => Effects::reads(&[H::Frame]),
        Kind::LoadThis
        | Kind::InitialRegister(_)
        | Kind::LoadWindow(_)
        | Kind::LoadArgumentCount
        | Kind::LoadActualArgument
        | Kind::SelectArgument { .. }
        | Kind::CheckArgumentsElided
        | Kind::CheckStackHeadroom => Effects::reads(&[H::Frame]),
        Kind::CheckFieldTypes(_) => Effects::reads(&[H::FieldTypes]),
        Kind::CheckContextSlot { .. } => Effects::reads(&[H::ContextFacts]),
        Kind::CheckStableShapes(_) => Effects::reads(&[H::ChainFacts]),
        Kind::CheckDependencies => Effects::reads(&[H::Dependencies]),
        // Stores. A store into an existing field may change a watched field
        // type; an appending store also publishes a child shape and ends the
        // stability of the shape it leaves.
        Kind::StoreOwnField { atom, .. } | Kind::StoreDoubleOwnField { atom, .. } => {
            Effects::writes(&[], &[H::Field(*atom), H::FieldTypes])
        }
        Kind::StoreNamedProperty { .. } => Effects::writes(
            &[H::MapWords],
            &[H::Fields, H::MapWords, H::FieldTypes, H::ChainFacts],
        ),
        Kind::StoreContextSlot(offset) => Effects::writes(&[], &[H::ContextSlot(*offset)]),
        Kind::StoreBodySlot(_) => Effects::writes(&[H::MapWords], &[H::BodySlots]),
        Kind::StoreElement(_) => Effects::writes(&[], &[H::Elements]),
        Kind::CopyUint8Step { .. } => Effects::writes(&[H::Elements], &[H::Elements]),
        Kind::ClearTypedStep { .. } => Effects::writes(&[], &[H::Elements]),
        Kind::Uint8EqualSumStep => Effects::reads(&[H::Elements, H::ElementStorage]),
        // The receiver's proof reads its map word; the operation reads and
        // writes its storage and lengths, and an append may grow the
        // storage, which may collect. The realm's protector changes only
        // when JavaScript runs.
        Kind::NativeAllocLeaf(id) if *id == otter_vm::native_abi::STUB_SPREAD_DENSE_ALLOC.id =>
            Effects::writes(&[H::Elements, H::MapWords, H::ArrayExpandos, H::ElementStorage, H::ArrayLengths],
                            &[H::Elements, H::ElementStorage, H::ArrayLengths]),
        Kind::ArrayPush(_) | Kind::ArrayAppendCodeUnits { .. } | Kind::ArrayPushMany(_) | Kind::StorePackedAppend => Effects::writes(
            &[H::MapWords, H::ElementStorage, H::ArrayLengths],
            &[
                H::Elements,
                H::ElementStorage,
                H::ArrayLengths,
            ],
        ),
        Kind::ArrayPop(_) => Effects::writes(
            &[H::MapWords, H::ElementStorage, H::ArrayLengths, H::Elements],
            &[H::Elements, H::ElementStorage, H::ArrayLengths],
        ),
        Kind::NoteContextWrite(_) => Effects::writes(&[], &[H::ContextFacts]),
        // Remembered-set bookkeeping no program reads.
        Kind::WriteBarrier | Kind::ElementWriteBarrier => Effects::default(),
        // Allocation: a fresh cell no earlier load could have read, and a
        // possible collection, which runs no JavaScript.
        Kind::AllocationGroup(_)
        | Kind::NativeNewContext(_)
        | Kind::CopyContext
        | Kind::NewClosure
        | Kind::NewArrayWithLength
        | Kind::NewRestArray(_)
        | Kind::NewReceiver(_)
        | Kind::MaterializeReceiver(_) => Effects::writes(&[H::Dependencies], &[]),
        Kind::PrimitiveAdd { .. }
        | Kind::StringFromLatin1Packet(_)
        | Kind::NumberToString
        | Kind::NativeAllocLeaf(_)
        | Kind::StringCharCodeAt { .. }
        | Kind::BigIntBinary(_)
        | Kind::NewObject
        | Kind::NewNullPrototypeObject
        | Kind::NewArrayEmpty
        | Kind::NewRegExp(_)
        | Kind::NewArrayLiteral => Effects::writes(&[], &[]),
        // A literal's initial values seed the field types of its shape.
        Kind::NewObjectLiteral { .. } => Effects::writes(&[], &[H::FieldTypes]),
        // Slow paths that may run JavaScript, and calls.
        Kind::LoadPropertyCached { .. }
        | Kind::StorePropertyCached { .. }
        | Kind::StoreKeyedCached { .. }
        | Kind::LoadKeyedCached { .. }
        | Kind::BuiltinMethod(_)
        // RegExp statics and lastIndex are externally readable. Keep the
        // builtin's effect fence even though this lowering never calls JS.
        | Kind::RegExpCaptureLengthSum
        | Kind::RegExpDeleteLength
        | Kind::Instanceof
        | Kind::CallJs { .. }
        | Kind::CallForward { .. }
        | Kind::CallApplyArray { .. }
        | Kind::Generic { .. } => Effects::world(),
        // Control.
        Kind::Jump(_) | Kind::JumpLoop(_) | Kind::Branch { .. } | Kind::Return | Kind::Deopt(_) => {
            Effects::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heaps_overlap_along_the_tree_only() {
        use AbstractHeap as H;
        assert!(H::World.overlaps(H::Field(3)));
        assert!(H::Fields.overlaps(H::Field(3)));
        assert!(H::Field(3).overlaps(H::Field(3)));
        assert!(!H::Field(3).overlaps(H::Field(4)));
        assert!(!H::Field(3).overlaps(H::MapWords));
        assert!(!H::Elements.overlaps(H::ArrayLengths));
        assert!(!H::ContextSlot(8).overlaps(H::ContextSlot(16)));
        assert!(H::Heap.overlaps(H::ContextSlot(16)));
        assert!(!H::Heap.overlaps(H::Movement));
        let mut set = HeapSet::default();
        set.add(H::Field(3));
        set.add(H::Fields);
        assert!(set.overlaps(H::Field(9)));
        assert!(!set.overlaps(H::MapWords));
        set.add(H::World);
        assert!(set.is_world());
    }

    #[test]
    fn shape_directory_reads_track_the_key_and_layout_without_runtime_effects() {
        use AbstractHeap as H;
        let kind = Kind::LoadShapedProperty { atom: 7 };
        let read = clobberize(&kind);
        let properties = kind.properties();
        assert!(properties.eager_deopt);
        assert!(!properties.call && !properties.may_collect && !properties.runs_js);
        assert!(read.writes.is_empty());
        for (heap, expected) in [
            (H::Field(7), true),
            (H::Field(8), false),
            (H::MapWords, true),
            (H::Movement, false),
            (H::World, true),
        ] {
            let mut writes = HeapSet::default();
            writes.add(heap);
            assert_eq!(read.reads_overlap(&writes), expected, "{heap:?}");
        }
    }

    #[test]
    fn named_loads_keep_their_receiver_proof_and_alias_exactly_their_source() {
        use crate::graph::ir::NamedPropertyReceiver as R;
        use AbstractHeap as H;
        use NamedLoadMemory as M;
        let load = |memory, receiver| {
            clobberize(&Kind::LoadNamedProperty {
                byte_pc: 4,
                programs: smallvec::smallvec![0, 1],
                dictionary: false,
                memory,
                receiver,
            })
        };
        for receiver in [R::Unknown, R::Cell, R::Covered, R::Exact(128)] {
            let read = load(M::OwnField(7), receiver);
            assert!(read.guard && read.writes.is_empty());
            assert_eq!(read.derefs, receiver != R::Unknown);
            for (heap, expected) in [
                (H::Field(7), true),
                (H::Field(8), false),
                (H::MapWords, true),
                (H::Fields, true),
                (H::World, true),
                (H::FieldTypes, false),
                (H::ChainFacts, false),
                (H::Movement, false),
                (H::Elements, false),
            ] {
                let mut writes = HeapSet::default();
                writes.add(heap);
                assert_eq!(read.reads_overlap(&writes), expected, "{heap:?}");
            }
        }
        let mut chain = HeapSet::default();
        chain.add(H::ChainFacts);
        assert!(load(M::StringPrototype(7), R::Unknown).reads_overlap(&chain));
        for memory in [M::General, M::GuardedObject] {
            let read = load(memory, R::Cell);
            assert!(read.derefs && read.reads_overlap(&chain));
            assert_eq!(read.guard, memory == M::GuardedObject);
            let mut other = HeapSet::default();
            other.add(H::Field(8));
            assert!(read.reads_overlap(&other));
        }
    }

    #[test]
    fn a_cell_method_load_commutes_with_field_stores_but_not_appends() {
        let method = clobberize(&Kind::LoadGuardedMethod {
            byte_pc: 0,
            target: 0,
            receiver_proved: true,
            cell_read: true,
        });
        let slot_method = clobberize(&Kind::LoadGuardedMethod {
            byte_pc: 0,
            target: 0,
            receiver_proved: true,
            cell_read: false,
        });
        let writes = |kind: &Kind| {
            let mut set = HeapSet::default();
            for heap in clobberize(kind).writes {
                set.add(heap);
            }
            set
        };
        let overwrite = writes(&Kind::StoreOwnField {
            field: otter_vm::object::FieldLocation::inline(0),
            atom: 7,
            owners: Default::default(),
        });
        assert!(!method.reads_overlap(&overwrite));
        assert!(slot_method.reads_overlap(&overwrite));
        // A field-type check still sees the overwrite.
        assert!(clobberize(&Kind::CheckFieldTypes(Default::default())).reads_overlap(&overwrite));
        let append = writes(&Kind::StoreNamedProperty {
            plan: crate::graph::ir::NamedStorePlan::Programs,
            byte_pc: 0,
            owners: Default::default(),
            receiver: crate::graph::ir::NamedPropertyReceiver::Unknown,
            fresh: false,
            proved: false,
        });
        assert!(method.reads_overlap(&append));
        assert!(clobberize(&Kind::CheckDependencies).reads_overlap(&overwrite));
    }

    #[test]
    fn allocations_and_array_methods_keep_fields_and_shapes() {
        let writes = |kind: &Kind| {
            let mut set = HeapSet::default();
            for heap in clobberize(kind).writes {
                set.add(heap);
            }
            set
        };
        let field = clobberize(&Kind::LoadOwnField {
            field: otter_vm::object::FieldLocation::inline(0),
            atom: 7,
        });
        let shapes = clobberize(&Kind::CheckShapes {
            shapes: Default::default(),
            writable: false,
            cell_proved: false,
        });
        let field_types = clobberize(&Kind::CheckFieldTypes(Default::default()));
        let base = clobberize(&Kind::LoadElementsBase { byte: 8 });
        for kind in [
            Kind::NewObject,
            Kind::NewArrayEmpty,
            Kind::NewArrayLiteral,
            Kind::NewObjectLiteral { fields: None },
        ] {
            let allocation = writes(&kind);
            assert!(!allocation.is_world(), "{kind:?}");
            assert!(!field.reads_overlap(&allocation), "{kind:?}");
            assert!(!shapes.reads_overlap(&allocation), "{kind:?}");
            assert!(base.reads_overlap(&allocation), "{kind:?}");
        }
        // A literal's values seed field types.
        assert!(field_types.reads_overlap(&writes(&Kind::NewObjectLiteral { fields: None })));
        assert!(!field_types.reads_overlap(&writes(&Kind::NewObject)));
        // An Array append or removal runs no JavaScript: it changes element
        // storage and lengths, and an append may move storage.
        let length = clobberize(&Kind::LoadArrayLength {
            array_proved: false,
        });
        for kind in [Kind::ArrayPush(Some(0)), Kind::ArrayPop(0)] {
            let method = writes(&kind);
            assert!(!method.is_world(), "{kind:?}");
            assert!(!field.reads_overlap(&method), "{kind:?}");
            assert!(!shapes.reads_overlap(&method), "{kind:?}");
            assert!(!field_types.reads_overlap(&method), "{kind:?}");
            assert!(length.reads_overlap(&method), "{kind:?}");
        }
        assert!(base.reads_overlap(&writes(&Kind::ArrayPush(Some(0)))));
        // Loose equality leaves before any pair that would convert.
        assert!(writes(&Kind::LooseEqual { negate: false }).is_empty());
        let load = Kind::LoadPropertyCached {
            pc: 0,
            length: false,
        };
        assert!(writes(&load).is_world());
    }
}

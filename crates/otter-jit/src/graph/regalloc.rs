//! Register allocation over live intervals with canonical, representation-
//! specific spill homes colored after the allocation walk.
//!
//! # Contents
//! - [`Location`] — a general register, a floating-point register, a frame
//!   slot, or a constant rematerialized at the use.
//! - [`allocate`] — assigns inputs, results, temporaries, edge moves and a
//!   provisional home per spilled value in one walk, then colors the homes by
//!   their live intervals and renames them, assigning spill slots after
//!   register allocation.
//! - [`Allocation`] — per-node and per-edge assignments plus compact
//!   streams of reconstruction locations, cold moves, saved registers and roots.
//!
//! # Invariants
//! - A memory-spilled value is stored at its definition (a phi at block
//!   entry). Register-only values materialize their homes on collecting slow
//!   paths or cold exits, before anything can read or relocate those homes.
//! - Tagged values have tagged homes; unboxed values have untagged homes.
//!   Each collecting boundary roots exactly its written live tagged homes;
//!   no other tagged home is read by the collector there.
//! - Collecting slow paths preserve only control-flow-live register values
//!   ([`super::liveness`]), through their canonical homes. A linear interval
//!   may cover paths that never ran a value's definition. Exact queries
//!   combine local use positions and block live-out sets.
//! - At a collecting boundary, a tagged home is a root exactly when a value
//!   assigned to it is live in the CFG or read by the node or its
//!   reconstruction states, and that value's home is written there: stored at
//!   its definition, or saved by the boundary's own slow path. A home never
//!   written for its current value is never a root, so no home is cleared.
//! - A guard's eager deopt recipe reads each value where it is when the guard
//!   fails: a register (saved by the shared exit handler), its home, or a
//!   constant. Recipes of calls and of nodes that may collect or throw read
//!   canonical homes or constants: their runtime paths clobber registers.
//!   An abandoned native body roots only the selected recipe's tagged homes
//!   until writeback transfers recovery values to interpreter ownership.
//! - A call spills every value live past it and leaves no value in a
//!   register. Only nodes with a returning runtime path need a register
//!   snapshot. The stub descriptor list includes the deferred paths.
//! - A value used by a node's eager deopt keeps a readable register or home
//!   until after the node's result is assigned: a result never overwrites
//!   the only location an exit still reads.
//! - Fixed arithmetic clobbers are evicted into canonical definition homes
//!   before inputs are assigned; a collecting node's clobbers move a value
//!   live past it to a free register it neither writes nor reads as a fixed
//!   input, else into that home. Inputs and temporaries avoid those
//!   registers. A probe may destroy its fixed result even on a miss.
//!   No slow-path snapshot reads the previous occupant of that register.
//! - Register decisions never depend on which slot a home gets: the walk
//!   names each home after its value, and coloring only renames homes and
//!   drops the moves that renaming makes empty.
//! - Encodable element indices and fixed shift counts reserve no register.
//! - Block entries exclude path-dead values. A dying operand's register
//!   can be reused on this path even when a sibling still needs it. The
//!   canonical spill home keeps its full linear interval.
//! - A block's entry register state is the state of its first predecessor in
//!   emission order, restricted to values live at the block; every other
//!   predecessor ends with moves that recreate it ([`Allocation::edges`]).
//!
//! # See also
//! - [`super::ir::Constraints`] — the per-node contract.
//! - [`super::arm64`] — emits the moves and nodes with these locations.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::ir::{BlockId, Constraints, Graph, InputPolicy, Kind, NodeId, Repr, ResultPolicy};
use super::liveness::{Liveness, NO_POSITION};
use super::node_set::NodeSet;
use super::registers::RegisterContract;

/// Where a value lives at one point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Location {
    Gp(u8),
    Fp(u8),
    /// A tagged slot in the leading spill region.
    TaggedSlot(u32),
    /// An untagged slot after the tagged spill region.
    UntaggedSlot(u32),
    /// A constant node, rematerialized where it is used.
    Constant(NodeId),
}

/// A move inserted before a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Move {
    pub(crate) from: Location,
    pub(crate) to: Location,
}

/// A node's immutable slice in a compiled body's boundary storage.
#[derive(Debug, Clone, Copy, Default)]
struct BoundarySlice {
    start: u32,
    end: u32,
}

impl BoundarySlice {
    fn new(start: usize, end: usize) -> Self {
        Self {
            start: u32::try_from(start).expect("boundary storage fits u32"),
            end: u32::try_from(end).expect("boundary storage fits u32"),
        }
    }

    fn get<T>(self, entries: &[T]) -> &[T] {
        &entries[self.start as usize..self.end as usize]
    }
}

/// Locations of one node.
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeAllocation {
    /// Sequential moves to run before the node.
    pub(crate) moves: Vec<Move>,
    pub(crate) inputs: SmallVec<[Location; 4]>,
    pub(crate) result: Option<Location>,
    pub(crate) gp_temps: SmallVec<[u8; 2]>,
    pub(crate) fp_temps: SmallVec<[u8; 1]>,
    // The ranges name the allocation's two contiguous recovery streams.
    // Nodes with no exits own no recovery buffers.
    eager: BoundarySlice,
    lazy: BoundarySlice,
    eager_spills: BoundarySlice,
    lazy_spills: BoundarySlice,
    /// The node's value is dead and nothing is emitted for it.
    pub(crate) skipped: bool,
    /// Registers holding live tagged and untagged values across the node,
    /// for nodes whose slow path saves them itself.
    live_registers: BoundarySlice,
    /// Exact-live registers and their canonical homes around a collecting
    /// slow path. Values absent on an OSR or another incoming path never
    /// enter this list.
    live_homes: BoundarySlice,
    /// The exact collector roots among tagged homes at this collecting
    /// boundary (a call, a collecting slow path or a loop poll), ascending.
    /// `None` for nodes that never reach a collecting boundary: no safepoint
    /// record may name them.
    rooted_tagged_homes: Option<BoundarySlice>,
}

/// Moves on one control edge, resolved in parallel at the end of the
/// predecessor.
#[derive(Debug, Clone, Default)]
pub(crate) struct EdgeMoves {
    /// Values the successor expects in other registers.
    pub(crate) moves: Vec<Move>,
    /// `(phi, input location)`: the phi's own location is final only once
    /// the successor has been allocated, so code generation pairs them.
    pub(crate) phi_inputs: Vec<(NodeId, Location)>,
}

/// The finished allocation.
#[derive(Debug, Default)]
pub(crate) struct Allocation {
    pub(crate) nodes: Vec<NodeAllocation>,
    live_registers: Vec<(Location, Repr)>,
    live_homes: Vec<(Location, Location)>,
    rooted_tagged_homes: Vec<u32>,
    recovery_locations: Vec<Location>,
    recovery_spills: Vec<Move>,
    /// Spill slot of each value that has one.
    pub(crate) spill: Homes,
    /// Values whose homes must already be valid when a register is evicted.
    /// Other homes are materialized by the collecting slow path or exit.
    pub(crate) definition_spills: NodeSet,
    /// Moves per `(predecessor, successor)` edge.
    pub(crate) edges: FxHashMap<(BlockId, BlockId), EdgeMoves>,
    pub(crate) tagged_slots: u32,
    pub(crate) untagged_slots: u32,
}

/// Colored homes and the slot counts of each region.
#[derive(Debug, Default)]
struct PlannedHomes {
    homes: Homes,
    tagged_slots: u32,
    untagged_slots: u32,
}

/// Spill homes by value, dense over node ids: the walk reads a home for
/// every frame-state value of every node.
#[derive(Debug, Clone, Default)]
pub(crate) struct Homes {
    homes: Vec<Option<Location>>,
    /// The values with a home, in the order they got it.
    values: Vec<NodeId>,
}

impl Homes {
    pub(crate) fn get(&self, value: &NodeId) -> Option<&Location> {
        self.homes.get(value.0 as usize)?.as_ref()
    }

    fn insert(&mut self, value: NodeId, home: Location) {
        let index = value.0 as usize;
        if index >= self.homes.len() {
            self.homes.resize(index + 1, None);
        }
        if self.homes[index].replace(home).is_none() {
            self.values.push(value);
        }
    }

    /// Every value with a home and the home, in the order they got it.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (NodeId, Location)> + '_ {
        self.values.iter().map(|&value| (value, self[&value]))
    }
}

impl std::ops::Index<&NodeId> for Homes {
    type Output = Location;

    fn index(&self, value: &NodeId) -> &Location {
        self.get(value).expect("a value with a home")
    }
}

impl Allocation {
    pub(crate) fn node(&self, id: NodeId) -> &NodeAllocation {
        &self.nodes[id.0 as usize]
    }

    pub(crate) fn eager_locations(&self, id: NodeId) -> &[Location] {
        self.node(id).eager.get(&self.recovery_locations)
    }

    pub(crate) fn lazy_locations(&self, id: NodeId) -> &[Location] {
        self.node(id).lazy.get(&self.recovery_locations)
    }

    pub(crate) fn eager_spills(&self, id: NodeId) -> &[Move] {
        self.node(id).eager_spills.get(&self.recovery_spills)
    }

    /// Pending stores on a post-effect recipe, used by the symbolic verifier.
    #[cfg(any(debug_assertions, test))]
    pub(super) fn lazy_spills(&self, id: NodeId) -> &[Move] {
        self.node(id).lazy_spills.get(&self.recovery_spills)
    }

    pub(crate) fn live_registers(&self, id: NodeId) -> &[(Location, Repr)] {
        self.node(id).live_registers.get(&self.live_registers)
    }

    pub(crate) fn live_homes(&self, id: NodeId) -> &[(Location, Location)] {
        self.node(id).live_homes.get(&self.live_homes)
    }

    pub(crate) fn rooted_tagged_homes(&self, id: NodeId) -> Option<&[u32]> {
        Some(
            self.node(id)
                .rooted_tagged_homes?
                .get(&self.rooted_tagged_homes),
        )
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    pub(super) fn record_leaf_registers_for_test(
        &mut self,
        id: NodeId,
        registers: impl IntoIterator<Item = (Location, Repr)>,
    ) {
        let start = self.live_registers.len();
        self.live_registers.extend(registers);
        self.nodes[id.0 as usize].live_registers =
            BoundarySlice::new(start, self.live_registers.len());
    }

    /// Every general register any node, move or edge names, as a bit mask.
    #[cfg_attr(target_arch = "x86_64", allow(dead_code))]
    pub(crate) fn used_gp(&self) -> u32 {
        fn mark(mask: &mut u32, location: Location) {
            if let Location::Gp(register) = location {
                *mask |= 1 << register;
            }
        }
        let mut mask = 0;
        for node in &self.nodes {
            for &location in node.inputs.iter().chain(node.result.iter()) {
                mark(&mut mask, location);
            }
            for &register in &node.gp_temps {
                mask |= 1 << register;
            }
            for movement in node.moves.iter() {
                mark(&mut mask, movement.from);
                mark(&mut mask, movement.to);
            }
        }
        for &location in &self.recovery_locations {
            mark(&mut mask, location);
        }
        for movement in &self.recovery_spills {
            mark(&mut mask, movement.from);
            mark(&mut mask, movement.to);
        }
        for &(location, _) in &self.live_registers {
            mark(&mut mask, location);
        }
        for &(register, home) in &self.live_homes {
            mark(&mut mask, register);
            mark(&mut mask, home);
        }
        for edge in self.edges.values() {
            for movement in &edge.moves {
                mark(&mut mask, movement.from);
                mark(&mut mask, movement.to);
            }
            for &(_, location) in &edge.phi_inputs {
                mark(&mut mask, location);
            }
        }
        mask
    }

    /// Tagged homes a finalized cold reconstruction recipe reads, ascending.
    /// Native SSA execution is abandoned at this boundary, so its future
    /// reads keep no home alive. Recipes already contain every frame of an
    /// inline chain, including the descendant entry bindings. Each of these
    /// homes is written before writeback can collect: at its value's
    /// definition or by the exit's cold moves. Register values are decoded
    /// before anything collects and root nothing.
    pub(crate) fn recipe_tagged_homes(locations: &[Location]) -> Vec<u32> {
        let mut homes: Vec<u32> = locations
            .iter()
            .filter_map(|&location| match location {
                Location::TaggedSlot(slot) => Some(slot),
                Location::UntaggedSlot(_)
                | Location::Constant(_)
                | Location::Gp(_)
                | Location::Fp(_) => None,
            })
            .collect();
        homes.sort_unstable();
        homes.dedup();
        homes
    }
}

/// The registers of `mask`, lowest first.
fn bits(mut mask: u32) -> impl Iterator<Item = u8> {
    std::iter::from_fn(move || {
        (mask != 0).then(|| {
            let register = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            register
        })
    })
}

/// Register file state of one class.
#[derive(Debug, Clone)]
struct RegisterFile {
    values: [Option<NodeId>; 32],
    /// Registers holding a value, as a mask of [`Self::values`].
    occupied: u32,
    blocked: u32,
    allocatable: u32,
}

impl RegisterFile {
    fn new(registers: &[u8]) -> Self {
        Self {
            values: [None; 32],
            occupied: 0,
            blocked: 0,
            allocatable: registers.iter().fold(0, |mask, &r| mask | (1 << r)),
        }
    }

    /// Free, unblocked allocatable registers, lowest first.
    fn free_unblocked(&self) -> impl Iterator<Item = u8> + use<> {
        bits(self.allocatable & !self.occupied & !self.blocked)
    }

    fn holder(&self, register: u8) -> Option<NodeId> {
        self.values[register as usize]
    }

    /// Registers holding a value, lowest first, as of this call.
    fn held(&self) -> impl Iterator<Item = u8> + use<> {
        bits(self.occupied)
    }
}

/// One value's registers and additional linear lifetime across loops.
#[derive(Debug, Clone, Copy, Default)]
struct ValueState {
    gp: u32,
    fp: u32,
    /// The last back edge of a loop the value is defined before and used
    /// in, which keeps it live through every iteration; zero when none.
    loop_end: u32,
}

struct Allocator<'g> {
    registers: RegisterContract,
    graph: &'g Graph,
    /// Every frame state's values, flattened once.
    states: &'g super::ir::StateValues,
    layout: &'g [BlockId],
    /// Per node, indexed by its id.
    values: Vec<ValueState>,
    gp: RegisterFile,
    fp: RegisterFile,
    out: Allocation,
    /// Per block, indexed by its id.
    entry_states: Vec<Option<Vec<(NodeId, Location)>>>,
    exit_states: Vec<Option<Vec<(NodeId, Location)>>>,
    current: NodeId,
    /// Control-flow liveness, including deopt frame-state uses.
    liveness: Liveness,
    /// Values a loop's back edge feeds into a header phi, with that phi: the
    /// value prefers the phi's register, so the edge needs no move.
    phi_hints: FxHashMap<NodeId, NodeId>,
}

/// Values that share one canonical home over the hull of their intervals.
struct HomeBundle {
    start: u32,
    end: u32,
    tagged: bool,
    values: Vec<NodeId>,
}

/// Allocate `graph` in `layout` order.
pub(crate) fn allocate(
    graph: &Graph,
    layout: &[BlockId],
    registers: RegisterContract,
) -> Allocation {
    registers.validate();
    let states = graph.all_state_values();
    let liveness = Liveness::compute(graph, layout, &states);
    let mut nodes = Vec::with_capacity(graph.nodes.len());
    nodes.resize_with(graph.nodes.len(), NodeAllocation::default);
    let mut allocator = Allocator {
        states: &states,
        registers,
        graph,
        layout,
        values: vec![ValueState::default(); graph.nodes.len()],
        gp: RegisterFile::new(registers.general),
        fp: RegisterFile::new(registers.floating),
        out: Allocation {
            nodes,
            ..Allocation::default()
        },
        entry_states: vec![None; graph.blocks.len()],
        exit_states: vec![None; graph.blocks.len()],
        current: NodeId(0),
        liveness,
        phi_hints: FxHashMap::default(),
    };
    allocator.prepare_loops();
    allocator.walk();
    let homes = allocator.plan_homes();
    allocator.place_homes(homes);
    allocator.plan_rooted_tagged_homes();
    allocator.out
}

impl<'g> Allocator<'g> {
    /// Project complete CFG/state/input liveness onto final physical homes
    /// at every collecting boundary, keeping only homes written for their
    /// current value: a definition spill, or a register this boundary's own
    /// slow path saves. A call leaves every value live past it in its home.
    fn plan_rooted_tagged_homes(&mut self) {
        // Only these homes are written by a definition in the tagged region.
        // The same list is queried at every collecting boundary.
        let definitions: Vec<_> = self
            .out
            .spill
            .iter()
            .filter_map(|(value, home)| match home {
                Location::TaggedSlot(slot) if self.out.definition_spills.contains(&value) => {
                    Some((value, slot))
                }
                _ => None,
            })
            .collect();
        let mut read_at = vec![u32::MAX; self.graph.nodes.len()];
        let mut rooted = Vec::new();
        for &block in self.layout {
            let data = self.graph.block(block);
            let control = data
                .control
                .into_iter()
                .filter(|&control| matches!(self.graph.node(control).kind, Kind::JumpLoop(_)));
            for node in data.body.iter().copied().chain(control) {
                let data = self.graph.node(node);
                let properties = data.kind.properties();
                if !properties.call
                    && !properties.may_collect
                    && !matches!(data.kind, Kind::JumpLoop(_))
                {
                    continue;
                }
                for read in data.inputs.iter().copied().chain(
                    [data.eager, data.lazy]
                        .into_iter()
                        .flatten()
                        .flat_map(|state| self.states.of(state).iter().copied()),
                ) {
                    read_at[read.0 as usize] = node.0;
                }
                rooted.clear();
                rooted.extend(self.out.live_homes(node).iter().filter_map(
                    |&(_, home)| match home {
                        Location::TaggedSlot(slot) => Some(slot),
                        _ => None,
                    },
                ));
                for &(value, slot) in &definitions {
                    // The result's home may still contain an earlier colored occupant.
                    if value != node
                        && (read_at[value.0 as usize] == node.0
                            || self.liveness.is_live_after(block, node, value))
                    {
                        rooted.push(slot);
                    }
                }
                rooted.sort_unstable();
                rooted.dedup();
                let start = self.out.rooted_tagged_homes.len();
                self.out.rooted_tagged_homes.extend_from_slice(&rooted);
                self.out.nodes[node.0 as usize].rooted_tagged_homes = Some(BoundarySlice::new(
                    start,
                    self.out.rooted_tagged_homes.len(),
                ));
            }
        }
    }

    /// Snapshot registers for a helper that returns to the node. Reentrant
    /// or allocating helpers also need the corresponding canonical homes;
    /// noncollecting leaves save the registers in untraced temporary space.
    fn record_live_boundary(
        &mut self,
        block: BlockId,
        node: NodeId,
        eager_values: &[NodeId],
        slow_inputs: &[NodeId],
        collecting: bool,
    ) {
        let registers_start = self.out.live_registers.len();
        let homes_start = self.out.live_homes.len();
        for float in [false, true] {
            for register in self.file(float).held() {
                if let Some(value) = self.file(float).holder(register)
                    && (self.liveness.is_live_after(block, node, value)
                        || eager_values.contains(&value)
                        || slow_inputs.contains(&value))
                {
                    let location = Self::register_location(float, register);
                    self.out
                        .live_registers
                        .push((location, self.graph.node(value).repr));
                    if collecting {
                        let home = self.canonical_location(value);
                        self.out.live_homes.push((location, home));
                    }
                }
            }
        }
        let assigned = &mut self.out.nodes[node.0 as usize];
        assigned.live_registers =
            BoundarySlice::new(registers_start, self.out.live_registers.len());
        assigned.live_homes = BoundarySlice::new(homes_start, self.out.live_homes.len());
    }

    // ------------------------------------------------------------------
    // Positions and uses
    // ------------------------------------------------------------------

    fn prepare_loops(&mut self) {
        let graph = self.graph;
        // A value used inside a loop but defined before it stays live until
        // every back edge of the loop.
        let mut loops = Vec::new();
        for &block in self.layout {
            let data = graph.block(block);
            if !data.is_loop {
                continue;
            }
            // A loop header's last predecessor is its back edge.
            for &phi in &data.phis {
                if let Some(&input) = graph.node(phi).inputs.last()
                    && input != phi
                {
                    self.phi_hints.entry(input).or_insert(phi);
                }
            }
            let start = self.liveness.positions.block(block).start;
            let end = data
                .predecessors
                .iter()
                .filter_map(|&predecessor| graph.block(predecessor).control)
                .map(|control| self.pos(control))
                .filter(|&at| at != NO_POSITION && at >= start)
                .max();
            if let Some(end) = end {
                loops.push((start, end));
            }
        }
        if loops.is_empty() {
            return;
        }
        let used: Vec<NodeId> = (0..self.values.len() as u32)
            .map(NodeId)
            .filter(|&value| self.is_used(value))
            .collect();
        // An extension may make a value used inside an enclosing loop.
        loop {
            let mut changed = false;
            for &(start, end) in &loops {
                for &value in &used {
                    let defined = self.pos(value);
                    if defined != NO_POSITION && defined >= start {
                        continue;
                    }
                    let loop_end = self.values[value.0 as usize].loop_end;
                    let uses = self.uses_of(value);
                    let first_inside = uses.partition_point(|&at| at < start);
                    let used_inside = uses.get(first_inside).is_some_and(|&at| at <= end)
                        || (start..=end).contains(&loop_end);
                    let last = uses.last().copied().unwrap_or(0).max(loop_end);
                    if used_inside && last < end {
                        self.values[value.0 as usize].loop_end = end;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn pos(&self, node: NodeId) -> u32 {
        self.liveness.positions.node(node)
    }

    fn is_used(&self, value: NodeId) -> bool {
        !self.uses_of(value).is_empty()
    }

    /// The sorted, distinct positions that read `value`.
    fn uses_of(&self, value: NodeId) -> &[u32] {
        self.liveness.positions.of(value)
    }

    fn last_use(&self, value: NodeId) -> u32 {
        let state = self.values[value.0 as usize];
        self.uses_of(value)
            .last()
            .copied()
            .unwrap_or(0)
            .max(state.loop_end)
    }

    /// Next use of `value` strictly after `at`, if any.
    fn next_use_after(&self, value: NodeId, at: u32) -> Option<u32> {
        let uses = self.uses_of(value);
        let index = uses.partition_point(|&use_at| use_at <= at);
        uses.get(index).copied().or_else(|| {
            let loop_end = self.values[value.0 as usize].loop_end;
            (loop_end > at).then_some(loop_end)
        })
    }

    /// Whether `value` is read after `at`: some next use exists exactly
    /// when its last use, loop extension included, lies past `at`.
    fn is_live_after(&self, value: NodeId, at: u32) -> bool {
        self.last_use(value) > at
    }

    // ------------------------------------------------------------------
    // Register state
    // ------------------------------------------------------------------

    fn is_float(&self, value: NodeId) -> bool {
        self.graph.node(value).repr.is_float()
    }

    fn file(&mut self, float: bool) -> &mut RegisterFile {
        if float { &mut self.fp } else { &mut self.gp }
    }

    fn registers_of(&self, value: NodeId) -> u32 {
        let state = self.values[value.0 as usize];
        if self.graph.node(value).repr.is_float() {
            state.fp
        } else {
            state.gp
        }
    }

    fn register_location(float: bool, register: u8) -> Location {
        if float {
            Location::Fp(register)
        } else {
            Location::Gp(register)
        }
    }

    /// Current location of `value` (register preferred).
    fn location_of(&mut self, value: NodeId) -> Option<Location> {
        if self.graph.node(value).kind.is_constant() {
            return Some(Location::Constant(value));
        }
        let registers = self.registers_of(value);
        if registers != 0 {
            return Some(Self::register_location(
                self.is_float(value),
                registers.trailing_zeros() as u8,
            ));
        }
        let home = self.out.spill.get(&value).copied();
        if home.is_some() {
            self.out.definition_spills.insert(value);
        }
        home
    }

    fn bind(&mut self, value: NodeId, register: u8) {
        let float = self.is_float(value);
        let file = self.file(float);
        file.values[register as usize] = Some(value);
        file.occupied |= 1 << register;
        debug_assert!(self.is_used(value), "a bound value is read");
        let state = &mut self.values[value.0 as usize];
        if float {
            state.fp |= 1 << register;
        } else {
            state.gp |= 1 << register;
        }
    }

    fn unbind(&mut self, float: bool, register: u8) {
        let file = self.file(float);
        let Some(value) = file.values[register as usize].take() else {
            return;
        };
        file.occupied &= !(1 << register);
        let state = &mut self.values[value.0 as usize];
        if float {
            state.fp &= !(1 << register);
        } else {
            state.gp &= !(1 << register);
        }
    }

    fn ensure_spill_slot(&mut self, value: NodeId) -> Location {
        self.out.definition_spills.insert(value);
        self.ensure_home(value)
    }

    fn ensure_home(&mut self, value: NodeId) -> Location {
        if let Some(&slot) = self.out.spill.get(&value) {
            return slot;
        }
        // A provisional home named by the value itself; homes are colored
        // once the walk has discovered them all (see `place_homes`).
        let slot = if self.graph.node(value).repr == Repr::Tagged {
            Location::TaggedSlot(value.0)
        } else {
            Location::UntaggedSlot(value.0)
        };
        self.out.spill.insert(value, slot);
        slot
    }

    /// Make `value` reachable without `register`: keep it in another
    /// register, its slot, or a constant.
    fn evict(&mut self, float: bool, register: u8) {
        let Some(value) = self.file(float).holder(register) else {
            return;
        };
        self.unbind(float, register);
        let at = self.pos(self.current);
        if !self.is_live_after(value, at.saturating_sub(1)) {
            return;
        }
        if self.graph.node(value).kind.is_constant() || self.registers_of(value) != 0 {
            return;
        }
        self.ensure_spill_slot(value);
    }

    /// A free unblocked register, evicting the value used furthest away.
    /// The register of the loop phi `value` feeds on its back edge, when
    /// that register is free here: the phi's own value is dead, so the
    /// edge carries `value` in place.
    fn phi_hint(&self, value: NodeId, float: bool) -> Option<u8> {
        let phi = *self.phi_hints.get(&value)?;
        let register = match self.out.nodes[phi.0 as usize].result? {
            Location::Gp(register) if !float => register,
            Location::Fp(register) if float => register,
            _ => return None,
        };
        let file = if float { &self.fp } else { &self.gp };
        (file.allocatable & !file.occupied & !file.blocked & (1 << register) != 0)
            .then_some(register)
    }

    fn take_register(&mut self, float: bool) -> u8 {
        if let Some(register) = self.file(float).free_unblocked().next() {
            return register;
        }
        let at = self.pos(self.current);
        let file = if float { &self.fp } else { &self.gp };
        let mut best: Option<(u8, u32)> = None;
        for register in bits(file.occupied & file.allocatable & !file.blocked) {
            let Some(value) = file.values[register as usize] else {
                continue;
            };
            let distance = self
                .next_use_after(value, at.saturating_sub(1))
                .unwrap_or(u32::MAX);
            if best.is_none_or(|(_, best_distance)| distance > best_distance) {
                best = Some((register, distance));
            }
        }
        let (register, _) = best.expect("an unblocked allocatable register");
        self.evict(float, register);
        register
    }

    fn block_register(&mut self, float: bool, register: u8) {
        self.file(float).blocked |= 1 << register;
    }

    fn emit_move(&mut self, from: Location, to: Location) {
        if from != to {
            let current = self.current.0 as usize;
            self.out.nodes[current].moves.push(Move { from, to });
        }
    }

    /// Put `value` into a register of its class, preferring one it already
    /// occupies; the register is blocked for the current node.
    fn input_register(&mut self, value: NodeId) -> u8 {
        let float = self.is_float(value);
        let registers = self.registers_of(value);
        if registers != 0 {
            let register = registers.trailing_zeros() as u8;
            self.block_register(float, register);
            return register;
        }
        let from = self
            .location_of(value)
            .expect("a live value has a location");
        let register = self.take_register(float);
        self.bind(value, register);
        self.block_register(float, register);
        self.emit_move(from, Self::register_location(float, register));
        register
    }

    /// Put `value` into exactly `register`.
    fn fixed_input(&mut self, value: NodeId, register: u8) {
        let float = self.is_float(value);
        assert!(
            !float,
            "a fixed general input cannot have floating representation"
        );
        if self.file(float).holder(register) == Some(value) {
            self.block_register(float, register);
            return;
        }
        let from = self
            .location_of(value)
            .expect("a live value has a location");
        if self.file(float).holder(register).is_some() {
            // Move the occupant aside when it stays live. A call keeps no
            // register: there its slot holds it.
            let occupant = self.file(float).holder(register).expect("an occupant");
            let at = self.pos(self.current);
            self.unbind(float, register);
            let call = self.graph.node(self.current).kind.properties().call;
            if call
                && self.is_live_after(occupant, at.saturating_sub(1))
                && !self.graph.node(occupant).kind.is_constant()
                && self.registers_of(occupant) == 0
            {
                self.ensure_spill_slot(occupant);
            } else if self.is_live_after(occupant, at.saturating_sub(1))
                && !self.graph.node(occupant).kind.is_constant()
                && self.registers_of(occupant) == 0
            {
                let free = self.file(float).free_unblocked().find(|&r| r != register);
                if let Some(free) = free {
                    self.emit_move(
                        Self::register_location(float, register),
                        Self::register_location(float, free),
                    );
                    self.bind(occupant, free);
                } else {
                    self.ensure_spill_slot(occupant);
                }
            }
        }
        self.emit_move(from, Self::register_location(float, register));
        self.bind(value, register);
        self.block_register(float, register);
    }

    /// Release every register whose value has no use after `at`.
    fn release_dead(&mut self, at: u32) {
        for float in [false, true] {
            for register in self.file(float).held() {
                let Some(value) = self.file(float).holder(register) else {
                    continue;
                };
                if !self.is_live_after(value, at) {
                    self.unbind(float, register);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // The walk
    // ------------------------------------------------------------------

    fn walk(&mut self) {
        let graph = self.graph;
        for (layout_index, &block) in self.layout.iter().enumerate() {
            let data = graph.block(block);
            let start = self.liveness.positions.block(block).start;
            if layout_index != 0 {
                self.restore_entry_state(block, start);
            }
            for &phi in &data.phis {
                self.current = phi;
                self.allocate_phi(phi, block);
            }
            self.gp.blocked = 0;
            self.fp.blocked = 0;
            for &node in &data.body {
                self.current = node;
                self.allocate_node(node, block);
            }
            if let Some(control) = data.control {
                self.current = control;
                self.allocate_control(control, block);
            }
        }
    }

    fn restore_entry_state(&mut self, block: BlockId, start: u32) {
        for float in [false, true] {
            for register in self.file(float).held() {
                self.unbind(float, register);
            }
        }
        let Some(state) = self.entry_states[block.0 as usize].clone() else {
            return;
        };
        for (value, location) in state {
            if !self.is_live_after(value, start.saturating_sub(1)) {
                continue;
            }
            match location {
                Location::Gp(register) | Location::Fp(register) => self.bind(value, register),
                _ => {}
            }
        }
    }

    fn allocate_phi(&mut self, phi: NodeId, block: BlockId) {
        let float = self.is_float(phi);
        if !self.is_used(phi) {
            // A phi nothing reads.
            self.out.nodes[phi.0 as usize].skipped = true;
            return;
        }
        let first = self.graph.block(block).predecessors.first().copied();
        let preferred = first.and_then(|predecessor| {
            let input = *self.graph.node(phi).inputs.first()?;
            let exit = self.exit_states[predecessor.0 as usize].as_ref()?;
            exit.iter()
                .find(|(value, _)| *value == input)
                .and_then(|(_, location)| match *location {
                    Location::Gp(register) if !float => Some(register),
                    Location::Fp(register) if float => Some(register),
                    _ => None,
                })
        });
        let register = preferred
            .filter(|&register| {
                let file = if float { &self.fp } else { &self.gp };
                file.allocatable & (1 << register) != 0 && file.holder(register).is_none()
            })
            .or_else(|| self.file(float).free_unblocked().next());
        let location = match register {
            Some(register) => {
                self.bind(phi, register);
                Self::register_location(float, register)
            }
            None => self.ensure_spill_slot(phi),
        };
        self.out.nodes[phi.0 as usize].result = Some(location);
    }

    /// Reserve implicit writes before any input can be placed in their
    /// registers. Discovery and final assignment use the same eviction order.
    fn prepare_constraints(&mut self, constraints: &Constraints, collecting: bool) -> u32 {
        let validate = |register: u8| {
            assert!(
                register < 32 && self.gp.allocatable & (1 << register) != 0,
                "fixed general register must belong to the allocation pool"
            );
        };
        let mut clobbers = 0;
        for &register in &constraints.fixed_gp_clobbers {
            validate(register);
            let bit = 1 << register;
            assert_eq!(clobbers & bit, 0, "duplicate fixed general clobber");
            clobbers |= bit;
        }
        for &policy in &constraints.inputs {
            if let InputPolicy::FixedGp(register) | InputPolicy::FixedGpOrConstant(register) =
                policy
            {
                validate(register);
                assert_eq!(
                    clobbers & (1 << register),
                    0,
                    "an input cannot occupy an implicit clobber"
                );
            }
        }
        if let ResultPolicy::FixedGp(register) = constraints.result {
            validate(register);
        }
        // A collecting node's slow path already preserves registers through
        // homes, so a value its implicit writes displace and that stays live
        // past it moves to a register the node neither writes nor takes as a
        // fixed input, when one is free: the fast path then stores no home.
        let mut fixed_inputs = 0;
        for &policy in &constraints.inputs {
            if let InputPolicy::FixedGp(register) | InputPolicy::FixedGpOrConstant(register) =
                policy
            {
                fixed_inputs |= 1 << register;
            }
        }
        self.gp.blocked = clobbers | fixed_inputs;
        self.fp.blocked = 0;
        for &register in &constraints.fixed_gp_clobbers {
            if collecting {
                self.evict_aside(register);
            } else {
                self.evict(false, register);
            }
        }
        self.gp.blocked = clobbers;
        clobbers
    }

    /// [`Self::evict`] of a general register that keeps a value still live
    /// after the current node in a free unblocked register when one exists.
    fn evict_aside(&mut self, register: u8) {
        let Some(value) = self.gp.holder(register) else {
            return;
        };
        let at = self.pos(self.current);
        if self.is_live_after(value, at)
            && !self.graph.node(value).kind.is_constant()
            && self.registers_of(value) == 1 << register
            && let Some(free) = self.gp.free_unblocked().next()
        {
            self.unbind(false, register);
            self.emit_move(Location::Gp(register), Location::Gp(free));
            self.bind(value, free);
            return;
        }
        self.evict(false, register);
    }

    /// Fixed words move first so other inputs cannot consume their registers.
    /// Immediate fixed-count inputs do not enter that pass.
    fn allocate_inputs(
        &mut self,
        values: &[NodeId],
        constraints: &Constraints,
    ) -> SmallVec<[Location; 4]> {
        assert_eq!(
            values.len(),
            constraints.inputs.len(),
            "one policy per input"
        );
        let graph = self.graph;
        let mut inputs: SmallVec<[Location; 4]> = values.iter().map(|_| Location::Gp(0)).collect();
        for (index, (&input, policy)) in values.iter().zip(&constraints.inputs).enumerate() {
            if let InputPolicy::FixedGp(register) | InputPolicy::FixedGpOrConstant(register) =
                *policy
                && !(matches!(policy, InputPolicy::FixedGpOrConstant(_))
                    && graph.node(input).kind.is_constant())
            {
                self.fixed_input(input, register);
                inputs[index] = Location::Gp(register);
            }
        }
        for (index, (&input, policy)) in values.iter().zip(&constraints.inputs).enumerate() {
            inputs[index] = match *policy {
                InputPolicy::RegisterOrUnsigned(limit) if matches!(graph.node(input).kind, Kind::ConstInt32(n) if (0..=i32::from(limit)).contains(&n)) => {
                    Location::Constant(input)
                }
                InputPolicy::Register | InputPolicy::RegisterOrUnsigned(_) => {
                    let register = self.input_register(input);
                    Self::register_location(self.is_float(input), register)
                }
                InputPolicy::Any => {
                    let location = self.location_of(input).expect("a live input");
                    match location {
                        Location::Gp(register) => self.block_register(false, register),
                        Location::Fp(register) => self.block_register(true, register),
                        _ => {}
                    }
                    location
                }
                InputPolicy::Home => {
                    if graph.node(input).kind.is_constant() {
                        Location::Constant(input)
                    } else {
                        self.ensure_spill_slot(input)
                    }
                }
                InputPolicy::RegisterOrConstant | InputPolicy::FixedGpOrConstant(_)
                    if graph.node(input).kind.is_constant() =>
                {
                    Location::Constant(input)
                }
                InputPolicy::RegisterOrConstant => {
                    let register = self.input_register(input);
                    Self::register_location(self.is_float(input), register)
                }
                InputPolicy::FixedGp(_) | InputPolicy::FixedGpOrConstant(_) => inputs[index],
            };
        }
        inputs
    }

    fn allocate_node(&mut self, node: NodeId, block: BlockId) {
        let graph = self.graph;
        let data = graph.node(node);
        let at = self.pos(node);
        let properties = data.kind.properties();
        if data.repr != Repr::None
            && !properties.effectful
            && !properties.eager_deopt
            && !self.is_used(node)
        {
            self.out.nodes[node.0 as usize].skipped = true;
            return;
        }
        let constraints = data.kind.constraints(data.inputs.len(), &self.registers);
        let fixed_clobbers = self.prepare_constraints(&constraints, properties.may_collect);
        self.out.nodes[node.0 as usize].inputs = self.allocate_inputs(&data.inputs, &constraints);
        if properties.call {
            self.spill_all_live(at);
        } else if let ResultPolicy::FixedGp(register) = constraints.result {
            // A probe can use the result as scratch before falling through
            // to its collecting helper. Evict after fixing the inputs (an
            // input move may already preserve the occupant), while all
            // operand registers are still blocked. Saving the old register
            // on a miss would overwrite a live root with probe scratch.
            assert!(
                !self.out.node(node).inputs.contains(&Location::Gp(register)),
                "a destructive result cannot alias a probe input"
            );
            self.evict_aside(register);
            self.block_register(false, register);
        }
        // Temporaries.
        let mut gp_temps = SmallVec::new();
        for _ in 0..constraints.gp_temps {
            let register = self.take_register(false);
            self.block_register(false, register);
            gp_temps.push(register);
        }
        let mut fp_temps = SmallVec::new();
        for _ in 0..constraints.fp_temps {
            let register = self.take_register(true);
            self.block_register(true, register);
            fp_temps.push(register);
        }
        self.out.nodes[node.0 as usize].gp_temps = gp_temps;
        self.out.nodes[node.0 as usize].fp_temps = fp_temps;
        // Inputs whose last use is this node die before the result unless an
        // eager deopt of this node still reads them.
        let eager_values: &[NodeId] = data.eager.map_or(&[], |state| self.states.of(state));
        // These register operands feed collecting misses even when neither
        // the continuation nor the eager state reads them.
        let slow_inputs: &[NodeId] = match data.kind {
            Kind::PrimitiveAdd { .. } => &data.inputs[..2],
            Kind::StringCharCodeAt { .. }
            | Kind::StorePackedAppend
            | Kind::AppendArrayCharCodes
            | Kind::ArrayPushMany(_) => &data.inputs,
            _ => &[],
        };
        for &input in &data.inputs {
            if (!self.is_live_after(input, at) || !self.liveness.is_live_after(block, node, input))
                && !eager_values.contains(&input)
                && !slow_inputs.contains(&input)
            {
                let float = self.is_float(input);
                let mut registers = self.registers_of(input);
                while registers != 0 {
                    let register = registers.trailing_zeros() as u8;
                    registers &= registers - 1;
                    self.unbind(float, register);
                    // A dying input's register may hold the result.
                    self.file(float).blocked &= !(1 << register);
                }
            }
        }
        // Releasing a dying input cannot reopen an implicit write for a
        // temporary or an ordinary result.
        self.gp.blocked |= fixed_clobbers;
        if !properties.call && (properties.may_collect || !data.kind.slow_path_stubs().is_empty()) {
            self.record_live_boundary(
                block,
                node,
                eager_values,
                slow_inputs,
                properties.may_collect,
            );
        }
        // Result.
        if data.repr != Repr::None && constraints.result != ResultPolicy::None {
            let float = data.repr.is_float();
            let register = match constraints.result {
                ResultPolicy::FixedGp(register) => {
                    assert!(
                        !float,
                        "a fixed general result cannot have floating representation"
                    );
                    debug_assert!(self.gp.holder(register).is_none());
                    register
                }
                ResultPolicy::Register | ResultPolicy::None => self
                    .phi_hint(node, float)
                    .unwrap_or_else(|| self.take_register(float)),
            };
            if self.is_used(node) {
                self.bind(node, register);
            }
            self.block_register(float, register);
            self.out.nodes[node.0 as usize].result = Some(Self::register_location(float, register));
        }
        // Deopt locations.
        if let Some(state) = data.eager {
            let (locations, spills) = self.deopt_locations(state, Self::guard_only(&data.kind));
            self.out.nodes[node.0 as usize].eager = locations;
            self.out.nodes[node.0 as usize].eager_spills = spills;
        }
        if let Some(state) = data.lazy {
            let (locations, spills) = self.deopt_locations(state, false);
            self.out.nodes[node.0 as usize].lazy = locations;
            self.out.nodes[node.0 as usize].lazy_spills = spills;
        }
        self.release_dead(at);
        self.gp.blocked = 0;
        self.fp.blocked = 0;
    }

    /// Give every value live past `at` a slot and empty both register
    /// files.
    fn spill_all_live(&mut self, at: u32) {
        for float in [false, true] {
            for register in self.file(float).held() {
                let Some(value) = self.file(float).holder(register) else {
                    continue;
                };
                self.unbind(float, register);
                if self.is_live_after(value, at) && !self.graph.node(value).kind.is_constant() {
                    self.ensure_spill_slot(value);
                }
            }
        }
        // Values a frame state of this call reads keep a slot even when
        // nothing reads them after it: every register is gone at the exits.
        let current = self.graph.node(self.current);
        let state_values: Vec<NodeId> = current
            .eager
            .iter()
            .chain(current.lazy.iter())
            .flat_map(|&state| self.states.of(state).iter().copied())
            .collect();
        for value in state_values {
            if value != self.current && !self.graph.node(value).kind.is_constant() {
                self.ensure_spill_slot(value);
            }
        }
    }

    fn allocate_control(&mut self, control: NodeId, block: BlockId) {
        let graph = self.graph;
        let data = graph.node(control);
        let at = self.pos(control);
        let constraints = data.kind.constraints(data.inputs.len(), &self.registers);
        self.prepare_constraints(&constraints, false);
        let inputs = self.allocate_inputs(&data.inputs, &constraints);
        self.out.nodes[control.0 as usize].inputs = inputs;
        if let Some(state) = data.eager {
            let (locations, spills) = self.deopt_locations(state, Self::guard_only(&data.kind));
            self.out.nodes[control.0 as usize].eager = locations;
            self.out.nodes[control.0 as usize].eager_spills = spills;
        }
        let targets: SmallVec<[BlockId; 2]> = match data.kind {
            Kind::Jump(target) | Kind::JumpLoop(target) => smallvec::smallvec![target],
            Kind::Branch {
                if_true, if_false, ..
            } => smallvec::smallvec![if_true, if_false],
            _ => SmallVec::new(),
        };
        // Phi inputs are read at this edge: take their locations before the
        // values that die here are released.
        let mut phi_inputs: FxHashMap<BlockId, Vec<(NodeId, NodeId, Location)>> =
            FxHashMap::default();
        for &target in &targets {
            let Some(index) = graph
                .block(target)
                .predecessors
                .iter()
                .position(|&predecessor| predecessor == block)
            else {
                continue;
            };
            for &phi in &graph.block(target).phis {
                if let Some(&input) = graph.node(phi).inputs.get(index)
                    && let Some(location) = self.location_of(input)
                {
                    phi_inputs
                        .entry(target)
                        .or_default()
                        .push((phi, input, location));
                }
            }
        }
        if !data.kind.slow_path_stubs().is_empty() {
            // Backedge polls also preserve frame-state-only values if they exit.
            let eager_values: &[NodeId] = data.eager.map_or(&[], |state| self.states.of(state));
            self.record_live_boundary(
                block,
                control,
                eager_values,
                &[],
                matches!(data.kind, Kind::JumpLoop(_)),
            );
        }
        // The edge reads every value live at its target, including values
        // whose last use is this jump (a back edge extends the loop's
        // live-through values to here): take the state before releasing.
        let snapshot = self.snapshot();
        self.release_dead(at);
        for target in targets {
            let live: Vec<(NodeId, Location)> = snapshot
                .iter()
                .copied()
                .filter(|&(value, _)| self.liveness.is_live_in(target, value))
                .collect();
            let mut edge = EdgeMoves::default();
            let mut exit = live.clone();
            for &(phi, input, location) in phi_inputs.get(&target).into_iter().flatten() {
                exit.push((input, location));
                edge.phi_inputs.push((phi, location));
            }
            if let Some(entry) = &self.entry_states[target.0 as usize] {
                // A later predecessor recreates the target's entry state. A
                // value this path never defined cannot be read there.
                for &(value, to) in entry {
                    // Not in a register here: its slot, or the constant
                    // itself, recreates it.
                    let from = exit
                        .iter()
                        .find(|(candidate, _)| *candidate == value)
                        .map(|&(_, location)| location)
                        .or_else(|| self.out.spill.get(&value).copied())
                        .or_else(|| {
                            self.graph
                                .node(value)
                                .kind
                                .is_constant()
                                .then_some(Location::Constant(value))
                        });
                    if let Some(from) = from {
                        if matches!(from, Location::TaggedSlot(_) | Location::UntaggedSlot(_)) {
                            self.out.definition_spills.insert(value);
                        }
                        if from != to {
                            edge.moves.push(Move { from, to });
                        }
                    }
                }
            } else {
                self.entry_states[target.0 as usize] = Some(live);
            }
            self.exit_states[block.0 as usize] = Some(exit);
            self.out.edges.insert((block, target), edge);
        }
    }

    /// A frame-state value's only authoritative location across exits.
    fn canonical_location(&mut self, value: NodeId) -> Location {
        if self.graph.node(value).kind.is_constant() {
            Location::Constant(value)
        } else {
            self.ensure_home(value)
        }
    }

    /// Whether a node's exits leave straight from its guards, with every
    /// register intact: nothing on its paths calls into the runtime, as a
    /// loop's interrupt poll does.
    fn guard_only(kind: &Kind) -> bool {
        let properties = kind.properties();
        !properties.call
            && !properties.may_collect
            && !properties.can_throw
            && !matches!(kind, Kind::JumpLoop(_))
    }

    /// A frame state's recipe. A guard's reads each value where it is: the
    /// shared exit handler saves every register, so the exit itself is two
    /// instructions and a value needs no home for it. Any other recipe reads
    /// canonical homes, which a collecting completion has already saved and
    /// the exit's cold moves write otherwise, never on the hot path.
    fn deopt_locations(
        &mut self,
        state: super::ir::FrameStateId,
        registers: bool,
    ) -> (BoundarySlice, BoundarySlice) {
        let registers = registers && !self.states.materializes(state);
        let locations = self.out.recovery_locations.len();
        let spills = self.out.recovery_spills.len();
        for &value in self.states.of(state) {
            let from = self
                .location_of(value)
                .or(self.out.nodes[value.0 as usize].result)
                .expect("a deopt value is live");
            if registers {
                self.out.recovery_locations.push(from);
                continue;
            }
            let to = self.canonical_location(value);
            self.out.recovery_locations.push(to);
            if from != to && !matches!(to, Location::Constant(_)) {
                self.out.recovery_spills.push(Move { from, to });
            }
        }
        (
            BoundarySlice::new(locations, self.out.recovery_locations.len()),
            BoundarySlice::new(spills, self.out.recovery_spills.len()),
        )
    }

    /// Color the discovered homes by their complete live intervals: a home
    /// holds its value over every use, so any use may read or write it, and
    /// tagged and untagged homes keep separate regions.
    fn plan_homes(&self) -> PlannedHomes {
        let bundles = self.home_bundles();
        let mut out = PlannedHomes::default();
        let mut tagged: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32)>> =
            std::collections::BinaryHeap::new();
        let mut untagged: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32)>> =
            std::collections::BinaryHeap::new();
        let mut free_tagged = std::collections::BinaryHeap::new();
        let mut free_untagged = std::collections::BinaryHeap::new();
        for bundle in bundles {
            let start = bundle.start;
            let (active, free, count) = if bundle.tagged {
                (&mut tagged, &mut free_tagged, &mut out.tagged_slots)
            } else {
                (&mut untagged, &mut free_untagged, &mut out.untagged_slots)
            };
            while let Some(&std::cmp::Reverse((end, slot))) = active.peek() {
                if end >= start {
                    break;
                }
                active.pop();
                free.push(std::cmp::Reverse(slot));
            }
            let slot = free.pop().map_or_else(
                || {
                    let slot = *count;
                    *count += 1;
                    slot
                },
                |std::cmp::Reverse(slot)| slot,
            );
            active.push(std::cmp::Reverse((bundle.end, slot)));
            let home = if bundle.tagged {
                Location::TaggedSlot(slot)
            } else {
                Location::UntaggedSlot(slot)
            };
            for value in bundle.values {
                out.homes.insert(value, home);
            }
        }
        out
    }

    /// Replace every provisional home the walk named with its colored slot
    /// and drop the moves that renaming makes empty: a phi and an input
    /// bundled into one home move nothing between them.
    fn place_homes(&mut self, planned: PlannedHomes) {
        let place = |location: &mut Location| {
            if let Location::TaggedSlot(value) | Location::UntaggedSlot(value) = *location {
                *location = planned.homes[&NodeId(value)];
            }
        };
        let place_moves = |moves: &mut Vec<Move>| {
            for each in moves.iter_mut() {
                place(&mut each.from);
                place(&mut each.to);
            }
            moves.retain(|each| each.from != each.to);
        };
        for node in &mut self.out.nodes {
            place_moves(&mut node.moves);
            node.inputs.iter_mut().for_each(place);
            if let Some(result) = &mut node.result {
                place(result);
            }
        }
        self.out.recovery_locations.iter_mut().for_each(place);
        for movement in &mut self.out.recovery_spills {
            // Each move writes its own value's canonical home from a
            // register. Slot coloring cannot coalesce it into a self move.
            place(&mut movement.from);
            place(&mut movement.to);
            debug_assert_ne!(movement.from, movement.to);
        }
        for (_, home) in &mut self.out.live_homes {
            place(home);
        }
        for edge in self.out.edges.values_mut() {
            place_moves(&mut edge.moves);
            for (_, location) in &mut edge.phi_inputs {
                place(location);
            }
        }
        self.out.spill = planned.homes;
        self.out.tagged_slots = planned.tagged_slots;
        self.out.untagged_slots = planned.untagged_slots;
    }

    /// The values that share one home, in order of their first definition.
    /// A phi joins every input of its representation whose live interval
    /// overlaps no member's, bundling the phi with its inputs before spill
    /// slots are assigned: the edge into the phi then moves nothing between
    /// homes. A bundle's slot is held over its whole hull, which for a loop
    /// phi and its back-edge input is the loop.
    fn home_bundles(&self) -> Vec<HomeBundle> {
        let mut values: Vec<NodeId> = self.out.spill.iter().map(|(value, _)| value).collect();
        values.sort_unstable_by_key(|&value| (self.pos(value), value));
        let index: FxHashMap<NodeId, usize> = values
            .iter()
            .enumerate()
            .map(|(index, &value)| (value, index))
            .collect();
        let tagged = |value: NodeId| self.graph.node(value).repr == Repr::Tagged;
        let mut parent: Vec<usize> = (0..values.len()).collect();
        let mut intervals: Vec<Vec<(u32, u32)>> = values
            .iter()
            .map(|&value| {
                let start = self.pos(value);
                vec![(start, self.last_use(value).max(start))]
            })
            .collect();
        fn root(parent: &mut [usize], mut member: usize) -> usize {
            while parent[member] != member {
                parent[member] = parent[parent[member]];
                member = parent[member];
            }
            member
        }
        fn overlap(left: &[(u32, u32)], right: &[(u32, u32)]) -> bool {
            let (mut i, mut j) = (0, 0);
            while i < left.len() && j < right.len() {
                let ((a_start, a_end), (b_start, b_end)) = (left[i], right[j]);
                if a_start <= b_end && b_start <= a_end {
                    return true;
                }
                if a_end < b_end { i += 1 } else { j += 1 }
            }
            false
        }
        for (phi_index, &phi) in values.iter().enumerate() {
            if self.graph.node(phi).kind != Kind::Phi {
                continue;
            }
            for &input in &self.graph.node(phi).inputs {
                let Some(&input_index) = index.get(&input) else {
                    continue;
                };
                if tagged(input) != tagged(phi) {
                    continue;
                }
                let (a, b) = (root(&mut parent, phi_index), root(&mut parent, input_index));
                if a == b || overlap(&intervals[a], &intervals[b]) {
                    continue;
                }
                let mut merged = std::mem::take(&mut intervals[b]);
                merged.extend(std::mem::take(&mut intervals[a]));
                merged.sort_unstable();
                intervals[a] = merged;
                parent[b] = a;
            }
        }
        let mut bundles: FxHashMap<usize, HomeBundle> = FxHashMap::default();
        for (member, &value) in values.iter().enumerate() {
            let owner = root(&mut parent, member);
            let span = &intervals[owner];
            bundles
                .entry(owner)
                .or_insert_with(|| HomeBundle {
                    start: span.first().map_or(0, |&(start, _)| start),
                    end: span.iter().map(|&(_, end)| end).max().unwrap_or(0),
                    tagged: tagged(value),
                    values: Vec::new(),
                })
                .values
                .push(value);
        }
        let mut bundles: Vec<HomeBundle> = bundles.into_values().collect();
        bundles.sort_unstable_by_key(|bundle| (bundle.start, bundle.values[0]));
        bundles
    }

    fn snapshot(&self) -> Vec<(NodeId, Location)> {
        let mut state = Vec::new();
        for (float, file) in [(false, &self.gp), (true, &self.fp)] {
            for register in file.held() {
                if let Some(value) = file.holder(register) {
                    state.push((value, Self::register_location(float, register)));
                }
            }
        }
        state
    }
}

#[cfg(test)]
#[path = "regalloc_tests.rs"]
mod tests;

//! Int32 value ranges, control-flow facts and the checks they rule out.
//!
//! # Contents
//! - [`optimize`] — global Int32 intervals, arithmetic narrowed by incoming
//!   branch facts, and redundant comparisons in effect-free branch chains.
//!
//! # Invariants
//! - A node's range bounds every value it produces on any execution that
//!   reaches it. A checked operation deopts instead of producing an
//!   out-of-range value, so its range is its exact result's range clamped to
//!   int32; an unchecked one keeps the exact range only when that fits.
//! - Phis merge the ranges of their inputs. A loop phi starts from its
//!   entry inputs; a back edge that widens it moves the widened bound
//!   straight to the int32 limit, so the analysis settles in a few passes.
//! - A single-predecessor chain supplies extra range facts about immutable
//!   SSA operands. A merge, loop entry or non-local edge stops the walk.
//! - A comparison may be skipped when every feasible path through a
//!   bounded, empty suffix reaches the same phi-free target of its taken
//!   edge. Intermediate blocks contain no source effect to replay.
//! - A rewritten node computes the exact result its checked form would have
//!   produced on every execution, up to the sign of a zero no use tells
//!   apart, so frame states may record it; one that no longer deopts drops
//!   its eager state.
//!
//! # See also
//! - [`super::truncation`] — wraps the checked additions whose uses only
//!   truncate, which ranges cannot prove exact.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::builder::LoopHeader;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use otter_vm::jit::JitElementRepr;

/// An inclusive interval of int32 values, held wide so arithmetic on two
/// bounds is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    lo: i64,
    hi: i64,
}

const INT32: Range = Range {
    lo: i32::MIN as i64,
    hi: i32::MAX as i64,
};

impl Range {
    const fn new(lo: i64, hi: i64) -> Self {
        Self { lo, hi }
    }

    fn fits(self) -> bool {
        self.lo >= INT32.lo && self.hi <= INT32.hi
    }

    /// The range of a checked operation whose exact result is `self`.
    fn clamped(self) -> Self {
        Self::new(
            self.lo.clamp(INT32.lo, INT32.hi),
            self.hi.clamp(INT32.lo, INT32.hi),
        )
    }

    /// The range of an unchecked operation whose exact result is `self`.
    fn wrapped(self) -> Self {
        if self.fits() { self } else { INT32 }
    }

    fn union(self, other: Self) -> Self {
        Self::new(self.lo.min(other.lo), self.hi.max(other.hi))
    }

    fn contains(self, value: i64) -> bool {
        self.lo <= value && value <= self.hi
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let result = Self::new(self.lo.max(other.lo), self.hi.min(other.hi));
        (result.lo <= result.hi).then_some(result)
    }

    fn exclude_bound(self, value: i64) -> Option<Self> {
        let result = Self::new(
            self.lo + i64::from(self.lo == value),
            self.hi - i64::from(self.hi == value),
        );
        (result.lo <= result.hi).then_some(result)
    }

    fn add(self, other: Self) -> Self {
        Self::new(self.lo + other.lo, self.hi + other.hi)
    }

    fn sub(self, other: Self) -> Self {
        Self::new(self.lo - other.hi, self.hi - other.lo)
    }

    fn mul(self, other: Self) -> Self {
        let products = [
            self.lo * other.lo,
            self.lo * other.hi,
            self.hi * other.lo,
            self.hi * other.hi,
        ];
        Self::new(
            *products.iter().min().expect("four products"),
            *products.iter().max().expect("four products"),
        )
    }

    /// Whether a product of values in `self` and `other` can be `-0`: one
    /// factor zero and the other negative.
    fn product_may_be_minus_zero(self, other: Self) -> bool {
        (self.contains(0) && other.lo < 0) || (other.contains(0) && self.lo < 0)
    }

    /// `[0, 2^k - 1]` for the least `k` that covers `hi`.
    fn bits_up_to(hi: i64) -> Self {
        let bits = 64 - (hi.max(0) as u64).leading_zeros();
        Self::new(0, (1i64 << bits) - 1)
    }
}

/// The range a node produces from the ranges of its inputs.
fn transfer(graph: &Graph, node: NodeId, ranges: &[Option<Range>]) -> Option<Range> {
    let data = graph.node(node);
    if data.repr != Repr::Int32 {
        return None;
    }
    let input = |index: usize| -> Range {
        data.inputs
            .get(index)
            .and_then(|&input| range_of(graph, input, ranges))
            .unwrap_or(INT32)
    };
    let constant = |index: usize| -> Option<i32> {
        match graph.node(*data.inputs.get(index)?).kind {
            Kind::ConstInt32(value) => Some(value),
            _ => None,
        }
    };
    Some(match &data.kind {
        Kind::ConstInt32(value) => Range::new(i64::from(*value), i64::from(*value)),
        Kind::Phi => {
            let mut merged: Option<Range> = None;
            for &input in &data.inputs {
                if graph.node(input).repr != Repr::Int32 {
                    return Some(INT32);
                }
                if let Some(range) = range_of(graph, input, ranges) {
                    merged = Some(merged.map_or(range, |merged| merged.union(range)));
                }
            }
            merged?
        }
        Kind::Int32Add => input(0).add(input(1)).clamped(),
        Kind::Int32Sub => input(0).sub(input(1)).clamped(),
        Kind::Int32Mul | Kind::Int32MulIdentifyZeros => input(0).mul(input(1)).clamped(),
        Kind::Int32AddWrapping => input(0).add(input(1)).wrapped(),
        Kind::Int32SubWrapping => input(0).sub(input(1)).wrapped(),
        Kind::Int32MulWrapping => input(0).mul(input(1)).wrapped(),
        Kind::Int32Negate => Range::new(-input(0).hi, -input(0).lo).clamped(),
        Kind::Int32Div => {
            let magnitude = input(0).lo.abs().max(input(0).hi.abs());
            Range::new(-magnitude, magnitude).clamped()
        }
        Kind::Int32Mod => {
            let divisor = input(1).lo.abs().max(input(1).hi.abs()).max(1) - 1;
            let dividend = input(0);
            Range::new(
                if dividend.lo >= 0 {
                    0
                } else {
                    -divisor.min(-dividend.lo)
                },
                if dividend.hi <= 0 {
                    0
                } else {
                    divisor.min(dividend.hi)
                },
            )
        }
        Kind::Int32BitAnd => {
            let (a, b) = (input(0), input(1));
            match (a.lo >= 0, b.lo >= 0) {
                (true, true) => Range::new(0, a.hi.min(b.hi)),
                (true, false) => Range::new(0, a.hi),
                (false, true) => Range::new(0, b.hi),
                (false, false) => INT32,
            }
        }
        Kind::Int32BitOr | Kind::Int32BitXor => {
            let (a, b) = (input(0), input(1));
            if a.lo >= 0 && b.lo >= 0 {
                let bits = Range::bits_up_to(a.hi.max(b.hi));
                if data.kind == Kind::Int32BitOr {
                    Range::new(a.lo.max(b.lo), bits.hi)
                } else {
                    bits
                }
            } else {
                INT32
            }
        }
        Kind::Int32BitNot => Range::new(-input(0).hi - 1, -input(0).lo - 1),
        Kind::Int32ShiftLeft => match constant(1) {
            Some(count) => {
                let count = count & 31;
                Range::new(input(0).lo << count, input(0).hi << count).wrapped()
            }
            None => INT32,
        },
        Kind::Int32ShiftRight => {
            let value = input(0);
            match constant(1) {
                Some(count) => {
                    let count = count & 31;
                    Range::new(value.lo >> count, value.hi >> count)
                }
                None => Range::new(value.lo.min(0), value.hi.max(0)),
            }
        }
        Kind::Int32ShiftRightLogical => {
            // The result is checked to fit int32.
            let value = input(0);
            match constant(1) {
                Some(count) if count & 31 != 0 => {
                    let count = count & 31;
                    if value.lo >= 0 {
                        Range::new(value.lo >> count, value.hi >> count)
                    } else {
                        Range::new(0, i64::from(u32::MAX >> count))
                    }
                }
                Some(_) if value.lo >= 0 => value,
                None if value.lo >= 0 => Range::new(0, value.hi),
                _ => Range::new(0, INT32.hi),
            }
        }
        Kind::LoadElement(repr) => match repr {
            JitElementRepr::Int8 => Range::new(i64::from(i8::MIN), i64::from(i8::MAX)),
            JitElementRepr::Uint8 | JitElementRepr::Uint8Clamped => {
                Range::new(0, i64::from(u8::MAX))
            }
            JitElementRepr::Int16 => Range::new(i64::from(i16::MIN), i64::from(i16::MAX)),
            JitElementRepr::Uint16 => Range::new(0, i64::from(u16::MAX)),
            JitElementRepr::Uint32 => Range::new(0, INT32.hi),
            _ => INT32,
        },
        Kind::BooleanToInt32 => Range::new(0, 1),
        _ => INT32,
    })
}

fn range_of(graph: &Graph, node: NodeId, ranges: &[Option<Range>]) -> Option<Range> {
    match graph.node(node).kind {
        Kind::ConstInt32(value) => Some(Range::new(i64::from(value), i64::from(value))),
        _ => ranges[node.0 as usize],
    }
}

/// Reuse one interval table for arithmetic and control flow.
pub(crate) fn optimize(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    headers: &mut Vec<LoopHeader>,
    zero_insensitive: &FxHashSet<NodeId>,
) {
    let ranges = infer(graph, layout);
    narrow_arithmetic(graph, layout, &ranges, zero_insensitive);
    let decisions = branch_decisions(graph, layout, &ranges);
    if !decisions.is_empty() {
        super::fold::fold_edges(graph, layout, headers, 0, |_, node| {
            decisions.get(&node).copied()
        });
    }
}

fn infer(graph: &Graph, layout: &[BlockId]) -> Vec<Option<Range>> {
    let mut ranges = vec![None; graph.nodes.len()];
    // A phi whose backedge continues to widen an endpoint moves that
    // endpoint directly to the Int32 limit.
    loop {
        let mut changed = false;
        for &block in layout {
            let data = graph.block(block);
            for &node in data.phis.iter().chain(&data.body) {
                let Some(mut range) = transfer(graph, node, &ranges) else {
                    continue;
                };
                let slot = &mut ranges[node.0 as usize];
                if let Some(previous) = *slot
                    && graph.node(node).kind == Kind::Phi
                {
                    if range.lo < previous.lo {
                        range.lo = INT32.lo;
                    }
                    if range.hi > previous.hi {
                        range.hi = INT32.hi;
                    }
                }
                changed |= *slot != Some(range);
                *slot = Some(range);
            }
        }
        if !changed {
            return ranges;
        }
    }
}

fn narrow_arithmetic(
    graph: &mut Graph,
    layout: &[BlockId],
    ranges: &[Option<Range>],
    zero_insensitive: &FxHashSet<NodeId>,
) {
    for &block in layout {
        let mut incoming = None;
        for index in 0..graph.block(block).body.len() {
            let node = graph.block(block).body[index];
            let data = graph.node(node);
            if !matches!(data.kind, Kind::Int32Add | Kind::Int32Sub | Kind::Int32Mul) {
                continue;
            }
            let [left, right] = data.inputs[..] else {
                unreachable!("binary Int32 arithmetic");
            };
            let global = |value| range_of(graph, value, ranges).unwrap_or(INT32);
            let identifies_zeros = zero_insensitive.contains(&node);
            let rewrite = |a: Range, b: Range| match data.kind {
                Kind::Int32Add if a.add(b).fits() => Some(Kind::Int32AddWrapping),
                Kind::Int32Sub if a.sub(b).fits() => Some(Kind::Int32SubWrapping),
                Kind::Int32Mul
                    if a.mul(b).fits() && (identifies_zeros || !a.product_may_be_minus_zero(b)) =>
                {
                    Some(Kind::Int32MulWrapping)
                }
                _ => None,
            };
            let narrowed = rewrite(global(left), global(right))
                .or_else(|| {
                    let facts = incoming.get_or_insert_with(|| entry_facts(graph, block, ranges));
                    rewrite(facts.get(left, global), facts.get(right, global))
                })
                .or_else(|| {
                    (data.kind == Kind::Int32Mul && identifies_zeros)
                        .then_some(Kind::Int32MulIdentifyZeros)
                });
            if let Some(narrowed) = narrowed {
                let data = graph.node_mut(node);
                data.kind = narrowed;
                if data.kind != Kind::Int32MulIdentifyZeros {
                    data.eager = None;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Compare {
    condition: Condition,
    left: NodeId,
    right: NodeId,
    on_true: BlockId,
    on_false: BlockId,
}

impl Compare {
    fn at(graph: &Graph, control: NodeId) -> Option<Self> {
        let data = graph.node(control);
        let Kind::Branch {
            kind: BranchKind::Int32(condition),
            if_true,
            if_false,
        } = data.kind
        else {
            return None;
        };
        let [left, right] = data.inputs[..] else {
            return None;
        };
        Some(Self {
            condition,
            left,
            right,
            on_true: if_true,
            on_false: if_false,
        })
    }
}

#[derive(Clone, Default)]
struct Facts(SmallVec<[(NodeId, Range); 8]>);

impl Facts {
    fn get(&self, value: NodeId, global: impl Fn(NodeId) -> Range) -> Range {
        self.0
            .iter()
            .find(|&&(node, _)| node == value)
            .map_or_else(|| global(value), |&(_, range)| range)
    }

    fn set(&mut self, value: NodeId, range: Range) {
        if let Some((_, old)) = self.0.iter_mut().find(|(node, _)| *node == value) {
            *old = range;
        } else {
            self.0.push((value, range));
        }
    }

    fn assume(
        &mut self,
        compare: Compare,
        taken: bool,
        global: impl Fn(NodeId) -> Range + Copy,
    ) -> bool {
        let condition = if taken {
            compare.condition
        } else {
            negate(compare.condition)
        };
        let (left, right) = (compare.left, compare.right);
        if left == right {
            return matches!(
                condition,
                Condition::Equal | Condition::LessEqual | Condition::GreaterEqual
            );
        }
        let a = self.get(left, global);
        let b = self.get(right, global);
        let Some((x, y)) = constrain(condition, a, b) else {
            return false;
        };
        if a != x {
            self.set(left, x);
        }
        if b != y {
            self.set(right, y);
        }
        true
    }
}

fn negate(condition: Condition) -> Condition {
    match condition {
        Condition::Equal => Condition::NotEqual,
        Condition::NotEqual => Condition::Equal,
        Condition::Less => Condition::GreaterEqual,
        Condition::LessEqual => Condition::Greater,
        Condition::Greater => Condition::LessEqual,
        Condition::GreaterEqual => Condition::Less,
    }
}

fn constrain(condition: Condition, a: Range, b: Range) -> Option<(Range, Range)> {
    match condition {
        Condition::Equal => {
            let both = a.intersect(b)?;
            Some((both, both))
        }
        Condition::NotEqual => {
            let x = if b.lo == b.hi {
                a.exclude_bound(b.lo)?
            } else {
                a
            };
            let y = if a.lo == a.hi {
                b.exclude_bound(a.lo)?
            } else {
                b
            };
            Some((x, y))
        }
        Condition::Less | Condition::LessEqual => {
            let gap = i64::from(condition == Condition::Less);
            let x = a.intersect(Range::new(INT32.lo, b.hi - gap))?;
            let y = b.intersect(Range::new(a.lo + gap, INT32.hi))?;
            Some((x, y))
        }
        Condition::Greater | Condition::GreaterEqual => {
            let (y, x) = constrain(condition.reverse_operands(), b, a)?;
            Some((x, y))
        }
    }
}

/// Branch constraints reached through a short chain with no alternate entry.
fn entry_facts(graph: &Graph, mut block: BlockId, ranges: &[Option<Range>]) -> Facts {
    let global = |value| range_of(graph, value, ranges).unwrap_or(INT32);
    let mut chain = SmallVec::<[(Compare, bool); 8]>::new();
    for _ in 0..8 {
        let data = graph.block(block);
        let [above] = data.predecessors[..] else {
            break;
        };
        if data.is_loop {
            break;
        }
        let Some(control) = graph.block(above).control else {
            break;
        };
        if let Some(cmp) = Compare::at(graph, control) {
            let taken = cmp.on_true == block;
            let skipped = cmp.on_false == block;
            if taken == skipped {
                break;
            }
            chain.push((cmp, taken));
        } else if !matches!(graph.node(control).kind, Kind::Jump(target) if target == block) {
            break;
        }
        block = above;
    }
    let mut facts = Facts::default();
    for (comparison, taken) in chain.into_iter().rev() {
        if !facts.assume(comparison, taken, global) {
            // Keep static ranges for code on an infeasible path.
            return Facts::default();
        }
    }
    facts
}

/// Skip a comparison whose taken edge and every feasible alternative
/// reach the same block. The comparison and its intermediate paths are pure.
fn branch_decisions(
    graph: &Graph,
    layout: &[BlockId],
    ranges: &[Option<Range>],
) -> FxHashMap<NodeId, bool> {
    let global = |value| range_of(graph, value, ranges).unwrap_or(INT32);
    let mut decisions = FxHashMap::default();
    for &block in layout {
        let Some(control) = graph.block(block).control else {
            continue;
        };
        let Some(cmp) = Compare::at(graph, control) else {
            continue;
        };
        let mut on_true = Facts::default();
        let mut on_false = Facts::default();
        let can_take = on_true.assume(cmp, true, global);
        let can_skip = on_false.assume(cmp, false, global);
        if !can_take || !can_skip {
            decisions.insert(control, can_take);
            continue;
        }

        // Trace an equality arm only. The equality pins one side and may
        // let the remaining comparisons cover that arm without replay.
        let (taken, other, facts, equality_goes_true) = match cmp.condition {
            Condition::Equal => (cmp.on_true, cmp.on_false, on_true, true),
            Condition::NotEqual => (cmp.on_false, cmp.on_true, on_false, false),
            _ => continue,
        };
        if global(cmp.left).lo != global(cmp.left).hi
            && global(cmp.right).lo != global(cmp.right).hi
        {
            continue;
        }
        let Some(target) = jump_target(graph, taken) else {
            continue;
        };
        let mut remaining = 8;
        if graph.block(target).phis.is_empty()
            && !graph.block(target).is_loop
            && reaches(graph, other, target, facts, global, &mut remaining)
        {
            decisions.insert(control, !equality_goes_true);
        }
    }
    decisions
}

/// Follow empty, single-entry jumps from a branch arm.
fn jump_target(graph: &Graph, mut block: BlockId) -> Option<BlockId> {
    for _ in 0..8 {
        let data = graph.block(block);
        if data.predecessors.len() != 1
            || data.is_loop
            || !data.body.is_empty()
            || !data.phis.is_empty()
        {
            return Some(block);
        }
        let Kind::Jump(next) = graph.node(data.control?).kind else {
            return Some(block);
        };
        block = next;
    }
    None
}

fn reaches(
    graph: &Graph,
    block: BlockId,
    target: BlockId,
    facts: Facts,
    global: impl Fn(NodeId) -> Range + Copy,
    remaining: &mut u8,
) -> bool {
    if block == target {
        return true;
    }
    let Some(left) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = left;
    let data = graph.block(block);
    if data.predecessors.len() != 1
        || data.is_loop
        || !data.phis.is_empty()
        || !data.body.is_empty()
    {
        return false;
    }
    let Some(control) = data.control else {
        return false;
    };
    if let Kind::Jump(next) = graph.node(control).kind {
        return reaches(graph, next, target, facts, global, remaining);
    }
    let Some(cmp) = Compare::at(graph, control) else {
        return false;
    };
    let mut on_true = facts.clone();
    let mut on_false = facts;
    (!on_true.assume(cmp, true, global)
        || reaches(graph, cmp.on_true, target, on_true, global, remaining))
        && (!on_false.assume(cmp, false, global)
            || reaches(graph, cmp.on_false, target, on_false, global, remaining))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_of_masked_halves_fit_and_cannot_be_minus_zero() {
        let low = Range::new(0, 0x3fff);
        let high = Range::new(-(1 << 17), (1 << 17) - 1);
        assert!(low.mul(high).fits());
        assert!(!low.mul(low).product_may_be_minus_zero(low));
        assert!(low.product_may_be_minus_zero(high));
        assert!(!high.mul(high).fits());
    }

    #[test]
    fn unsigned_masks_bound_bitwise_results() {
        assert_eq!(Range::bits_up_to(0x3fff), Range::new(0, 0x3fff));
        assert_eq!(Range::bits_up_to(0x4000), Range::new(0, 0x7fff));
        assert_eq!(Range::bits_up_to(0), Range::new(0, 0));
    }

    #[test]
    fn a_dynamic_unsigned_shift_can_reduce_a_positive_value_to_zero() {
        let mut graph = Graph::default();
        let value = graph.constant(Kind::ConstInt32(16));
        let count = graph.add_node(Kind::InitialRegister(0), &[], Repr::Int32);
        let shift = graph.add_node(Kind::Int32ShiftRightLogical, &[value, count], Repr::Int32);
        let mut table = vec![None; graph.nodes.len()];
        table[count.0 as usize] = Some(INT32);
        assert_eq!(transfer(&graph, shift, &table), Some(Range::new(0, 16)));
    }

    #[test]
    fn branch_chain_covers_a_zero_case_and_proves_safe_subtraction() {
        for effect in [false, true] {
            let mut graph = Graph::default();
            let [first, compare, check_zero, good, bad] =
                [BlockId(0), BlockId(1), BlockId(2), BlockId(3), BlockId(4)];
            graph.blocks.resize(5, Default::default());
            graph.block_mut(compare).predecessors.push(first);
            graph.block_mut(check_zero).predecessors.push(compare);
            graph.block_mut(good).predecessors.push(check_zero);
            graph.block_mut(bad).predecessors = vec![first, compare, check_zero];

            let bits = graph.add_node(Kind::InitialRegister(0), &[], Repr::Int32);
            let used = graph.add_node(Kind::LoadElement(JitElementRepr::Uint32), &[], Repr::Int32);
            for node in [bits, used] {
                graph.node_mut(node).block = Some(first);
                graph.block_mut(first).body.push(node);
            }
            if effect {
                let update = graph.add_node(Kind::StoreBackedgeFuel, &[], Repr::None);
                graph.node_mut(update).block = Some(compare);
                graph.block_mut(compare).body.push(update);
            }
            let zero = graph.constant(Kind::ConstInt32(0));
            let sub = graph.add_node(Kind::Int32Sub, &[bits, used], Repr::Int32);
            graph.node_mut(sub).block = Some(good);
            graph.block_mut(good).body.push(sub);
            let mut branch = |owner, condition, operands: [NodeId; 2], next| {
                let node = graph.add_node(
                    Kind::Branch {
                        kind: BranchKind::Int32(condition),
                        if_true: bad,
                        if_false: next,
                    },
                    &operands,
                    Repr::None,
                );
                graph.node_mut(node).block = Some(owner);
                graph.block_mut(owner).control = Some(node);
                node
            };
            let decision = branch(first, Condition::Equal, [bits, zero], compare);
            branch(compare, Condition::Less, [bits, used], check_zero);
            branch(check_zero, Condition::Equal, [used, zero], good);
            let mut layout = vec![first, compare, check_zero, good, bad];
            optimize(
                &mut graph,
                &mut layout,
                &mut Vec::new(),
                &FxHashSet::default(),
            );
            assert_eq!(graph.node(sub).kind, Kind::Int32SubWrapping);
            if effect {
                assert!(matches!(graph.node(decision).kind, Kind::Branch { .. }));
            } else {
                assert_eq!(graph.node(decision).kind, Kind::Jump(compare));
                assert_eq!(graph.block(bad).predecessors, vec![compare, check_zero]);
            }
        }
    }
}

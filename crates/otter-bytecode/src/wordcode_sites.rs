//! Static site coordinates and call argument shapes in frozen wordcode.
//!
//! # Contents
//! - [SiteKind] defines which instructions own each family of payloads.
//! - [SiteCounts] numbers each family once and supplies shared page prefixes.
//! - [BodyFacts] counts sites and argument uses, and locates normal-flow tables.
//! - [PropertySite] orders property and method slots without linked identities.
//! - [prepare] derives these facts and call ranges from the final words.
//!
//! # Invariants
//! A page contains at most 256 instructions, so the zero-based ordinal
//! within any family always fits one byte. Loads and stores share one
//! sequence. A method owns a paired load and call under one ordinal.
//! Freezing establishes these facts. Pool relocation preserves them.
//! No isolate state, payload address or linked name enters the wordcode.
//!
//! # See also
//! [super::Instruction] packs the ordinal beside the static work charge.

#![forbid(unsafe_code)]

use super::{FunctionCode, Instruction, Op, Storage, coordinates::Coordinates};

/// Logical instructions per independently numbered page.
const SITE_PAGE: usize = 256;

/// Static payload family selected by an opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteKind {
    /// No typed payload beyond the instruction's own observations.
    None,
    /// Property lookup, including indexed reads.
    Load,
    /// Property assignment, including indexed writes.
    Store,
    /// Property lookup paired with call feedback.
    Method,
    /// Ordinary or constructing call.
    Call,
    /// Allocation or string concatenation.
    Allocation,
}

impl SiteKind {
    /// Select a site's payloads without reading any operands.
    #[must_use]
    pub const fn of(op: Op) -> Self {
        Self::classify(op).0
    }

    // Freeze needs both the bank and the slot initializer. Subsequent
    // lookups use only the bank, under exactly the same opcode mapping.
    const fn classify(op: Op) -> (Self, Option<PropertySite>) {
        match op {
            Op::LoadProperty | Op::HasNamedProperty => (Self::Load, Some(PropertySite::Load)),
            Op::LoadElement => (Self::Load, Some(PropertySite::LoadElement)),
            Op::StoreProperty | Op::StorePropertyStrict => (Self::Store, Some(PropertySite::Store)),
            Op::StoreElement | Op::StoreElementStrict => {
                (Self::Store, Some(PropertySite::StoreElement))
            }
            Op::CallMethodValue => (Self::Method, Some(PropertySite::Method)),
            Op::Call
            | Op::TailCall
            | Op::CallWithThis
            | Op::CallForwardArguments
            | Op::CallSpread
            | Op::New
            | Op::NewSpread
            | Op::SuperConstruct
            | Op::SuperConstructSpread => (Self::Call, None),
            Op::NewObjectLiteral
            | Op::NewArray
            | Op::NewArrayBoilerplate
            | Op::Add
            | Op::AddImm => (Self::Allocation, None),
            _ => (Self::None, None),
        }
    }
}

/// Family sizes for a body, or prefix sums at the start of a page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SiteCounts {
    /// Property sites excluding methods.
    pub properties: u32,
    /// Paired sites.
    pub methods: u32,
    /// Calls excluding methods.
    pub calls: u32,
    /// Allocation sites.
    pub allocations: u32,
}

impl SiteCounts {
    /// Count a site and return its previous family count, when typed.
    fn record(&mut self, kind: SiteKind) -> Option<u32> {
        let count = match kind {
            SiteKind::None => return None,
            SiteKind::Load | SiteKind::Store => &mut self.properties,
            SiteKind::Method => &mut self.methods,
            SiteKind::Call => &mut self.calls,
            SiteKind::Allocation => &mut self.allocations,
        };
        let ordinal = *count;
        *count += 1;
        Some(ordinal)
    }
}

/// Static geometry of one frozen body. No linked ids or observations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BodyFacts {
    /// Total payloads in each family.
    pub sites: SiteCounts,
    /// Property sites with a static name, including methods.
    pub named_sites: u32,
    // Derived in the same walk. An oversized byte range fails verification.
    pub(super) byte_len: u64,
    pub(super) blocks: u32,
    // Computed from canonical words on every freeze, including deserialization.
    pub(crate) invalid_branch: Option<(u32, i32)>,
    pub(crate) may_reach_end: bool,
    /// A function or closure can be created in this body.
    pub makes_function: bool,
    /// The body reads this and contains at least one named store.
    pub(crate) constructor_candidate: bool,
    /// A call uses the physical argument list.
    pub forwards_arguments: bool,
    /// An arguments object is materialized.
    pub collects_arguments: bool,
    /// The only arguments operation is collection at PC zero.
    pub entry_arguments: bool,
}

/// Property feedback slots in source order, before isolate-local numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertySite {
    /// Named read or membership test.
    Load,
    /// Named assignment.
    Store,
    /// Read with a dynamic key.
    LoadElement,
    /// Assignment with a dynamic key.
    StoreElement,
    /// Named lookup paired with a call.
    Method,
}

impl PropertySite {
    /// Whether this site owns an entry in the linked named IC directory.
    #[must_use]
    pub const fn is_named(self) -> bool {
        matches!(self, Self::Load | Self::Store | Self::Method)
    }
}

impl FunctionCode {
    /// Property slots, including methods, in logical instruction order.
    #[must_use]
    pub fn property_sites(&self) -> &[PropertySite] {
        &self.storage.properties
    }

    // Only typed instructions consult prefixes. The first page is implicit.
    #[inline]
    fn prefix(&self, pc: usize) -> SiteCounts {
        if pc < SITE_PAGE {
            SiteCounts::default()
        } else {
            self.storage.prefixes[pc / SITE_PAGE - 1]
        }
    }

    /// Resolve a fetched word to its family and zero-based index in that
    /// family. Methods own a single index for both lookup and call state.
    /// Instructions without a site need no page prefix.
    #[inline]
    #[must_use]
    pub fn site(&self, pc: usize, inst: &Instruction) -> Option<(SiteKind, usize)> {
        debug_assert!(self.get(pc).is_some_and(|word| std::ptr::eq(word, inst)));
        let kind = SiteKind::of(inst.op);
        let base = match kind {
            SiteKind::None => return None,
            SiteKind::Load | SiteKind::Store => self.prefix(pc).properties,
            SiteKind::Method => self.prefix(pc).methods,
            SiteKind::Call => self.prefix(pc).calls,
            SiteKind::Allocation => self.prefix(pc).allocations,
        };
        Some((kind, base as usize + inst.site_ordinal()))
    }
}

/// Freezing precedes verification for decoded bodies. Treat missing words,
/// incorrect counts and out-of-range registers as unproved.
fn has_argument_range(inst: &Instruction, overflow: &[u32]) -> bool {
    use crate::opcode_schema::{OperandKind, OperandShape, opcode_schema};
    let OperandShape::Variadic {
        prefix,
        count_operand_index,
        tail,
    } = opcode_schema(inst.op).operand_shape
    else {
        return false;
    };
    if tail.kind != OperandKind::Register || inst.operand_count() <= prefix.len() {
        return false;
    }
    let count = inst.operand_count() - prefix.len();
    if inst.operand_word(overflow, count_operand_index) != Some(count as u32) {
        return false;
    }
    let Some(full) = inst.full_words(overflow) else {
        return false;
    };
    let Some(start) = full.len().checked_sub(count) else {
        return false;
    };
    let args = &full[start..];
    args[0] <= u32::from(u16::MAX) - (count - 1) as u32
        && args
            .iter()
            .enumerate()
            .all(|(i, &word)| word == args[0] + i as u32)
}

pub(super) fn prepare(body: &mut Storage) {
    let instructions = &mut body.instructions;
    let overflow = &body.overflow_operand_words;
    let mut coordinates = Coordinates::new(instructions.len());
    let mut properties = Vec::new();
    let mut prefixes = Vec::new();
    let mut facts = BodyFacts::default();
    let mut loads_this = false;
    let mut stores_named = false;
    for (page_index, page) in instructions.chunks_mut(SITE_PAGE).enumerate() {
        let mut counts = SiteCounts::default();
        for (offset, inst) in page.iter_mut().enumerate() {
            let pc = page_index * SITE_PAGE + offset;
            coordinates.record(inst, overflow, pc, &mut facts);
            match inst.op {
                Op::MakeFunction | Op::MakeClosure => facts.makes_function = true,
                Op::LoadThis => loads_this = true,
                Op::CollectArguments => {
                    facts.collects_arguments = true;
                    facts.entry_arguments = pc == 0;
                }
                Op::CallForwardArguments => {
                    facts.forwards_arguments = true;
                    facts.entry_arguments = false;
                }
                Op::LoadArgumentsLength | Op::LoadArgumentsElement | Op::LoadMappedArgument => {
                    facts.entry_arguments = false;
                }
                _ => {}
            }
            let (kind, property) = SiteKind::classify(inst.op);
            if let Some(site) = property {
                stores_named |= site == PropertySite::Store;
                facts.named_sites += u32::from(site.is_named());
                properties.push(site);
            }
            inst.ordinal = counts.record(kind).unwrap_or(0) as u8;
            inst.header &= !Instruction::CALL_RANGE;
            if matches!(kind, SiteKind::Call | SiteKind::Method)
                && has_argument_range(inst, overflow)
            {
                inst.header |= Instruction::CALL_RANGE;
            }
        }
        if counts != SiteCounts::default() {
            // Empty intermediate pages share the next typed page's base.
            // Trailing untyped pages require no entries.
            prefixes.resize(page_index, facts.sites);
            facts.sites.properties += counts.properties;
            facts.sites.methods += counts.methods;
            facts.sites.calls += counts.calls;
            facts.sites.allocations += counts.allocations;
        }
    }
    facts.constructor_candidate = loads_this && stores_named;
    body.coordinates = coordinates.finish(&mut facts);
    body.facts = facts;
    body.prefixes = prefixes.into_boxed_slice();
    body.properties = properties.into_boxed_slice();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FunctionCodeBuilder, Operand::Register};

    #[test]
    fn argument_operations_are_independent_body_facts() {
        for (forwards, collects) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut builder = FunctionCodeBuilder::new();
            if forwards {
                builder.push(Op::CallForwardArguments, &[Register(0); 5]);
            }
            if collects {
                builder.push(Op::CollectArguments, &[Register(0); 2]);
            }
            builder.push(Op::ReturnUndefined, &[]);
            let code = builder.finish();
            let facts = code.facts();
            assert_eq!(facts.forwards_arguments, forwards);
            assert_eq!(facts.collects_arguments, collects);
            assert_eq!(facts.entry_arguments, collects && !forwards);
        }
    }

    #[test]
    fn call_ranges_follow_rewrites_and_never_change_metering() {
        use crate::Operand::ConstIndex;
        for op in [
            Op::Call,
            Op::CallWithThis,
            Op::CallMethodValue,
            Op::New,
            Op::SuperConstruct,
            Op::TailCall,
        ] {
            let mut builder = FunctionCodeBuilder::new();
            let mut operands = vec![Register(0), Register(1)];
            match op {
                Op::CallWithThis => operands.push(Register(8)),
                Op::CallMethodValue => operands.push(ConstIndex(42)),
                _ => {}
            }
            operands.extend([ConstIndex(3), Register(4), Register(5), Register(6)]);
            builder.push(op, &operands);
            builder.push(Op::ReturnUndefined, &[]);
            let original = builder.finish();
            assert!(original[0].has_argument_range());
            assert_eq!(original[0].work_units(), super::super::work_units(op));
            let mut edited = original.to_builder();
            assert!(edited.set_operand(0, operands.len() - 2, Register(4)));
            let repeated = edited.finish();
            assert!(!repeated[0].has_argument_range());
            for body in [&original, &repeated] {
                let mut wire = serde_json::to_value(body).unwrap();
                wire["instructions"][0]["header"] = 255.into();
                let decoded: FunctionCode = serde_json::from_value(wire).unwrap();
                assert_eq!(
                    decoded[0].has_argument_range(),
                    body[0].has_argument_range()
                );
                assert_eq!(decoded[0].work_units(), super::super::work_units(op));
            }
        }
    }

    #[test]
    fn replacements_and_deserialization_rebuild_ordinals_from_the_frozen_stream() {
        let mut builder = FunctionCodeBuilder::new();
        for _ in 0..=SITE_PAGE {
            builder.push(Op::LoadElement, &[Register(0); 3]);
        }
        builder.push(Op::StoreElement, &[Register(0); 3]);
        builder.push(Op::ReturnUndefined, &[]);
        for _ in 0..SITE_PAGE * 2 {
            builder.push(Op::ReturnUndefined, &[]);
        }
        let original = builder.finish();
        assert_eq!(original[255].site_ordinal(), 255);
        assert_eq!(original[256].site_ordinal(), 0);
        assert_eq!(original[257].site_ordinal(), 1);
        let mut edited = original.to_builder();
        assert!(edited.replace(1, Op::LoadUndefined, &[Register(0)]));
        let code = edited.take_code(None);
        assert_eq!(code[255].site_ordinal(), 254);
        assert_eq!(original[255].site_ordinal(), 255);
        let mut wire = serde_json::to_value(&code).unwrap();
        assert!(wire["instructions"][255].get("ordinal").is_none());
        wire["instructions"][255]["ordinal"] = 11.into();
        let decoded: FunctionCode = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, code);
        assert_eq!(decoded.facts(), code.facts());
        assert_eq!(decoded.facts().sites.properties, 257);
        assert_eq!(decoded.storage.prefixes.len(), 1);
        assert_eq!(original.facts().sites.properties, 258);
        for (i, inst) in decoded.iter().enumerate() {
            assert_eq!(inst.site_ordinal(), code[i].site_ordinal());
            assert_eq!(inst.work_units(), super::super::work_units(inst.op));
        }
    }
}

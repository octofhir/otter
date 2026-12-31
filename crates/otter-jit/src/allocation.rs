//! Target-neutral recipes for generated allocation.
//!
//! # Contents
//! - [`LabRegisters`] names declared probe and initialization temporaries.
//! - [`EmptyLiteralLayout`] selects one VM-prepared shell layout.
//! - [`AllocationValue`] reads an explicit input from a constant, register or canonical tagged home.
//! - [`shell_clear_words`] and [`slab_clear_words`] omit fully initialized words.
//! - [`LiteralNumbers`] classifies array constants before emitting any tests.
//! - [`ConcatPlacement`] places the string one native concatenation creates.
//!
//! # Invariants
//! - Recipes contain no runtime state, pointer or target instruction encoding.
//! - The candidate is a temporary; the caller commits the result after a fit.
//! - Stack bytes are relative to the current native stack reservation.
//! - Each target owns one LAB probe, initialization and publication encoder.
//!
//! # See also
//! - `otter_vm::jit::JitLiteralAllocationPlans` owns exact cell geometry.
//! - [`crate::graph::call`] owns the committed collecting miss operands.

use otter_vm::jit::{
    JitAllocationSite, JitDenseArrayAllocationPlan, JitEmptyArrayAllocationPlan,
    JitEmptyObjectAllocationPlan, JitSiteMode,
};

/// Registers owned by one nursery probe, initialization and publication.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LabRegisters {
    pub(crate) buffer: u8,
    pub(crate) candidate: u8,
    pub(crate) end: u8,
    pub(crate) scratch: u8,
    pub(crate) size: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmptyLiteralLayout {
    Object(JitEmptyObjectAllocationPlan),
    Array(JitEmptyArrayAllocationPlan),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum AllocationValue {
    StackByte(u32),
    /// An unboxed Int32 home, boxed when passed to an allocation Probe.
    StackInt32(u32),
    Constant(u64),
    /// An operand register outside the allocation recipe's temporary set.
    Register(u8),
}

/// The traced slab handle and cached length fill one word when adjacent.
/// Clear every other word after the header and map, including padding.
pub(crate) fn shell_clear_words(plan: &JitDenseArrayAllocationPlan) -> impl Iterator<Item = u32> {
    (16..plan.shell.cell_bytes)
        .step_by(8)
        .filter(move |&byte| !(byte == plan.shell_slab_byte && plan.shell_len_byte == byte + 4))
}

/// Each element slot is initialized explicitly, including holes. Clear only
/// partial metadata words, the hole bitmap and trailing alignment padding.
pub(crate) fn slab_clear_words(plan: &JitDenseArrayAllocationPlan) -> impl Iterator<Item = u32> {
    (8..plan.data_byte)
        .chain(plan.bitmap_byte..plan.slab_bytes)
        .step_by(8)
        .filter(move |&byte| !(byte == plan.capacity_byte && plan.len_byte == byte + 4))
}

/// Storage possibilities after inspecting the constant inputs. A dynamic
/// value may still require tagged storage. A known double rules out Int32
/// even when all the dynamic values turn out to be integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiteralNumbers {
    Tagged,
    DoubleOrTagged,
    Any,
}

impl LiteralNumbers {
    pub(crate) fn classify(inputs: &[AllocationValue]) -> Self {
        use otter_vm::value::tag::{NUMBER_TAG, VALUE_HOLE};
        let mut class = Self::Any;
        for input in inputs {
            if let AllocationValue::Constant(bits) = *input {
                if bits == VALUE_HOLE {
                    continue;
                }
                match bits & NUMBER_TAG {
                    0 => return Self::Tagged,
                    NUMBER_TAG => {}
                    _ => class = Self::DoubleOrTagged,
                }
            }
        }
        class
    }
}

#[cfg(test)]
#[path = "allocation/lexical_tests.rs"]
mod lexical_tests;

#[cfg(test)]
#[path = "allocation/derived_context_tests.rs"]
mod derived_context_tests;

impl EmptyLiteralLayout {
    pub(crate) fn bytes(self) -> u32 {
        match self {
            Self::Object(p) => p.cell_bytes,
            Self::Array(p) => p.cell_bytes,
        }
    }
    pub(crate) fn header(self) -> u64 {
        match self {
            Self::Object(p) => p.header_word,
            Self::Array(p) => p.header_word,
        }
    }
}

#[cfg(test)]
#[path = "allocation/string_group_tests.rs"]
mod string_group_tests;

/// The arguments to the native concat and the known String inputs.
#[derive(Clone, Copy)]
pub(crate) struct ConcatInputs {
    pub(crate) values: [AllocationValue; 2],
    pub(crate) input_strings: [bool; 2],
    /// Known short sequential Latin-1 lengths, zero when unspecified.
    pub(crate) latin1_lengths: [u8; 2],
    /// The optimizer found a computed suffix worth checking for a short leaf.
    pub(crate) buffer_short_suffix: bool,
    /// A private fixed-width append can reserve spare space in a flat result.
    pub(crate) reserve_private_tail: bool,
}

impl From<[AllocationValue; 2]> for ConcatInputs {
    fn from(values: [AllocationValue; 2]) -> Self {
        Self {
            values,
            input_strings: [false; 2],
            latin1_lengths: [0; 2],
            buffer_short_suffix: false,
            reserve_private_tail: false,
        }
    }
}

/// Where one native concatenation places the string it creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConcatPlacement {
    /// The `+` site's placement when the code was compiled. An old cons
    /// owes its caller's write barrier for both child edges; a tracking
    /// site's cells are tagged and each birth is counted.
    Site(JitAllocationSite),
    /// Code shared by many sites: this register holds the site record's
    /// address, or zero for none, and its decision when the code runs
    /// places the string. A tenured site misses; a tracking one tags and
    /// counts; any other allocates plain young cells.
    Record(u8),
}

impl ConcatPlacement {
    /// Plain untagged young cells.
    #[cfg(test)]
    pub(crate) const YOUNG: Self = Self::Site(JitAllocationSite {
        id: 0,
        record: 0,
        mode: JitSiteMode::Young,
    });

    /// The compiled site, when the code bakes one.
    pub(crate) const fn site(self) -> Option<JitAllocationSite> {
        match self {
            Self::Site(site) => Some(site),
            Self::Record(_) => None,
        }
    }

    /// Whether the string is born old.
    pub(crate) fn old(self) -> bool {
        self.site()
            .is_some_and(|site| site.mode == JitSiteMode::Old)
    }

    /// The third operand of the collecting concatenation for `site`:
    /// `undefined`, or the site id as an Int32.
    pub(crate) fn stub_operand(site: JitAllocationSite) -> u64 {
        if site.id == 0 {
            crate::entry::VALUE_UNDEFINED
        } else {
            otter_vm::Value::number_i32(i32::from(site.id)).to_bits()
        }
    }

    /// Complement the site id for a result that must stay off the cache.
    pub(crate) fn uncached_stub_operand(site: JitAllocationSite) -> u64 {
        otter_vm::Value::number_i32(!i32::from(site.id)).to_bits()
    }

    /// The header word a new string is born with, from the plain young one.
    pub(crate) fn header_word(self, young: u64) -> u64 {
        self.site().map_or(young, |site| site.header_word(young))
    }
}

#[test]
fn dense_literal_initialization_skips_full_words_and_keeps_partial_words() {
    // Each emitter stores the low word of the LAB address as a Gc<T>.
    const { assert!(otter_gc::compressed::CAGE_ALIGN_BYTES == 1usize << 32) };
    for count in [1, 64, 65, 240] {
        let layouts = otter_vm::jit::JitArrayLiteralAllocationPlan::new(count).unwrap();
        for plan in [layouts.tagged, layouts.numeric] {
            let shell = shell_clear_words(&plan).collect::<Vec<_>>();
            assert_eq!(shell, [16, 32]);
            assert!(!shell.contains(&plan.shell_slab_byte));
            assert!(shell.contains(&plan.shell_capacity_byte));
            let slab = slab_clear_words(&plan).collect::<Vec<_>>();
            assert!(!slab.contains(&plan.capacity_byte));
            assert!(slab.contains(&plan.hole_count_byte));
            assert!(slab.contains(&plan.dirty_start_byte));
            for word in 0..plan.bitmap_words {
                assert!(slab.contains(&(plan.bitmap_byte + 8 * word)));
            }
        }
    }
}

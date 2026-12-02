//! Enumerable data-property plans for repeated JSON serialization.
//!
//! # Contents
//! - `MemberCache` retains short name/slot lists across stringify calls.
//!
//! # Invariants
//! - Shape IDs are never reused. A descriptor or dictionary layout change
//!   changes the ID. No JS object, key cell or slot value is retained.
//! - The walker revalidates the shape before reading each slot, including
//!   after accessors, nested stringify calls and replacer callbacks.
//! - Fixed associativity and byte limits bound per-isolate retention.
//!
//! # See also
//! - `super::serialize` implements SerializeJSONObject and its observable Get.

use crate::object::ShapeId;
use std::rc::Rc;

pub(super) type MemberList = Rc<[(Box<str>, u16)]>;

#[derive(Default)]
pub(crate) struct MemberCache {
    entries: [Option<(ShapeId, MemberList)>; 16],
}

impl MemberCache {
    pub(super) fn get(&self, id: ShapeId) -> Option<MemberList> {
        let (seen, list) = self.entries[id.raw() as usize % self.entries.len()].as_ref()?;
        (*seen == id).then(|| list.clone())
    }

    pub(super) fn remember(&mut self, id: ShapeId, offsets: Vec<(String, u16)>) -> MemberList {
        let cacheable =
            offsets.len() <= 64 && offsets.iter().map(|(k, _)| k.len()).sum::<usize>() <= 4096;
        let list: MemberList = offsets
            .into_iter()
            .map(|(key, slot)| (key.into_boxed_str(), slot))
            .collect();
        if cacheable {
            let index = id.raw() as usize % self.entries.len();
            self.entries[index] = Some((id, list.clone()));
        }
        list
    }
}

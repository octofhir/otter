//! Enumerable data-property plans for repeated JSON serialization.
//!
//! # Contents
//! - `MemberCache` retains slots and already quoted Latin-1 or UTF-16 key prefixes.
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

pub(super) struct Member {
    pub name: Box<str>,
    pub prefix: super::output::JsonOutput,
    pub slot: u16,
}

pub(super) type MemberList = Rc<[Member]>;

struct Entry {
    id: ShapeId,
    members: MemberList,
    // The parent layout when this record and its root prototype last proved
    // the absence of toJSON. UNASSIGNED denotes a null prototype.
    hook_free_parent: Option<ShapeId>,
}

#[derive(Default)]
pub(crate) struct MemberCache {
    entries: [Option<Entry>; 16],
}

impl MemberCache {
    fn entry(&self, id: ShapeId) -> Option<&Entry> {
        self.entries[id.raw() as usize % self.entries.len()]
            .as_ref()
            .filter(|e| e.id == id)
    }

    pub(super) fn get(&self, id: ShapeId) -> Option<MemberList> {
        Some(self.entry(id)?.members.clone())
    }

    pub(super) fn hook_free(&self, id: ShapeId, parent: ShapeId) -> bool {
        self.entry(id)
            .is_some_and(|entry| entry.hook_free_parent == Some(parent))
    }

    pub(super) fn note_hook_free(&mut self, id: ShapeId, parent: ShapeId) {
        let slot = id.raw() as usize % self.entries.len();
        if let Some(entry) = &mut self.entries[slot]
            && entry.id == id
        {
            entry.hook_free_parent = Some(parent);
        }
    }

    pub(super) fn remember(&mut self, id: ShapeId, offsets: Vec<(String, u16)>) -> MemberList {
        let members: MemberList = offsets
            .into_iter()
            .map(|(name, slot)| {
                let mut prefix = super::output::JsonOutput::with_capacity(name.len() + 3);
                super::output::quote_key(&name, &mut prefix);
                prefix.push_ascii(b':');
                Member {
                    name: name.into_boxed_str(),
                    prefix,
                    slot,
                }
            })
            .collect();
        if members.len() <= 64
            && members
                .iter()
                .map(|m| m.name.len() + m.prefix.retained_bytes())
                .sum::<usize>()
                <= 8192
        {
            let index = id.raw() as usize % self.entries.len();
            self.entries[index] = Some(Entry {
                id,
                members: members.clone(),
                hook_free_parent: None,
            });
        }
        members
    }
}

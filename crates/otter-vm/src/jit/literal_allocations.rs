//! VM-owned literal geometry for native nursery allocation.
//!
//! # Contents
//! - Empty and static nonempty literal plans used by the graph tier.
//! - [`JitBoilerplateArrayAllocationPlan`]: one array shell over a literal
//!   boilerplate's shared slab or short private numeric copy.
//! - [`JitEmptyArrayAllocationPlan`]: array shells with implicit holes.
//! - The ordinary-object header calculation shared with receiver allocation.
//! - [`JitAllocationSite`]: the placement a literal site had when compiled.
//!
//! # Invariants
//! Plans contain scalar geometry and an old shape offset rooted by the compile
//! session and installed generation. The source realm is the owning function's
//! realm. An array without a sidecar may be carved only in the default realm.
//! Object lookup/extensibility facts live on the rooted immutable shape.
//! Geometry names no field owner: the source body's field-record bank holds
//! every initialized field's defining owner and captured membership.
//! Empty array payload fields all have zero representations; Rust field order
//! and padding are never serialized across this boundary.
//! A tracking site's young header carries its id and the code counts each
//! birth in the site's address-stable record; a tenured site's header is old.
//! Generated tracking code must leave before allocating when the record decides
//! to tenure. A final young decision accepts existing tracking code: its tags
//! remain valid and GC resets, but no longer evaluates, its survival counters.
//! A boilerplate slab has immutable old elements and is retained by the isolate's
//! boilerplate cache for as long as its chunk is linked, so generated code may
//! bake its compressed offset; only private copies report writable capacity.
//!
//! # See also
//! `crate::literal_allocation` owns the matching source-realm slow semantics.

/// Prepared literal geometry for one exact source body.
#[derive(Debug, Clone, Default)]
pub struct JitLiteralAllocationPlans {
    /// Realm of this snapshot's source function, including an inlined body.
    pub realm_id: u32,
    /// Whether this exact source snapshot may form fixed allocation groups.
    /// The one heap policy is sampled before plan preparation. False retains
    /// standalone native allocations and their canonical collecting misses;
    /// generated group admission rechecks current policy after collection.
    pub group_allowed: bool,
    /// Rooted intrinsic ordinary-object shape; absent before VM preparation.
    pub object: Option<JitEmptyObjectAllocationPlan>,
    /// Existing wider source-realm root for hot computed record builders.
    pub growing_object: Option<JitEmptyObjectAllocationPlan>,
    /// Byte PCs of computed stores observed on records beyond inline capacity.
    pub growing_stores: rustc_hash::FxHashSet<u32>,
    /// Rooted empty `null`-prototype shape, prepared for a body that sets an
    /// object literal's prototype; absent otherwise.
    pub null_object: Option<JitEmptyObjectAllocationPlan>,
    /// Layout of the default-realm bare empty array shell.
    pub array: JitEmptyArrayAllocationPlan,
    /// Final static object layouts by own logical instruction PC.
    pub objects: rustc_hash::FxHashMap<u32, JitObjectLiteralAllocationPlan>,
    /// Dense array layouts by own logical instruction PC.
    pub arrays: rustc_hash::FxHashMap<u32, JitArrayLiteralAllocationPlan>,
    /// Shared-boilerplate array shells by own logical instruction PC.
    pub boilerplates: rustc_hash::FxHashMap<u32, JitBoilerplateArrayAllocationPlan>,
    /// Allocation sites of object and array literals and of concatenating
    /// `+` instructions by own logical PC.
    pub sites: rustc_hash::FxHashMap<u32, JitAllocationSite>,
    /// Regex literal births by own byte PC, in the default realm.
    pub regexps: rustc_hash::FxHashMap<u32, JitRegExpLiteralPlan>,
}

/// Payload words of a fresh RegExp body.
pub const JIT_REGEXP_IMAGE_WORDS: usize = crate::regexp::REGEXP_BODY_IMAGE_WORDS;

/// One regex literal site's birth: the image of a fresh RegExp over the
/// site's program cell and flags, which generated code copies into a young
/// cell. The cell is old and rooted by the site for as long as its chunk
/// lives, which the code does not outlive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitRegExpLiteralPlan {
    /// Constant-pool index of the literal, for the committed miss.
    pub constant: u32,
    /// Aligned header-inclusive allocation bytes.
    pub cell_bytes: u32,
    /// Complete young/type/size header.
    pub header_word: u64,
    /// Every payload word of the fresh body, padding zero.
    pub image: [u64; JIT_REGEXP_IMAGE_WORDS],
}

impl JitRegExpLiteralPlan {
    /// The birth of `site`'s literal at constant `constant`.
    #[must_use]
    pub(crate) fn new(constant: u32, site: crate::regexp::RegExpLiteralSite) -> Self {
        let cell_bytes = otter_gc::GcHeap::cell_bytes::<crate::regexp::JsRegExpBody>(0) as u32;
        Self {
            constant,
            cell_bytes,
            header_word: u64::from(crate::regexp::REGEXP_BODY_TYPE_TAG)
                | (u64::from(super::JIT_GC_YOUNG_FLAG)
                    << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET))
                | (u64::from(cell_bytes) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET)),
            image: crate::regexp::JsRegExp::fresh_image(
                site.pattern,
                site.flags,
                site.legacy_features_enabled,
            ),
        }
    }
}

/// Placement generated code bakes for one literal allocation site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JitSiteMode {
    /// Plain young cells: no site, or a site the collector declined.
    #[default]
    Young,
    /// Young cells tagged with the site and counted until it decides.
    Track,
    /// Cells born old in the old-space buffer.
    Old,
}

/// One literal allocation site as a generation sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JitAllocationSite {
    /// Isolate site id; zero names no site.
    pub id: u16,
    /// Address of the site's record, stable for the heap's lifetime.
    pub record: u64,
    /// Placement at compilation.
    pub mode: JitSiteMode,
}

impl JitAllocationSite {
    /// The header word a cell of this site is born with, from the plain
    /// young header the geometry computed.
    #[must_use]
    pub fn header_word(self, young: u64) -> u64 {
        let young_flag =
            u64::from(super::JIT_GC_YOUNG_FLAG) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET);
        match self.mode {
            JitSiteMode::Young => young,
            JitSiteMode::Track => {
                young | (u64::from(self.id) << (8 * otter_gc::header::HEADER_BODY_BYTES_OFFSET))
            }
            JitSiteMode::Old => young & !young_flag,
        }
    }
}

/// Byte offset of a site record's created counter.
pub const JIT_SITE_CREATED_OFFSET: u32 = otter_gc::pretenuring::SITE_CREATED_OFFSET as u32;
/// Byte offset of a site record's decision byte.
pub const JIT_SITE_DECISION_OFFSET: u32 = otter_gc::pretenuring::SITE_DECISION_OFFSET as u32;
/// The black mark color in a cell's GC flags byte: an old cell compiled code
/// carves while marking runs is born with it.
pub const JIT_GC_BLACK_COLOR: u8 = otter_gc::MarkColor::Black as u8;
/// Granule every cell size is a multiple of.
pub const JIT_CELL_SIZE: usize = otter_gc::page::CELL_SIZE;
/// Header-relative byte of a cell's `u32` size.
pub const JIT_HEADER_SIZE_BYTE: u32 = otter_gc::header::HEADER_SIZE_BYTES_OFFSET as u32;
/// Header-relative byte of a cell's GC flags, which hold the young flag.
pub const JIT_HEADER_FLAGS_BYTE: u32 = otter_gc::header::HEADER_FLAGS_BYTE_OFFSET as u32;
/// Header-relative bytes of a young cell's `u16` allocation-site tag.
pub const JIT_HEADER_SITE_BYTES: u32 = otter_gc::header::HEADER_BODY_BYTES_OFFSET as u32;
/// Byte offset of a site record's own `u16` id.
pub const JIT_SITE_ID_OFFSET: u32 = otter_gc::pretenuring::SITE_ID_OFFSET as u32;
/// Decision byte of a tenured site.
pub const JIT_SITE_TENURE: u8 = otter_gc::pretenuring::PretenureDecision::Tenure as u8;
/// Decision bit only final decisions carry.
pub const JIT_SITE_DECIDED_BIT: u8 = otter_gc::pretenuring::DECIDED_BIT;

/// Rooted final shape and its inline initialization geometry at one site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitObjectLiteralAllocationPlan {
    /// Old compressed final shape offset retained by the generation.
    pub shape: u32,
    /// Header-relative compressed shape word.
    pub shape_byte: u32,
    /// Aligned size of the complete object cell.
    pub cell_bytes: u32,
    /// Complete young ordinary-object header.
    pub header_word: u64,
    /// Shape-owned number of inline fields.
    pub inline_capacity: u32,
    /// Number of initialized properties in source order.
    pub value_count: u32,
    /// VM-owned inline addressing geometry.
    pub fields: crate::object::FieldLayout,
}

impl JitObjectLiteralAllocationPlan {
    pub(crate) fn new(shape: crate::object::ShapeHandle, count: usize) -> Option<Self> {
        if shape.is_null() {
            return None;
        }
        let state = crate::object::shape_body::state_of(shape);
        if state.is_provisional() || state.is_dictionary() || state.is_opaque() {
            return None;
        }
        let capacity = crate::object::shape_body::inline_capacity_of(shape);
        if count > capacity {
            return None;
        }
        let fields = crate::object::FieldLayout::current();
        let cell_bytes = u32::try_from(fields.cell_bytes(capacity)).ok()?;
        Some(Self {
            shape: shape.offset(),
            shape_byte: u32::try_from(
                otter_gc::header::HEADER_SIZE + crate::object::OBJECT_BODY_SHAPE_OFFSET,
            )
            .ok()?,
            cell_bytes,
            header_word: ordinary_object_header_word(cell_bytes),
            inline_capacity: u32::try_from(capacity).ok()?,
            value_count: u32::try_from(count).ok()?,
            fields,
        })
    }
}

/// Two-cell array geometry; classification selects tagged or numeric storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitArrayLiteralAllocationPlan {
    /// Exact source element count, including holes.
    pub value_count: u32,
    /// Layout when any element is neither a number nor a hole.
    pub tagged: JitDenseArrayAllocationPlan,
    /// Layout for doubles with an initialized side hole bitmap.
    pub numeric: JitDenseArrayAllocationPlan,
}

impl JitArrayLiteralAllocationPlan {
    /// Prepare a bounded array literal's canonical dense representations.
    #[must_use]
    pub fn new(count: usize) -> Option<Self> {
        if count == 0 || count > 240 {
            return None;
        }
        Some(Self {
            value_count: u32::try_from(count).ok()?,
            tagged: JitDenseArrayAllocationPlan::new(count, false)?,
            numeric: JitDenseArrayAllocationPlan::new(count, true)?,
        })
    }
}

/// VM-derived header-inclusive offsets for one array shell and dense slab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitDenseArrayAllocationPlan {
    /// Array shell geometry.
    pub shell: JitEmptyArrayAllocationPlan,
    /// Aligned slab bytes after the shell in the same reservation.
    pub slab_bytes: u32,
    /// Complete young slab header.
    pub slab_header_word: u64,
    /// Slab-relative start of element words.
    pub data_byte: u32,
    /// Slab-relative start of the numeric hole bitmap.
    pub bitmap_byte: u32,
    /// Number of numeric bitmap words; zero for tagged storage.
    pub bitmap_words: u32,
    /// Slab-relative capacity, live length, hole count, kind, and dirty interval.
    pub capacity_byte: u32,
    /// Slab-relative live length word.
    pub len_byte: u32,
    /// Slab-relative hole count word.
    pub hole_count_byte: u32,
    /// Slab-relative representation byte.
    pub kind_byte: u32,
    /// Slab-relative dirty interval start word.
    pub dirty_start_byte: u32,
    /// Header-relative shell slab handle.
    pub shell_slab_byte: u32,
    /// Header-relative shell logical length.
    pub shell_length_byte: u32,
    /// Header-relative shell cached element address.
    pub shell_data_byte: u32,
    /// Header-relative shell cached live length.
    pub shell_len_byte: u32,
    /// Header-relative shell cached capacity.
    pub shell_capacity_byte: u32,
    /// Header-relative shell cached kind.
    pub shell_kind_byte: u32,
    /// Initial dense kind: tagged or packed double.
    pub initial_kind: u8,
}

impl JitDenseArrayAllocationPlan {
    fn new(count: usize, numeric: bool) -> Option<Self> {
        use crate::array::elements as e;
        let header = otter_gc::header::HEADER_SIZE;
        let data_byte = u32::try_from(header + std::mem::size_of::<e::ElementSlabBody>()).ok()?;
        let bitmap_words = if numeric {
            count.div_ceil(64) as u32
        } else {
            0
        };
        let bitmap_byte = data_byte.checked_add(u32::try_from(count.checked_mul(8)?).ok()?)?;
        let bytes = bitmap_byte.checked_add(bitmap_words.checked_mul(8)?)?;
        let slab_bytes = u32::try_from(otter_gc::page::align_up(
            bytes as usize,
            otter_gc::page::CELL_SIZE,
        ))
        .ok()?;
        let offset = |byte: usize| u32::try_from(header + byte).ok();
        Some(Self {
            shell: JitEmptyArrayAllocationPlan::default(),
            slab_bytes,
            slab_header_word: young_header(e::ELEMENT_SLAB_BODY_TYPE_TAG, slab_bytes),
            data_byte,
            bitmap_byte,
            bitmap_words,
            capacity_byte: offset(e::SLAB_CAPACITY_BYTE)?,
            len_byte: offset(e::SLAB_LEN_BYTE)?,
            hole_count_byte: offset(e::SLAB_HOLE_COUNT_BYTE)?,
            kind_byte: offset(e::SLAB_KIND_BYTE)?,
            dirty_start_byte: offset(e::SLAB_DIRTY_START_BYTE)?,
            shell_slab_byte: offset(crate::array::ARRAY_BODY_SLAB_OFFSET)?,
            shell_length_byte: offset(crate::array::ARRAY_BODY_LENGTH_OFFSET)?,
            shell_data_byte: offset(crate::array::ARRAY_BODY_ELEMENTS_PTR_OFFSET)?,
            shell_len_byte: offset(crate::array::ARRAY_BODY_DENSE_LEN_OFFSET)?,
            shell_capacity_byte: offset(crate::array::ARRAY_BODY_DENSE_CAP_OFFSET)?,
            shell_kind_byte: offset(crate::array::ARRAY_BODY_DENSE_KIND_OFFSET)?,
            initial_kind: if numeric {
                e::DenseElementKind::PackedDouble as u8
            } else {
                e::DenseElementKind::Tagged as u8
            },
        })
    }
}

/// Complete scalar words for a shell sharing one immutable old slab.
/// The absolute element base is formed with the current cage relocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitBoilerplateArrayAllocationPlan {
    /// Scratch-free header and cell size of the ordinary array shell.
    pub shell: JitEmptyArrayAllocationPlan,
    /// Cage-relative start of the shared slab's element words.
    pub data_offset: u32,
    /// Word at byte 8: map and logical length.
    pub map_and_length: u64,
    /// Word at byte 32: traced slab handle and dense length.
    pub slab_and_length: u64,
    /// Word at byte 40: zero writable capacity, kind and own guard.
    pub layout_word: u64,
    private: bool,
}

impl JitBoilerplateArrayAllocationPlan {
    /// A packed numeric copy with exactly one bitmap word. The source
    /// payload remains in the immutable old slab for the generation's life.
    #[must_use]
    pub fn private_slab(self) -> Option<JitDenseArrayAllocationPlan> {
        if !self.private {
            return None;
        }
        JitDenseArrayAllocationPlan::new((self.slab_and_length >> 32) as usize, true)
    }

    pub(crate) fn new(
        slab: crate::array::elements::ElementSlabHandle,
        heap: &impl crate::heap_read::HeapRead,
    ) -> Option<Self> {
        use crate::array::{self, elements as e};
        const {
            let header = otter_gc::header::HEADER_SIZE;
            assert!(header == 8);
            assert!(header + array::ARRAY_BODY_LENGTH_OFFSET == 12);
            assert!(header + array::ARRAY_BODY_ELEMENTS_PTR_OFFSET == 16);
            assert!(header + array::ARRAY_BODY_EXOTIC_OFFSET == 24);
            assert!(header + array::ARRAY_BODY_EXPANDO_OFFSET == 28);
            assert!(header + array::ARRAY_BODY_SLAB_OFFSET == 32);
            assert!(header + array::ARRAY_BODY_DENSE_LEN_OFFSET == 36);
            assert!(header + array::ARRAY_BODY_DENSE_CAP_OFFSET == 40);
            assert!(header + array::ARRAY_BODY_DENSE_KIND_OFFSET == 44);
            assert!(header + array::ARRAY_BODY_DENSE_OWN_GUARD_OFFSET == 45);
            assert!(header + std::mem::size_of::<array::ArrayBody>() == 48);
        }
        if !e::is_shared(slab) {
            return None;
        }
        let header = otter_gc::header::HEADER_SIZE;
        let data_byte = u32::try_from(header + std::mem::size_of::<e::ElementSlabBody>()).ok()?;
        let offset = slab.offset();
        let len_word = u64::from(u32::try_from(e::len_of_live(slab)).ok()?) << 32;
        let shell = JitEmptyArrayAllocationPlan::default();
        Some(Self {
            shell,
            private: heap.read_payload(slab, e::ElementSlabBody::prefers_private),
            data_offset: offset.checked_add(data_byte)?,
            map_and_length: shell.map_word | len_word,
            slab_and_length: u64::from(offset) | len_word,
            layout_word: ((e::kind_of(slab) as u64) << 32)
                | (u64::from(array::DENSE_OWN_GUARD_SHARED) << 40),
        })
    }
}

fn young_header(tag: u8, bytes: u32) -> u64 {
    u64::from(tag)
        | (u64::from(super::JIT_GC_YOUNG_FLAG) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET))
        | (u64::from(bytes) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET))
}

/// Complete geometry of an ordinary empty object with spare inline slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitEmptyObjectAllocationPlan {
    /// Old compressed shape offset retained by a compilation root.
    pub shape: u32,
    /// Header-relative compressed shape-word offset.
    pub shape_byte: u32,
    /// Aligned header-inclusive allocation bytes.
    pub cell_bytes: u32,
    /// Complete young/extensible/size header; capacity belongs to the shape.
    pub header_word: u64,
    /// Header-relative start of the contiguous inline Value bank.
    pub first_value_byte: u32,
    /// Number of Value words initialized before publishing this cell.
    inline_capacity: u32,
}

impl JitEmptyObjectAllocationPlan {
    /// Compute the VM's empty-object geometry for a prepared rooted shape.
    #[must_use]
    pub fn new(shape: u32) -> Self {
        Self::with_capacity(shape, crate::object::DEFAULT_INLINE_CAPACITY)
    }

    pub(crate) fn with_capacity(shape: u32, capacity: usize) -> Self {
        debug_assert!(capacity <= 2 * crate::object::DEFAULT_INLINE_CAPACITY);
        let layout = crate::object::FieldLayout::current();
        let cell_bytes = layout.cell_bytes(capacity) as u32;
        Self {
            shape,
            shape_byte: (otter_gc::header::HEADER_SIZE + crate::object::OBJECT_BODY_SHAPE_OFFSET)
                as u32,
            cell_bytes,
            header_word: ordinary_object_header_word(cell_bytes),
            first_value_byte: layout.inline_byte(crate::object::FieldLocation::inline(0)),
            inline_capacity: capacity as u32,
        }
    }

    /// Byte offsets of all GC-visible inline slots in this allocation.
    pub fn initial_value_bytes(self) -> impl Iterator<Item = u32> {
        (0..self.inline_capacity).map(move |i| self.first_value_byte + i * 8)
    }
}

/// Geometry of the null-slab, null-sidecar empty array shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitEmptyArrayAllocationPlan {
    /// Aligned header-inclusive allocation bytes; every payload word is zero.
    pub cell_bytes: u32,
    /// Complete young/type/size header, with zero body-owned header bytes.
    pub header_word: u64,
    /// First body word: the array map word, then a zero logical length.
    /// Every later payload word is zero.
    pub map_word: u64,
    /// Header-relative logical length word.
    pub length_byte: u32,
}

impl Default for JitEmptyArrayAllocationPlan {
    fn default() -> Self {
        const {
            assert!(crate::array::elements::DenseElementKind::Empty as u8 == 0);
            assert!(std::mem::align_of::<crate::array::ArrayBody>() <= otter_gc::OBJECT_ALIGNMENT);
            assert!(
                otter_gc::header::HEADER_SIZE
                    + std::mem::size_of::<crate::array::ArrayBody>()
                    + otter_gc::page::CELL_SIZE
                    <= u32::MAX as usize
            );
        };
        let bytes = otter_gc::header::HEADER_SIZE + std::mem::size_of::<crate::array::ArrayBody>();
        let cell_bytes = otter_gc::page::align_up(bytes, otter_gc::page::CELL_SIZE) as u32;
        Self {
            cell_bytes,
            length_byte: (otter_gc::header::HEADER_SIZE + crate::array::ARRAY_BODY_LENGTH_OFFSET)
                as u32,
            header_word: u64::from(crate::array::ARRAY_BODY_TYPE_TAG)
                | (u64::from(super::JIT_GC_YOUNG_FLAG)
                    << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET))
                | (u64::from(cell_bytes) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET)),
            map_word: u64::from(
                otter_gc::cell_map::CellMap::of_type(crate::array::ARRAY_BODY_TYPE_TAG).word(),
            ),
        }
    }
}

/// Complete young ordinary-object header for an authoritative aligned cell size.
/// Generated fixed and dynamic receiver writers share this physical owner.
#[must_use]
pub fn ordinary_object_header_word(cell_bytes: u32) -> u64 {
    u64::from(crate::object::OBJECT_BODY_TYPE_TAG)
        | (u64::from(super::JIT_GC_YOUNG_FLAG) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET))
        | (u64::from(cell_bytes) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allocation_geometry_matches_vm_header_and_bodies() {
        let object = JitEmptyObjectAllocationPlan::new(8);
        assert_eq!(object.cell_bytes, 56);
        assert!(object.initial_value_bytes().eq([24, 32, 40, 48]));
        let wide = JitEmptyObjectAllocationPlan::with_capacity(8, 8);
        assert_eq!(wide.cell_bytes, 88);
        assert!(
            wide.initial_value_bytes()
                .eq([24, 32, 40, 48, 56, 64, 72, 80])
        );
        assert_eq!(
            object.header_word as u8,
            crate::object::OBJECT_BODY_TYPE_TAG
        );
        assert_eq!(
            (object.header_word >> 16) as u16,
            0,
            "lookup/extensibility state is never duplicated in the object header"
        );
        assert_eq!(object.header_word >> 32, u64::from(object.cell_bytes));
        let array = JitEmptyArrayAllocationPlan::default();
        assert_eq!(
            array.cell_bytes as usize,
            otter_gc::page::align_up(
                otter_gc::header::HEADER_SIZE + std::mem::size_of::<crate::array::ArrayBody>(),
                otter_gc::page::CELL_SIZE,
            )
        );
        assert_eq!(array.header_word as u8, crate::array::ARRAY_BODY_TYPE_TAG);
        assert_eq!((array.header_word >> 16) as u16, 0);
        assert_eq!(array.header_word >> 32, u64::from(array.cell_bytes));
        let body = crate::array::ArrayBody::default();
        assert!(body.slab.is_null());
        assert!(body.exotic.is_null());
        assert_eq!(body.length(), 0);
    }
}

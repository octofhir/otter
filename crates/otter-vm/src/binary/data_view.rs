//! `DataView` value (ECMA-262 §25.3).
//!
//! A `DataView` is an object-shaped view over an
//! [`super::JsArrayBuffer`] that exposes typed access methods at
//! arbitrary byte offsets, with explicit byte-order control. Unlike
//! `TypedArray`, every `getX` / `setX` accepts an optional
//! `littleEndian` flag (default big-endian, matching §25.3.1.1).
//!
//! # Contents
//! - [`JsDataView`] — `Copy` GC handle to [`DataViewBodyGc`].
//! - [`DataViewBodyGc`] — GC body.
//!
//! # Invariants
//! - `byte_offset` and `byte_length` are construction-time values;
//!   a tracking view derives its live end from the backing storage.
//! - [JsDataView::live_range] checks the current buffer size after coercion
//!   and returns the exact bounds from the same observation.
//! - No `Rc` / `Arc` / `Cell` / `RefCell` inside the GC body.
//! - A null expando handle and a prototype hole are the absent states.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-dataview-objects>

#![forbid(unsafe_code)]

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use otter_gc::BodyTracer;

use super::array_buffer::JsArrayBuffer;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`DataViewBodyGc`].
pub const DATA_VIEW_BODY_TYPE_TAG: u8 = 0x2a;

/// GC body for `Value::DataView` per ECMA-262 §25.3.
#[derive(Debug)]
#[repr(C)]
pub struct DataViewBodyGc {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<DATA_VIEW_BODY_TYPE_TAG>,
    /// Backing buffer tag and compressed handle.
    pub buffer: JsArrayBuffer,
    /// `true` when the view was constructed without an explicit
    /// `byteLength` over a resizable buffer — its length auto-tracks the
    /// live buffer size (§25.3.4.1 GetViewByteLength, AUTO).
    pub length_tracking: bool,
    /// Byte offset into the backing buffer (construction-time).
    pub byte_offset: usize,
    /// View byte length (construction-time; ignored when
    /// `length_tracking` is set).
    pub byte_length: usize,
    /// Lazy expando bag for ordinary own properties (`dv.x = 1`,
    /// `Object.defineProperty(dv, …)`). Null until first write —
    /// a `DataView` is an ordinary extensible object per §25.3.
    expando: crate::object::JsObject,
    /// Subclass `[[Prototype]]` selected at construction. A hole means
    /// the realm's %DataView.prototype%. Body-resident so a moving
    /// collection carries it with the object.
    custom_proto: crate::Value,
}

const _: () = assert!(std::mem::offset_of!(DataViewBodyGc, map) == 0);
const _: () = assert!(size_of::<DataViewBodyGc>() <= 48);

impl otter_gc::SafeTraceable for DataViewBodyGc {
    otter_gc::image_scalars!(
        map,
        buffer,
        length_tracking,
        byte_offset,
        byte_length,
        expando,
        custom_proto;
        |_body, _tail| {}
    );
    const TYPE_TAG: u8 = DATA_VIEW_BODY_TYPE_TAG;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::of_type(DATA_VIEW_BODY_TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        // The backing `JsArrayBuffer` owns its own GC handles
        // (`LocalArrayBufferHandle` / `SharedArrayBufferHandle`);
        // forward the trace so its body survives the cycle.
        self.buffer.trace_handle(visitor);
        if !self.expando.is_null() {
            visitor.handle(&mut self.expando);
        }
        self.custom_proto.trace_body(visitor);
    }
}

impl DataViewBodyGc {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.custom_proto, visitor);
    }
}

/// 4-byte compressed GC handle to a [`DataViewBodyGc`]. `Copy`. Packs
/// into [`crate::Value`] under `TAG_PTR_OBJECT`.
pub type DataViewHandle = otter_gc::Gc<DataViewBodyGc>;

/// Allocate a DataView body on the GC heap.
///
/// # Errors
///
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_data_view(
    heap: &mut otter_gc::GcHeap,
    buffer: JsArrayBuffer,
    byte_offset: usize,
    byte_length: usize,
) -> Result<DataViewHandle, otter_gc::OutOfMemory> {
    heap.alloc(DataViewBodyGc {
        map: otter_gc::cell_map::TypeMap::NEW,
        buffer,
        byte_offset,
        byte_length,
        length_tracking: false,
        expando: crate::object::JsObject::null(),
        custom_proto: crate::Value::hole(),
    })
}

/// Cheap-to-copy `DataView` handle.
///
/// Backed by a 4-byte compressed GC handle; `Copy + Eq + Hash`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct JsDataView {
    handle: DataViewHandle,
}

impl JsDataView {
    /// Construct a fresh view. Caller must already have bounds-checked
    /// `byte_offset` and `byte_length` against the backing buffer
    /// (see §25.3.1.1 `DataView`).
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        buffer: JsArrayBuffer,
        byte_offset: usize,
        byte_length: usize,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let handle = alloc_data_view(heap, buffer, byte_offset, byte_length)?;
        Ok(Self { handle })
    }

    /// Rewrap an existing handle.
    #[must_use]
    pub fn from_handle(handle: DataViewHandle) -> Self {
        Self { handle }
    }

    /// Underlying GC handle.
    #[must_use]
    pub fn handle(self) -> DataViewHandle {
        self.handle
    }

    /// Backing buffer.
    #[must_use]
    pub fn buffer(self, heap: &otter_gc::GcHeap) -> JsArrayBuffer {
        heap.read_payload(self.handle, |body| body.buffer)
    }

    /// Byte offset into the backing buffer.
    #[must_use]
    pub fn byte_offset(self, heap: &otter_gc::GcHeap) -> usize {
        heap.read_payload(self.handle, |body| body.byte_offset)
    }

    /// View byte length (construction-time slot; for a length-tracking
    /// view use [`Self::current_byte_length`] for the live size).
    #[must_use]
    pub fn byte_length(self, heap: &otter_gc::GcHeap) -> usize {
        heap.read_payload(self.handle, |body| body.byte_length)
    }

    /// Whether the view auto-tracks the backing buffer's length
    /// (constructed without an explicit `byteLength` over a resizable
    /// buffer).
    #[must_use]
    pub fn is_length_tracking(self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.handle, |body| body.length_tracking)
    }

    /// Mark the view as length-tracking (AUTO byte length).
    pub fn set_length_tracking(self, heap: &mut otter_gc::GcHeap) {
        heap.set_scalar(
            self.handle,
            otter_gc::gc_field!(DataViewBodyGc, length_tracking),
            true,
        );
    }

    /// IsViewOutOfBounds (§25.3.4) — `true` when the backing buffer is
    /// detached, the offset is past the end, or a fixed-length view no
    /// longer fits inside a shrunk resizable buffer.
    #[must_use]
    pub fn is_out_of_bounds(self, heap: &otter_gc::GcHeap) -> bool {
        self.live_range(heap).is_none()
    }

    /// One noncollecting observation of the view and its attached buffer.
    /// The caller must finish the byte access before reentering JavaScript.
    pub(super) fn live_range(
        self,
        heap: &otter_gc::GcHeap,
    ) -> Option<(JsArrayBuffer, std::ops::Range<usize>)> {
        heap.read_payload(self.handle, |body| {
            let available = body.buffer.attached_byte_length(heap)?;
            let start = body.byte_offset;
            let end = if body.length_tracking {
                available
            } else {
                start.checked_add(body.byte_length)?
            };
            (start <= end && end <= available).then_some((body.buffer, start..end))
        })
    }

    /// GetViewByteLength (§25.3.4) — the live byte length. For a
    /// length-tracking view this is `bufferByteLength - byteOffset`;
    /// for a fixed view it is the construction-time length. Callers must
    /// first reject [`Self::is_out_of_bounds`].
    #[must_use]
    pub fn current_byte_length(self, heap: &otter_gc::GcHeap) -> usize {
        let (buffer, off, len, tracking) = heap.read_payload(self.handle, |body| {
            (
                body.buffer,
                body.byte_offset,
                body.byte_length,
                body.length_tracking,
            )
        });
        if tracking {
            buffer.byte_length(heap).saturating_sub(off)
        } else {
            len
        }
    }

    /// Subclass prototype override stamped at construction, if any.
    #[must_use]
    pub fn custom_proto(self, heap: &otter_gc::GcHeap) -> Option<crate::Value> {
        heap.read_payload(self.handle, |body| {
            (!body.custom_proto.is_hole()).then_some(body.custom_proto)
        })
    }

    /// Stamp the construction-time subclass prototype.
    pub fn set_custom_proto(self, heap: &mut otter_gc::GcHeap, proto: crate::Value) {
        heap.store_field(self.handle, proto, |body| &mut body.custom_proto);
    }

    /// Lazy expando bag for ordinary own properties, if created.
    #[must_use]
    pub fn expando(self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.handle, |body| {
            (!body.expando.is_null()).then_some(body.expando)
        })
    }

    /// Install / replace the lazy expando bag.
    pub fn set_expando(self, heap: &mut otter_gc::GcHeap, expando: crate::object::JsObject) {
        heap.store_field(self.handle, expando, |body| &mut body.expando);
    }

    /// Identity comparison via GC handle offset.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.handle == other.handle
    }

    /// Backing-pointer for cycle / identity sets.
    #[must_use]
    pub fn identity_addr(self) -> *const () {
        self.handle.offset() as usize as *const ()
    }
}

//! Heap payload for `Value::Temporal`.
//!
//! All `Temporal.*` values share one [`Value`](crate::Value) variant
//! that wraps a [`TemporalHandle`] (compressed `Gc<TemporalBody>`).
//! Each variant of the payload corresponds to one ECMA-262 / Temporal
//! proposal type.
//!
//! The payload is immutable from JS's perspective — every method that
//! produces a new value (e.g. `add`, `subtract`, `with`) allocates a
//! fresh [`JsTemporal`] handle.
//!
//! # Contents
//! - [`TemporalPayload`] — sum type over the shipped Temporal value
//!   kinds.
//! - [`TemporalKind`] — light tag used by the dispatcher to route
//!   prototype lookups without inspecting the payload bytes.
//! - [`JsTemporal`] — heap handle.
//!
//! # Invariants
//! The cell owns one key into the isolate's aligned Temporal pages. Only
//! the cell's expando and prototype are GC edges. Sweep releases the key.
//!
//! # See also
//! - <https://tc39.es/proposal-temporal/>

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
/// One immutable JavaScript Temporal value backed by the `temporal` crate.
#[derive(Debug, Clone)]
pub enum TemporalPayload {
    /// `Temporal.Instant` — point on the UTC timeline.
    Instant(temporal::Instant),
    /// `Temporal.Duration` — calendar / time difference.
    Duration(temporal::Duration),
    /// `Temporal.PlainDate` — `YYYY-MM-DD` calendar date.
    PlainDate(temporal::PlainDate),
    /// `Temporal.PlainTime` — wall-clock time without a date.
    PlainTime(temporal::PlainTime),
    /// `Temporal.PlainDateTime` — combined wall-clock date + time.
    PlainDateTime(temporal::PlainDateTime),
    /// `Temporal.PlainYearMonth` — `YYYY-MM` calendar year+month.
    PlainYearMonth(temporal::PlainYearMonth),
    /// `Temporal.PlainMonthDay` — `MM-DD` calendar month+day.
    PlainMonthDay(temporal::PlainMonthDay),
    /// `Temporal.ZonedDateTime` — instant + IANA time zone + calendar.
    ZonedDateTime(temporal::ZonedDateTime),
}

impl TemporalPayload {
    /// Tag for routing prototype dispatch.
    #[must_use]
    pub fn kind(&self) -> TemporalKind {
        match self {
            TemporalPayload::Instant(_) => TemporalKind::Instant,
            TemporalPayload::Duration(_) => TemporalKind::Duration,
            TemporalPayload::PlainDate(_) => TemporalKind::PlainDate,
            TemporalPayload::PlainTime(_) => TemporalKind::PlainTime,
            TemporalPayload::PlainDateTime(_) => TemporalKind::PlainDateTime,
            TemporalPayload::PlainYearMonth(_) => TemporalKind::PlainYearMonth,
            TemporalPayload::PlainMonthDay(_) => TemporalKind::PlainMonthDay,
            TemporalPayload::ZonedDateTime(_) => TemporalKind::ZonedDateTime,
        }
    }
}

/// Light tag for [`TemporalPayload`] variants. Used by the
/// dispatcher to pick the right prototype table without re-matching
/// the payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TemporalKind {
    /// `Temporal.Instant` instance.
    Instant,
    /// `Temporal.Duration` instance.
    Duration,
    /// `Temporal.PlainDate` instance.
    PlainDate,
    /// `Temporal.PlainTime` instance.
    PlainTime,
    /// `Temporal.PlainDateTime` instance.
    PlainDateTime,
    /// `Temporal.PlainYearMonth` instance.
    PlainYearMonth,
    /// `Temporal.PlainMonthDay` instance.
    PlainMonthDay,
    /// `Temporal.ZonedDateTime` instance.
    ZonedDateTime,
}

impl TemporalKind {
    /// JS-visible class name (`"Instant"` / `"Duration"` / …).
    #[must_use]
    pub const fn class_name(self) -> &'static str {
        match self {
            TemporalKind::Instant => "Instant",
            TemporalKind::Duration => "Duration",
            TemporalKind::PlainDate => "PlainDate",
            TemporalKind::PlainTime => "PlainTime",
            TemporalKind::PlainDateTime => "PlainDateTime",
            TemporalKind::PlainYearMonth => "PlainYearMonth",
            TemporalKind::PlainMonthDay => "PlainMonthDay",
            TemporalKind::ZonedDateTime => "ZonedDateTime",
        }
    }

    /// Resolve a `Temporal.<Type>` member name to its kind tag.
    #[must_use]
    pub fn from_class_name(name: &str) -> Option<Self> {
        Some(match name {
            "Instant" => TemporalKind::Instant,
            "Duration" => TemporalKind::Duration,
            "PlainDate" => TemporalKind::PlainDate,
            "PlainTime" => TemporalKind::PlainTime,
            "PlainDateTime" => TemporalKind::PlainDateTime,
            "PlainYearMonth" => TemporalKind::PlainYearMonth,
            "PlainMonthDay" => TemporalKind::PlainMonthDay,
            "ZonedDateTime" => TemporalKind::ZonedDateTime,
            _ => return None,
        })
    }
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`TemporalBody`].
pub const TEMPORAL_BODY_TYPE_TAG: u8 = 0x27;

/// Traced object fields and the key of an immutable Temporal record.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = TEMPORAL_BODY_TYPE_TAG, value_cell)]
#[repr(C)]
pub struct TemporalBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<TEMPORAL_BODY_TYPE_TAG>,
    /// Rust pages provide the alignment required by i128 epoch values.
    #[pelt(skip)]
    payload: otter_gc::host_refs::PageKey<TemporalPayload>,
    /// Lazy expando bag for ordinary own properties. Temporal
    /// instances are ordinary extensible objects (§ proposal-temporal):
    /// `Object.defineProperty(dt, "year", …)` / `dt.x = 1` install
    /// here, shadowing the prototype accessors. Allocated on first
    /// write; traced like every other GC body field.
    pub expando: Option<crate::object::JsObject>,
    /// [[Prototype]] override installed by GetPrototypeFromConstructor
    /// when a subclass constructs the instance (or a later
    /// SetPrototypeOf). `None` means the per-kind realm prototype.
    pub prototype_override: Option<crate::object::JsObject>,
}

impl otter_gc::trace::ReleaseHostRefs for TemporalBody {
    fn release_host_refs(&mut self, table: otter_gc::host_refs::HostSlots<'_>) {
        self.payload.release(table);
    }
}

impl TemporalBody {
    fn record<'a>(&self, heap: &'a otter_gc::GcHeap) -> &'a TemporalPayload {
        self.payload
            .get(heap.host_refs())
            .expect("live Temporal record")
    }
}

/// 4-byte compressed GC handle to a [`TemporalBody`]. `Copy`. Packs
/// into [`crate::Value`] under `TAG_PTR_OBJECT`.
pub type TemporalHandle = otter_gc::Gc<TemporalBody>;

/// Allocate a Temporal body on the GC heap.
///
/// # Errors
///
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_temporal(
    heap: &mut otter_gc::GcHeap,
    payload: TemporalPayload,
) -> Result<TemporalHandle, otter_gc::OutOfMemory> {
    otter_gc::host_refs::PageKey::install(heap, payload, |heap, payload| {
        heap.alloc_old(TemporalBody {
            map: otter_gc::cell_map::TypeMap::NEW,
            payload,
            expando: None,
            prototype_override: None,
        })
    })
}

/// Heap handle for [`crate::Value::Temporal`].
///
/// Backed by a GC body ([`TemporalBody`]). The wrapper caches the
/// lightweight [`TemporalKind`] discriminator so prototype routing and
/// `typeof`-style display avoid a heap touch; the full payload lives
/// in the typed arena.
#[derive(Debug, Clone, Copy)]
pub struct JsTemporal {
    inner: TemporalHandle,
    kind: TemporalKind,
}

impl JsTemporal {
    /// Allocate a fresh handle wrapping `payload` on the GC heap.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        payload: TemporalPayload,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let kind = payload.kind();
        Ok(Self {
            inner: alloc_temporal(heap, payload)?,
            kind,
        })
    }

    /// Run `f` against the payload borrowed from its arena.
    ///
    /// The closure receives `&TemporalPayload`; the borrow does not
    /// escape, so the call is sound under the single-mutator otter-gc
    /// contract.
    #[inline]
    #[must_use]
    pub fn with_payload<F, R>(self, heap: &otter_gc::GcHeap, f: F) -> R
    where
        F: FnOnce(&TemporalPayload) -> R,
    {
        heap.read_payload(self.inner, |body| f(body.record(heap)))
    }

    /// Clone the payload from its arena. Used by helpers that
    /// need to return the payload across a borrow boundary
    /// (`require_instant`, `require_duration`, …). `temporal`
    /// value types are small `Clone` records — `Instant` / `Duration`
    /// / `PlainTime` are `Copy`; `PlainDate` / `PlainDateTime` clone
    /// a calendar tag.
    #[inline]
    #[must_use]
    pub fn payload_clone(self, heap: &otter_gc::GcHeap) -> TemporalPayload {
        self.with_payload(heap, Clone::clone)
    }

    /// Read the lazy expando bag, if any ordinary own property
    /// (`Object.defineProperty(dt, …)` / `dt.x = 1`) created one.
    #[inline]
    #[must_use]
    pub fn expando(self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.inner, |body| body.expando)
    }

    /// Install / replace the lazy expando bag.
    pub fn set_expando(self, heap: &mut otter_gc::GcHeap, expando: crate::object::JsObject) {
        heap.store_field(self.inner, Some(expando), |body| &mut body.expando);
    }

    /// Tag for prototype routing. Read from the wrapper-side cache
    /// without a heap touch.
    #[inline]
    #[must_use]
    pub fn kind(self) -> TemporalKind {
        self.kind
    }

    /// Raw GC handle — used by tracing and write barriers.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn handle(self) -> TemporalHandle {
        self.inner
    }

    /// Rebuild a [`JsTemporal`] from a pre-existing [`TemporalHandle`].
    /// Reads the body once to recover the cached
    /// [`TemporalKind`] discriminator.
    #[inline]
    #[must_use]
    pub fn from_handle(heap: &otter_gc::GcHeap, handle: TemporalHandle) -> Self {
        let kind = heap.read_payload(handle, |body| body.record(heap).kind());
        Self {
            inner: handle,
            kind,
        }
    }

    /// Identity comparison — `===` follows compressed-offset equality.
    #[inline]
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.inner == other.inner
    }

    /// Subclass / SetPrototypeOf [[Prototype]] override, if installed.
    #[must_use]
    pub fn prototype_override(self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.inner, |body| body.prototype_override)
    }

    /// Install a [[Prototype]] override (GetPrototypeFromConstructor
    /// with a subclass `new.target`).
    pub fn set_prototype_override(
        self,
        heap: &mut otter_gc::GcHeap,
        proto: crate::object::JsObject,
    ) {
        heap.store_field(self.inner, Some(proto), |body| &mut body.prototype_override);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_record_is_reclaimed_with_its_owner() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let instant = temporal::Instant::try_new(42).unwrap();
        let value = JsTemporal::new(&mut heap, TemporalPayload::Instant(instant)).unwrap();
        assert_eq!(
            JsTemporal::from_handle(&heap, value.handle()).kind(),
            TemporalKind::Instant
        );
        assert!(value.with_payload(&heap, |record| std::ptr::from_ref(record).is_aligned()));
        assert!(matches!(value.payload_clone(&heap), TemporalPayload::Instant(x) if x == instant));
        assert_eq!(heap.host_refs().len(), 1);
        heap.collect_full(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        assert!(!std::mem::needs_drop::<TemporalBody>());
    }
}

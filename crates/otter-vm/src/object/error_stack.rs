//! Managed, immutable call stacks captured for JavaScript errors.
//!
//! # Contents
//! - [ErrorStackDraft] writes frames directly into one contiguous byte stream.
//! - [ErrorStackBody] owns the encoded names and source text in a Rust page.
//! - [Frames] lends one record at a time while its sidecar stays borrowed.
//!
//! # Invariants
//! Unsigned LEB128 fields encode the function, span, text lengths and
//! optional source position. Names and modules can reuse their preceding value.
//! Only the first frame retains source text. The stream contains no pointers,
//! padding or managed references. Individual call sites restart the stream.
//! Matching consecutive captures share one record until the last owning
//! sidecar releases it. The isolate's weak hint never retains a stack.
//! Capture copies the initialized bytes. Restore assigns local page keys.
//!
//! # See also
//! [super::ExoticSlots] owns the page key and traces the cached string.

#![forbid(unsafe_code)]

use super::{ExoticSlots, JsObject, ensure_exotic};
use crate::gc_trace::HeapRoots;
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _};
use crate::run_control::StackFrameSnapshot;
use otter_gc::{ExternalMemory, GcHeap, OutOfMemory, host_refs::PageKey};
use otter_resource::{ResourceAccount, SharedSource, SharedSourceError};

pub(crate) type ErrorStackHandle = PageKey<ErrorStackBody>;
impl crate::heap_read::RootData for ErrorStackHandle {}

// At most eight u32 fields, each requiring at most five bytes. Build
// the header on the stack so the destination reserves the exact record.
fn encode(fields: &[u32], buffer: &mut [u8; 40]) -> usize {
    let mut end = 0;
    for &field in fields {
        let mut word = field;
        while word >= 128 {
            buffer[end] = (word as u8) | 128;
            end += 1;
            word >>= 7;
        }
        buffer[end] = word as u8;
        end += 1;
    }
    end
}

fn decode(input: &mut &[u8]) -> u32 {
    let mut value = 0;
    for shift in (0..=28).step_by(7) {
        let &byte = input.split_off_first().expect("captured frame field");
        value |= u32::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return value;
        }
    }
    unreachable!("oversized captured frame field")
}

/// Immutable record in an isolate-owned page. Short stacks fit inside
/// the slot. Longer stacks spill only the encoded bytes.
pub(crate) struct ErrorStackBody {
    owners: u32,
    pub(super) frame_count: u32,
    pub(super) bytes: smallvec::SmallVec<[u8; 64]>,
    pub(super) charge: ExternalMemory,
}

impl ErrorStackBody {
    pub(super) fn extent(len: usize) -> u64 {
        size_of::<Self>() as u64 + if len > 64 { len as u64 } else { 0 }
    }

    fn acquire(
        heap: &mut GcHeap,
        count: u32,
        bytes: &[u8],
        reserve: impl FnOnce(&mut GcHeap, u64) -> Result<ExternalMemory, OutOfMemory>,
    ) -> Result<ErrorStackHandle, OutOfMemory> {
        let last = heap
            .isolate_roots::<HeapRoots>()
            .and_then(|roots| roots.last_error_stack);
        if let Some(key) = last
            && let Some(record) = key.get_mut(heap.host_refs_mut())
            && record.frame_count == count
            && record.bytes.as_slice() == bytes
            && let Some(owners) = record.owners.checked_add(1)
        {
            record.owners = owners;
            return Ok(key);
        }

        let charge = reserve(heap, Self::extent(bytes.len()))?;
        let record = Self {
            owners: 1,
            frame_count: count,
            bytes: smallvec::SmallVec::from_slice(bytes),
            charge,
        };
        debug_assert_eq!(record.charge.bytes(), Self::extent(record.bytes.len()));
        let key = PageKey::reserve::<ExoticSlots>(heap, record);
        heap.isolate_roots_mut::<HeapRoots>().last_error_stack = Some(key);
        Ok(key)
    }

    pub(super) fn release(key: ErrorStackHandle, mut slots: otter_gc::host_refs::HostSlots<'_>) {
        let record = key.get_mut(slots.reborrow()).expect("live stack page");
        record.owners -= 1;
        if record.owners == 0 {
            key.release(slots);
        }
    }

    fn publish(heap: &mut GcHeap, sidecar: otter_gc::Gc<ExoticSlots>, key: ErrorStackHandle) {
        let previous = heap.edit_current(sidecar, key, |slots, key| {
            slots.error_stack_frames.replace(key)
        });
        if let Some(old) = previous {
            Self::release(old, heap.host_refs_mut());
        }
    }
}

impl ExoticSlots {
    pub(crate) fn stack_record<'a>(&self, heap: &'a GcHeap) -> Option<(u32, &'a [u8])> {
        let record = self
            .error_stack_frames?
            .get(heap.host_refs())
            .expect("live stack page");
        Some((record.frame_count, &record.bytes))
    }
}

pub(crate) fn restore_stack(
    heap: &mut GcHeap,
    sidecar: otter_gc::Gc<ExoticSlots>,
    count: u32,
    bytes: &[u8],
) -> Result<(), OutOfMemory> {
    let key = ErrorStackBody::acquire(heap, count, bytes, ExternalMemory::reserve_no_collect)?;
    ErrorStackBody::publish(heap, sidecar, key);
    Ok(())
}

struct Frames<'a> {
    remaining: u32,
    bytes: &'a [u8],
    name: &'a str,
    module: &'a str,
}

impl<'a> Frames<'a> {
    fn new(remaining: u32, bytes: &'a [u8]) -> Self {
        Self {
            remaining,
            bytes,
            name: "",
            module: "",
        }
    }

    fn text(&mut self, length: u32, previous: &'a str) -> &'a str {
        let Some(len) = length.checked_sub(1) else {
            return previous;
        };
        let bytes = self
            .bytes
            .split_off(..len as usize)
            .expect("captured frame text");
        std::str::from_utf8(bytes).expect("captured UTF-8")
    }
}

struct Frame<'a> {
    function_id: u32,
    name: &'a str,
    module: &'a str,
    span: (u32, u32),
    position: Option<(u32, u32, &'a [u8])>,
}

impl Frame<'_> {
    fn location(&self) -> Option<(u32, u32)> {
        self.position.map(|(line, col, _)| (line, col))
    }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Frame<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.remaining = self.remaining.checked_sub(1)?;
        let function_id = decode(&mut self.bytes);
        let lo = decode(&mut self.bytes);
        let hi = lo.wrapping_add(decode(&mut self.bytes));
        let name_len = decode(&mut self.bytes);
        let module_len = decode(&mut self.bytes);
        let position = decode(&mut self.bytes)
            .checked_sub(1)
            .map(|source_len| (decode(&mut self.bytes), decode(&mut self.bytes), source_len));
        self.name = self.text(name_len, self.name);
        self.module = self.text(module_len, self.module);
        let position = position.map(|(line, column, len)| {
            let source = self
                .bytes
                .split_off(..len as usize)
                .expect("captured source line");
            (line, column, source)
        });
        Some(Frame {
            function_id,
            name: self.name,
            module: self.module,
            span: (lo, hi),
            position,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.remaining as usize;
        (remaining, Some(remaining))
    }
}

fn with_error_stack<R>(
    obj: JsObject,
    heap: &GcHeap,
    read: impl FnOnce(Frames<'_>) -> R,
) -> Option<R> {
    heap.read_payload(obj, |body| {
        body.with_exotic(|sidecar| {
            let (count, bytes) = sidecar.stack_record(heap)?;
            Some(read(Frames::new(count, bytes)))
        })?
    })
}

/// Captured stack on its way to an immutable page slot.
#[derive(Default)]
pub(crate) struct ErrorStackDraft {
    frame_count: usize,
    bytes: Vec<u8>,
    name: std::ops::Range<u32>,
    module: std::ops::Range<u32>,
}

// Zero repeats the preceding text or indicates a missing position. One
// represents an explicitly empty string. A longer field than can fit here
// also exceeds the heap cell limit and is rejected before publication.
fn stored_len(bytes: &[u8]) -> u32 {
    (bytes.len() as u32).saturating_add(1)
}

fn changed(bytes: &[u8], previous: &std::ops::Range<u32>, text: &str) -> bool {
    bytes.get(previous.start as usize..previous.end as usize) != Some(text.as_bytes())
}

fn append_text(bytes: &mut Vec<u8>, previous: &mut std::ops::Range<u32>, text: &str) {
    let start = bytes.len() as u32;
    bytes.extend_from_slice(text.as_bytes());
    *previous = start..bytes.len() as u32;
}

impl ErrorStackDraft {
    /// No frame was captured.
    pub(crate) fn is_empty(&self) -> bool {
        self.frame_count == 0
    }

    /// Append the next frame, top of stack first.
    pub(crate) fn push(&mut self, frame: crate::stack_snapshot::StackFrameSnapshotView<'_>) {
        let position = frame.source.map(|source| {
            let (line, column) = source.line_col(frame.span.0);
            let text = if self.frame_count == 0 {
                source.line_text(line).unwrap_or_default()
            } else {
                ""
            };
            (line, column.saturating_sub(1), text.as_bytes())
        });
        self.push_parts(
            frame.function_id,
            frame.function_name,
            frame.module,
            frame.span,
            position,
        );
    }

    /// Append an owned snapshot, top of stack first.
    pub(crate) fn push_snapshot(&mut self, frame: &crate::run_control::StackFrameSnapshot) {
        let top = self.frame_count == 0;
        let position = frame.source_position.as_ref().map(|position| {
            let text: &str = if top { &position.source_line } else { "" };
            (position.line_number, position.start_column, text.as_bytes())
        });
        self.push_parts(
            frame.function_id,
            &frame.function_name,
            &frame.module,
            frame.span,
            position,
        );
    }

    fn push_parts(
        &mut self,
        function_id: u32,
        name: &str,
        module: &str,
        span: (u32, u32),
        position: Option<(u32, u32, &[u8])>,
    ) {
        let (line, column, source) = position.unwrap_or_default();
        let name = changed(&self.bytes, &self.name, name).then_some(name);
        let module = changed(&self.bytes, &self.module, module).then_some(module);
        let fields = [
            function_id,
            span.0,
            span.1.wrapping_sub(span.0),
            name.map_or(0, |text| stored_len(text.as_bytes())),
            module.map_or(0, |text| stored_len(text.as_bytes())),
            if position.is_some() {
                stored_len(source)
            } else {
                0
            },
            line,
            column,
        ];
        let count = if position.is_some() { 8 } else { 6 };
        let mut header = [0; 40];
        let header_len = encode(&fields[..count], &mut header);
        self.bytes.reserve(
            header_len + name.map_or(0, str::len) + module.map_or(0, str::len) + source.len(),
        );
        self.bytes.extend_from_slice(&header[..header_len]);
        if let Some(text) = name {
            append_text(&mut self.bytes, &mut self.name, text);
        }
        if let Some(text) = module {
            append_text(&mut self.bytes, &mut self.module, text);
        }
        self.bytes.extend_from_slice(source);
        self.frame_count += 1;
    }
}

/// Record the captured JS call-stack frames for an error object
/// (top-of-stack first). Replaces any previously captured frames and the
/// rendered `stack` string, as `Error.captureStackTrace` may re-capture onto
/// an existing target.
pub fn set_error_stack_frames(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    frames: Vec<crate::run_control::StackFrameSnapshot>,
) -> Result<(), OutOfMemory> {
    let mut draft = ErrorStackDraft::default();
    for frame in &frames {
        draft.push_snapshot(frame);
    }
    set_error_stack(obj, heap, &draft)
}

/// Publish captured frames on an error object; see [`set_error_stack_frames`].
pub(crate) fn set_error_stack(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    draft: &ErrorStackDraft,
) -> Result<(), OutOfMemory> {
    let bytes = draft.bytes.len();
    if bytes > u32::MAX as usize || draft.frame_count > u32::MAX as usize {
        return Err(OutOfMemory::AllocationTooLarge {
            requested_bytes: bytes as u64,
            max_bytes: u32::MAX as u64,
        });
    }
    ensure_exotic(obj, heap)?;
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        visitor.handle(obj);
    };
    let key = ErrorStackBody::acquire(
        heap,
        draft.frame_count as u32,
        &draft.bytes,
        |heap, extent| heap.reserve_external_with_roots(extent, &mut visit),
    )?;
    let sidecar = heap.read_payload(*obj, |body| body.exotic.get());
    ErrorStackBody::publish(heap, sidecar, key);
    heap.edit_current(sidecar, (), |slots, ()| {
        slots.error_stack_string = crate::string::JsStringHandle::null()
    });
    Ok(())
}

/// Copy frames, admitting each retained source line before publication.
pub fn error_stack_frames(
    obj: JsObject,
    heap: &GcHeap,
    account: &ResourceAccount,
) -> Result<Option<Vec<StackFrameSnapshot>>, SharedSourceError> {
    with_error_stack(obj, heap, |frames| {
        frames
            .map(|frame| {
                let module = frame.module.to_owned();
                let source_position = match frame.position {
                    Some((line_number, start_column, text)) => Some(crate::ErrorSourcePosition {
                        script_name: module.clone(),
                        line_number,
                        start_column,
                        source_line: SharedSource::read_utf8(account, text)?,
                    }),
                    None => None,
                };
                Ok(StackFrameSnapshot {
                    function_id: frame.function_id,
                    function_name: frame.name.to_owned(),
                    module,
                    span: frame.span,
                    source_position,
                })
            })
            .collect()
    })
    .transpose()
}

/// Format a captured stack without copying source lines.
pub(crate) fn visit_error_stack_frames(
    obj: JsObject,
    heap: &GcHeap,
    mut visitor: impl FnMut(&str, &str, Option<(u32, u32)>),
) -> bool {
    with_error_stack(obj, heap, |frames| {
        let nonempty = frames.remaining != 0;
        for frame in frames {
            visitor(frame.name, frame.module, frame.location());
        }
        nonempty
    })
    .unwrap_or(false)
}

/// Build a separate single-frame draft for every structured call site.
pub(crate) fn error_stack_frame_drafts(obj: JsObject, heap: &GcHeap) -> Vec<ErrorStackDraft> {
    with_error_stack(obj, heap, |frames| {
        frames
            .map(|frame| {
                let mut draft = ErrorStackDraft::default();
                draft.push_parts(
                    frame.function_id,
                    frame.name,
                    frame.module,
                    frame.span,
                    frame.position,
                );
                draft
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Function, module, position and source byte offset of the first frame.
pub(crate) fn error_stack_top_frame(
    obj: JsObject,
    heap: &GcHeap,
) -> Option<(String, String, Option<(u32, u32)>, u32)> {
    with_error_stack(obj, heap, |mut frames| {
        let frame = frames.next()?;
        Some((
            frame.name.to_owned(),
            frame.module.to_owned(),
            frame.location(),
            frame.span.0,
        ))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_stack_reuses_text_and_round_trips_large_fields() {
        let mut draft = ErrorStackDraft::default();
        let module = "α".repeat(100);
        let span = (u32::MAX, 0);
        draft.push_parts(u32::MAX, "f", &module, span, Some((u32::MAX, 128, b"x")));
        let first_len = draft.bytes.len();
        for _ in 0..2 {
            draft.push_parts(7, "f", &module, (1, 2), None);
        }
        assert_eq!(draft.bytes.len() - first_len, 2 * 6);
        draft.push_parts(8, "", "", (0, u32::MAX), None);

        let mut frames = Frames::new(4, &draft.bytes);
        let first = frames.next().unwrap();
        assert_eq!((first.function_id, first.span), (u32::MAX, span));
        assert_eq!(first.position, Some((u32::MAX, 128, b"x".as_slice())));
        for _ in 0..2 {
            let frame = frames.next().unwrap();
            assert_eq!((frame.name, frame.module), ("f", module.as_str()));
            assert_eq!(frame.position, None);
        }
        let last = frames.next().unwrap();
        assert_eq!((last.name, last.module, last.span), ("", "", (0, u32::MAX)));
        assert!(frames.bytes.is_empty());
    }

    #[test]
    fn error_stack_stream_distinguishes_empty_source_and_missing_position() {
        let mut draft = ErrorStackDraft::default();
        draft.push_parts(1, "é", "x", (4, 5), Some((0, 0, b"")));
        draft.push_parts(7, "", "y", (9, 10), None);
        let mut frames = Frames::new(2, &draft.bytes);
        let first = frames.next().unwrap();
        assert_eq!(
            (first.name, first.module, first.location()),
            ("é", "x", Some((0, 0)))
        );
        let second = frames.next().unwrap();
        assert_eq!(
            (second.function_id, second.span, second.location()),
            (7, (9, 10), None)
        );
        assert!(frames.next().is_none());
        assert!(frames.bytes.is_empty());
    }
}

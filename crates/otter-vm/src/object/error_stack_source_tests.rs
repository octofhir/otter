//! Accounted managed source arenas and fallible owned diagnostic extraction.
//!
//! # Contents
//! - Shared module names and the top source line count once in the typed record.
//! - The sole receiver/alias handles survive the cap-admission collection of
//!   a real publication.
//! - Borrowed formatting allocates no source copies; owned extraction admits each copy.
//! - A source-account refusal leaves the published managed arena unchanged.
//!
//! # Invariants
//! - Heap values use the standard interpreter handle scope and current slots.
//! - Arena records/UTF-8 bytes retain no code function liveness or Rust source lease.
//! - Assertions require exact receiver relocation and the canonical heap ledger.
//!
//! # See also
//! - `super::error_stack::ErrorStackBody` owns the managed immutable arena.
//! - `super::visit_error_stack_frames` owns borrowed diagnostic traversal.

use super::*;
use crate::{Interpreter, StackFrameSnapshot};
use otter_resource::{ResourceAccount, ResourceClass, ResourceLimits, SharedSource};

fn usage(account: &ResourceAccount) -> u64 {
    account
        .snapshot()
        .get(ResourceClass::SourceModuleBytes)
        .current()
}

#[test]
fn managed_source_arena_collects_roots_charges_exact_extent_and_extracts_fallibly() {
    let source_account = ResourceAccount::default();
    let text = format!("{}é𝄞", "long captured line ".repeat(8192));
    let source = SharedSource::admit(&source_account, text.clone()).unwrap();
    let mut vm = Interpreter::with_string_heap_cap(4 * 1024 * 1024).expect("arena interpreter");
    vm.gc_heap.set_gc_stress(0, false);
    vm.with_handle_scope(|vm, scope| {
        let owner = vm.scoped_object(scope).expect("fresh arena receiver");
        let alias = vm.scoped_value(scope, vm.escape_scoped(owner));
        let mut current = vm.escape_scoped(owner).as_object().unwrap();
        ensure_exotic(&mut current, &mut vm.gc_heap).unwrap();
        let before_offset = current.offset();
        let frames: Vec<_> = (0..3)
            .map(|index| StackFrameSnapshot {
                function_id: 123 + index,
                function_name: format!("frame{index}"),
                module: "captured.js".to_owned(),
                span: (1, 2),
                source_position: Some(crate::ErrorSourcePosition {
                    script_name: "captured.js".to_owned(),
                    line_number: 7,
                    start_column: 3,
                    source_line: source.clone(),
                }),
            })
            .collect();
        // All fields here fit in one byte except the top source length
        // (three bytes). The shared module name and source line occur once.
        let arena_bytes: usize = frames
            .iter()
            .map(|frame| frame.function_name.len())
            .sum::<usize>()
            + frames[0].module.len()
            + source.len()
            + 8 * frames.len()
            + 2;
        let physical = error_stack::ErrorStackBody::extent(arena_bytes) as usize;
        // Admission runs one emergency full collection (with
        // its scavenge) before refusing. Fill the remaining headroom with an
        // unreachable string so publication cannot be admitted without that
        // actual collection, which must then reclaim the garbage and keep the
        // receiver rooted through the publication's own root visitor.
        let headroom = vm.gc_heap.max_heap_bytes() - vm.gc_heap.stats().tracked_bytes;
        let garbage = usize::try_from(headroom).unwrap() - physical + 4096;
        crate::JsString::from_str(&"g".repeat(garbage), &mut vm.gc_heap)
            .expect("unreachable cap filler");
        assert!(
            vm.gc_heap.stats().tracked_bytes + physical as u64 > vm.gc_heap.max_heap_bytes(),
            "publication must exceed the cap before collecting"
        );
        let cycles = vm.gc_heap.gc_cycle_counts();
        set_error_stack_frames(&mut current, &mut vm.gc_heap, frames)
            .expect("collecting arena publication");
        assert!(vm.gc_heap.gc_cycle_counts().0 > cycles.0);
        assert!(vm.gc_heap.gc_cycle_counts().1 > cycles.1);
        assert_ne!(
            current.offset(),
            before_offset,
            "actual fresh receiver moved during arena allocation"
        );
        assert_eq!(Value::object(current), vm.escape_scoped(owner));
        assert_eq!(vm.escape_scoped(owner), vm.escape_scoped(alias));
        let stack = vm.gc_heap.read_payload(current, |body| {
            body.with_exotic(|exotic| exotic.error_stack_frames)
                .unwrap()
        });
        let record = stack.unwrap().get(vm.gc_heap.host_refs()).unwrap();
        assert_eq!(record.frame_count, 3);
        assert_eq!(record.bytes.len(), arena_bytes);
        assert_eq!(record.charge.bytes(), physical as u64);
        let heap_stats = vm.gc_heap.stats();
        assert_eq!(
            heap_stats.tracked_bytes,
            heap_stats.allocated_bytes as u64 + heap_stats.reserved_bytes
        );
        let before = usage(&source_account);
        let mut seen = 0;
        assert!(visit_error_stack_frames(
            current,
            &vm.gc_heap,
            |name, module, position| {
                assert_eq!(name, format!("frame{seen}"));
                assert_eq!(module, "captured.js");
                assert_eq!(position, Some((7, 3)));
                seen += 1;
            }
        ));
        assert_eq!(seen, 3);
        assert_eq!(
            usage(&source_account),
            before,
            "borrowed diagnostics create no owned source copies"
        );
        let extracted_account = ResourceAccount::default();
        let copied = error_stack_frames(current, &vm.gc_heap, &extracted_account)
            .unwrap()
            .unwrap();
        assert_eq!(usage(&extracted_account), text.len() as u64);
        for (index, frame) in copied.iter().enumerate() {
            let expected = if index == 0 { text.as_str() } else { "" };
            assert_eq!(
                frame.source_position.as_ref().unwrap().source_line.as_ref(),
                expected
            );
        }
        let copy_alias = copied.clone();
        assert_eq!(usage(&extracted_account), text.len() as u64);
        drop(copied);
        drop(copy_alias);
        assert_eq!(usage(&extracted_account), 0);
        let refused = ResourceAccount::new(
            ResourceLimits::builder()
                .limit(ResourceClass::SourceModuleBytes, 0)
                .build(),
        );
        assert!(matches!(
            error_stack_frames(current, &vm.gc_heap, &refused),
            Err(otter_resource::SharedSourceError::Resource(_))
        ));
        assert_eq!(usage(&refused), 0);
        assert_eq!(
            vm.gc_heap.read_payload(current, |body| body
                .with_exotic(|exotic| exotic.error_stack_frames)
                .unwrap()),
            stack
        );
        vm.force_gc()
            .expect("retain managed arena after owned refusal");
        let current = vm.escape_scoped(owner).as_object().unwrap();
        let final_copy = error_stack_frames(current, &vm.gc_heap, &extracted_account)
            .unwrap()
            .unwrap();
        assert_eq!(final_copy.len(), 3);
        assert_eq!(
            final_copy[0]
                .source_position
                .as_ref()
                .unwrap()
                .source_line
                .as_ref(),
            text
        );
        drop(final_copy);
        let mut current = current;
        let old = stack.unwrap();
        for _ in 0..2 {
            set_error_stack_frames(&mut current, &mut vm.gc_heap, Vec::new()).unwrap();
            assert!(old.get(vm.gc_heap.host_refs()).is_none());
            let key = vm.gc_heap.read_payload(current, |body| {
                body.with_exotic(|slots| slots.error_stack_frames.unwrap())
                    .unwrap()
            });
            let record = key.get(vm.gc_heap.host_refs()).unwrap();
            assert!(!record.bytes.spilled());
            assert_eq!(record.frame_count, 0);
        }
        assert_eq!(usage(&extracted_account), 0);
    });
    assert_eq!(usage(&source_account), text.len() as u64);
    drop(source);
    assert_eq!(usage(&source_account), 0);
}

#[test]
fn rejected_replacement_preserves_the_record_until_owner_death() {
    let mut vm = Interpreter::with_string_heap_cap(4 * 1024 * 1024).unwrap();
    let key = vm.with_handle_scope(|vm, scope| {
        let owner = vm.scoped_object(scope).unwrap();
        let mut current = vm.escape_scoped(owner).as_object().unwrap();
        let frame = |name| StackFrameSnapshot {
            function_id: 43,
            function_name: name,
            module: "m".to_owned(),
            span: (1, 3),
            source_position: None,
        };
        set_error_stack_frames(&mut current, &mut vm.gc_heap, vec![frame("kept".into())]).unwrap();
        let key = vm.gc_heap.read_payload(current, |body| {
            body.with_exotic(|slots| slots.error_stack_frames.unwrap())
                .unwrap()
        });
        assert!(
            set_error_stack_frames(
                &mut current,
                &mut vm.gc_heap,
                vec![frame("x".repeat(4 * 1024 * 1024))]
            )
            .is_err()
        );
        assert!(key.get(vm.gc_heap.host_refs()).is_some());
        assert_eq!(vm.escape_scoped(owner), Value::object(current));
        let frames = error_stack_frames(current, &vm.gc_heap, &ResourceAccount::default())
            .unwrap()
            .unwrap();
        assert_eq!(frames[0].function_name, "kept");
        key
    });
    vm.force_gc().unwrap();
    assert!(key.get(vm.gc_heap.host_refs()).is_none());
}

#[test]
fn consecutive_identical_captures_share_storage_until_last_owner_dies() {
    fn capture(heap: &mut otter_gc::GcHeap, value: Value, name: &str) -> ErrorStackHandle {
        let mut obj = value.as_object().unwrap();
        let frame = StackFrameSnapshot {
            function_id: 43,
            function_name: name.into(),
            module: "m".repeat(100),
            span: (1, 3),
            source_position: None,
        };
        set_error_stack_frames(&mut obj, heap, vec![frame]).unwrap();
        heap.read_payload(obj, |body| {
            body.with_exotic(|slots| slots.error_stack_frames.unwrap())
                .unwrap()
        })
    }

    let mut vm = Interpreter::with_string_heap_cap(4 * 1024 * 1024).unwrap();
    let last = vm.with_handle_scope(|vm, scope| {
        let a = vm.scoped_object(scope).unwrap();
        let b = vm.scoped_object(scope).unwrap();
        let save = |vm: &mut Interpreter, owner, name| {
            let value = vm.escape_scoped(owner);
            capture(&mut vm.gc_heap, value, name)
        };
        let first = save(vm, a, "a");
        assert_eq!(first, save(vm, b, "a"));
        vm.force_gc().unwrap();
        let second = save(vm, a, "b");
        assert_ne!(first, second);
        assert!(first.get(vm.gc_heap.host_refs()).is_some());
        let before = vm.gc_heap.stats().reserved_bytes;
        let extent = first.get(vm.gc_heap.host_refs()).unwrap().charge.bytes();
        assert_eq!(second, save(vm, b, "b"));
        assert_eq!(vm.gc_heap.stats().reserved_bytes, before - extent);
        assert!(first.get(vm.gc_heap.host_refs()).is_none());
        second
    });
    vm.force_gc().unwrap();
    assert!(last.get(vm.gc_heap.host_refs()).is_none());
    vm.with_handle_scope(|vm, scope| {
        let owner = vm.scoped_object(scope).unwrap();
        let value = vm.escape_scoped(owner);
        assert_ne!(last, capture(&mut vm.gc_heap, value, "b"));
    });
}

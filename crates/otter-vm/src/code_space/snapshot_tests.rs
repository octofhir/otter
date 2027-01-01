//! Physical code/source ownership through fallible capture, eviction and restore.
//!
//! # Contents
//! - Snapshot retention excludes donor mutable payload/executable/atom owners.
//! - Restores allocate independent feedback and work counters on first use.
//! - Rejected admissions preserve donor topology and release unpublished bytes.
//! - Escaped blocks and source-work cells retain their exact individual leases.
//! - An image chunk restores dormant and wakes on its first resolution.
//!
//! # Invariants
//! - Every observed charge belongs to the actual allocation's resource account.
//! - Donor compiler, source and decoded spelling storage is shared once. IDs are local.
//! - Final owner drops release the remaining physical charge exactly once.
//!
//! # See also
//! - `super::CodeSpaceSnapshot` owns captured physical metadata and execution.

use super::*;
use crate::property_atom::NameInterner;
use otter_bytecode::{Constant, FunctionCodeBuilder, Op, Operand};
use otter_resource::ResourceLimits;

fn current(account: &ResourceAccount) -> u64 {
    account
        .snapshot()
        .get(ResourceClass::SourceModuleBytes)
        .current()
}

fn limited(limit: u64) -> ResourceAccount {
    ResourceAccount::new(
        ResourceLimits::builder()
            .limit(ResourceClass::SourceModuleBytes, limit)
            .build(),
    )
}

fn module() -> BytecodeModule {
    let mut module = crate::test_support::minimal_bytecode_module("snapshot.js");
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::LoadUndefined, &[Operand::Register(0)]);
    code.push(
        Op::LoadProperty,
        &[
            Operand::Register(1),
            Operand::Register(0),
            Operand::ConstIndex(0),
        ],
    );
    code.push(Op::ReturnUndefined, &[]);
    module.functions[0].code = code.finish();
    module.constants.push(Constant::String {
        utf16: "payload".encode_utf16().collect(),
    });
    module
}

fn payload(space: &CodeSpace) -> Arc<ChunkPayload> {
    let ChunkResolution::Live { payload, .. } = space.resolve_chunk(0) else {
        panic!("live first payload")
    };
    payload
}

fn property_slot(context: &ExecutionContext) -> crate::feedback::PropertyFeedbackSlot<'_> {
    context
        .property_feedback_slot(0, 1, crate::property_ic::PropertyIcKind::Load)
        .unwrap()
}

#[test]
fn captured_code_shares_compiler_but_not_donor_execution_and_restores_independent_state() {
    let donor_account = ResourceAccount::default();
    let capture_account = ResourceAccount::default();
    let first_account = ResourceAccount::default();
    let second_account = ResourceAccount::default();
    let donor = Arc::new(CodeSpace::default());
    let context = donor
        .link_evictable_module(module(), SourceRegistry::default(), &donor_account)
        .unwrap();
    donor.resolve_atoms(&mut NameInterner::default());
    property_slot(&context).install(crate::property_ic::IcHandler::fixture_load(8));
    context.exec_function(0).unwrap().source_work().charge(37);
    let original = payload(&donor);
    let compiler = Arc::downgrade(&original.module);
    let old_payload = Arc::downgrade(&original);
    let old_executable = Arc::downgrade(&original.executable);
    let old_atoms = Arc::downgrade(&original.atoms);
    let compiler_bytes = original.module.retained_bytes();
    let snapshot = donor.capture(&capture_account).unwrap();
    let CapturedPayload::Linked { module, .. } = snapshot.chunks[0].payload.as_ref().unwrap()
    else {
        panic!("linked module");
    };
    assert!(Arc::ptr_eq(module, &original.module));
    let source = original.executable.function_arc(0).unwrap();
    let jit = source.jit_compile_snapshot(None);
    assert!(Arc::ptr_eq(
        source.source_work(),
        jit.code_block.source_work()
    ));
    assert_eq!(jit.code_block.source_work().total(), 37);
    drop(jit);
    drop(source);
    assert!(current(&capture_account) > 0);
    drop(original);
    drop(context);
    let candidate = donor.eviction_candidates().into_iter().next().unwrap();
    assert_eq!(
        donor.evict_candidate(candidate),
        ChunkEvictionResult::Evicted {
            retained_bytes: candidate.retained_bytes
        }
    );
    assert!(old_payload.upgrade().is_none());
    assert!(old_executable.upgrade().is_none());
    assert!(old_atoms.upgrade().is_none());
    assert!(compiler.upgrade().is_some());
    drop(donor);
    assert_eq!(
        current(&donor_account),
        compiler_bytes,
        "live snapshot keeps only donor immutable compiler allocation"
    );

    let mut first_names = NameInterner::default();
    let mut second_names = NameInterner::default();
    let _ = second_names.intern("unrelated preceding atom");
    let first = snapshot.restore(&mut first_names, &first_account).unwrap();
    let second = snapshot
        .restore(&mut second_names, &second_account)
        .unwrap();
    let a = payload(&first);
    let b = payload(&second);
    assert!(Arc::ptr_eq(&a.module, &b.module));
    assert!(!Arc::ptr_eq(&a.executable, &b.executable));
    assert!(!Arc::ptr_eq(&a.atoms, &b.atoms));
    let a_key = a.atoms.property_atom(0).unwrap();
    let b_key = b.atoms.property_atom(0).unwrap();
    assert_eq!(a_key.name(), "payload");
    assert!(std::ptr::eq(a_key.name(), b_key.name()));
    assert_eq!(a_key.atom().id(), first_names.lookup("payload"));
    assert_eq!(b_key.atom().id(), second_names.lookup("payload"));
    assert_ne!(
        first_names.lookup("payload"),
        second_names.lookup("payload")
    );
    let a_context = ExecutionContext::from_chunk_payload(Arc::clone(&a), 0, Arc::clone(&first));
    let b_context = ExecutionContext::from_chunk_payload(Arc::clone(&b), 0, Arc::clone(&second));
    let a_before = current(&first_account);
    let b_before = current(&second_account);
    assert_eq!(property_slot(&a_context).entry_count(), 0);
    assert!(
        current(&first_account) > a_before,
        "first use admits the block"
    );
    assert_eq!(current(&second_account), b_before);
    assert!(
        a.executable
            .function(0)
            .unwrap()
            .code
            .wordcode()
            .shares_storage(&module.functions[0].code)
    );
    let a_after = current(&first_account);
    assert_eq!(property_slot(&b_context).entry_count(), 0);
    property_slot(&a_context).install(crate::property_ic::IcHandler::fixture_load(8));
    a.executable.function(0).unwrap().source_work().charge(11);
    assert_eq!(property_slot(&a_context).entry_count(), 1);
    assert_eq!(property_slot(&b_context).entry_count(), 0);
    assert_eq!(b.executable.function(0).unwrap().source_work().total(), 0);
    assert_eq!(
        current(&first_account),
        a_after,
        "second lookup reuses the block"
    );
    assert!(current(&second_account) > b_before);
    drop(snapshot);
    assert_eq!(current(&capture_account), 0);
    assert_eq!(
        current(&donor_account),
        compiler_bytes,
        "restored compiler owners retain original single lease"
    );
    drop(a_context);
    drop(a);
    drop(first);
    assert_eq!(current(&first_account), 0);
    assert_eq!(current(&donor_account), compiler_bytes);
    drop(b_context);
    drop(b);
    drop(second);
    assert_eq!(current(&second_account), 0);
    assert_eq!(current(&donor_account), 0);
    assert!(compiler.upgrade().is_none());
}

#[test]
fn failed_capture_and_restore_admission_leave_original_tables_and_ids_unchanged() {
    let donor_account = ResourceAccount::default();
    let capture_account = ResourceAccount::default();
    let donor = Arc::new(CodeSpace::default());
    let context = donor
        .link_module(module(), SourceRegistry::default(), &donor_account)
        .unwrap();
    property_slot(&context).install(crate::property_ic::IcHandler::fixture_load(8));
    context.exec_function(0).unwrap().source_work().charge(37);
    let before = (
        donor.epoch.load(Ordering::Acquire),
        donor.chunks().len(),
        current(&donor_account),
    );
    let snapshot = donor.capture(&capture_account).unwrap();
    let capture_bytes = current(&capture_account);
    let refused_capture = limited(capture_bytes - 1);
    assert!(matches!(
        donor.capture(&refused_capture),
        Err(ResourceError::Exhausted { .. })
    ));
    assert_eq!(
        current(&refused_capture),
        0,
        "all unpublished capture owners roll back"
    );
    assert_eq!(
        (
            donor.epoch.load(Ordering::Acquire),
            donor.chunks().len(),
            current(&donor_account)
        ),
        before
    );
    assert_eq!(property_slot(&context).entry_count(), 1);
    assert_eq!(context.exec_function(0).unwrap().source_work().total(), 37);

    let probe_account = ResourceAccount::default();
    let probe = snapshot
        .restore(&mut NameInterner::default(), &probe_account)
        .unwrap();
    let restore_bytes = current(&probe_account);
    drop(probe);
    assert_eq!(current(&probe_account), 0);
    let refused_restore = limited(restore_bytes - 1);
    let mut names = NameInterner::default();
    assert!(matches!(
        snapshot.restore(&mut names, &refused_restore),
        Err(ResourceError::Exhausted { .. })
    ));
    assert_eq!(
        current(&refused_restore),
        0,
        "partial restored directory and tables remain unpublished"
    );
    assert_eq!(names.len(), 0, "failed restore never publishes atom IDs");
    assert_eq!(
        (
            donor.epoch.load(Ordering::Acquire),
            donor.chunks().len(),
            current(&donor_account)
        ),
        before
    );
    let fresh = snapshot.restore(&mut names, &probe_account).unwrap();
    assert!(matches!(
        fresh.resolve_chunk(0),
        ChunkResolution::Live {
            function_base: 0,
            ..
        }
    ));
    assert_eq!(fresh.chunks()[0].property_ic_site_base, 0);
    drop(fresh);
    drop(snapshot);
    drop(context);
    drop(donor);
    assert_eq!(current(&probe_account), 0);
    assert_eq!(current(&capture_account), 0);
    assert_eq!(current(&donor_account), 0);
}

#[test]
fn escaped_code_block_and_native_source_work_keep_their_individual_physical_leases() {
    let account = ResourceAccount::default();
    let space = Arc::new(CodeSpace::default());
    let context = space
        .link_evictable_module(module(), SourceRegistry::default(), &account)
        .unwrap();
    let block = context.executable_module().function_arc(0).unwrap();
    let work = Arc::clone(block.source_work());
    let block_bytes = std::mem::size_of::<crate::executable::CodeBlock>() as u64
        + block.retained_bytes()
        + block.code.wordcode().retained_bytes();
    let work_bytes = work.retained_bytes();
    let address = work.native_address();
    drop(context);
    let candidate = space.eviction_candidates().into_iter().next().unwrap();
    assert_eq!(
        space.evict_candidate(candidate),
        ChunkEvictionResult::Evicted {
            retained_bytes: candidate.retained_bytes
        }
    );
    drop(space);
    assert_eq!(current(&account), block_bytes + work_bytes);
    assert_eq!(work.native_address(), address);
    work.charge(41);
    assert_eq!(block.source_work().total(), 41);
    drop(block);
    assert_eq!(
        current(&account),
        work_bytes,
        "policy/native Arc owns the actual counter lease"
    );
    assert_eq!(work.native_address(), address);
    assert_eq!(work.total(), 41);
    drop(work);
    assert_eq!(current(&account), 0);
}

#[test]
fn an_image_chunk_restores_dormant_and_wakes_with_its_recorded_atoms() {
    let account = ResourceAccount::default();
    let donor = Arc::new(CodeSpace::default());
    donor
        .link_module(module(), SourceRegistry::default(), &account)
        .unwrap();
    // Two first-call links. The nested record is function 1 of the
    // intermediate body. Its defining module is still directory slot 0.
    let mut outer = module();
    let mut nested = outer.functions[0].clone();
    nested.id = 1;
    outer.functions.push(nested);
    donor
        .link_lazy_body(
            otter_bytecode::VerifiedBytecodeModule::new(outer).unwrap(),
            SourceRegistry::default(),
            &account,
            0,
        )
        .unwrap();
    donor
        .link_lazy_body(
            otter_bytecode::VerifiedBytecodeModule::new(module()).unwrap(),
            SourceRegistry::default(),
            &account,
            2,
        )
        .unwrap();
    let mut names = NameInterner::default();
    let _ = names.intern("first");
    donor.resolve_atoms(&mut names);
    let donor_ids: Vec<u32> = payload(&donor).atoms.ids().collect();
    let mut out = otter_gc::image_codec::ImageWriter::new();
    donor.capture(&account).unwrap().encode(&mut out, 0);
    let bytes: &'static [u8] = Box::leak(out.into_bytes().into_boxed_slice());
    let mut input = otter_gc::image_codec::ImageReader::new(bytes);
    // SAFETY: the bytes are an encoding of a directory without
    // program-image text, so no displacement is followed.
    let decoded = unsafe { CodeSpaceSnapshot::decode(&mut input, 0, &account) }.unwrap();
    let restored = decoded
        .restore(&mut NameInterner::default(), &account)
        .unwrap();
    let chunk = Arc::clone(&restored.chunks()[0]);
    let mut headers = Vec::new();
    restored.visit_function_headers(|header, alias| headers.push((header.id, alias)));
    assert_eq!(headers, [(0, None), (1, Some(0)), (2, None), (3, Some(2))]);
    assert!(
        chunk.payload.read().unwrap().is_none(),
        "headers wake nothing"
    );
    let nested = ExecutionContext::for_function_in(&restored, 3).unwrap();
    assert!(nested.is_linked_lazy_body(2));
    assert_eq!(nested.module_owner().function_base(), 0);
    assert!(
        restored.chunks()[1].payload.read().unwrap().is_none(),
        "looking up the defining module must not wake the intermediate body"
    );
    let woken = payload(&restored);
    assert_eq!(woken.atoms.ids().collect::<Vec<_>>(), donor_ids);
    assert!(chunk.dormant.lock().unwrap().is_none());
    assert!(
        Arc::ptr_eq(&woken, &payload(&restored)),
        "a chunk wakes once"
    );
}

#[test]
fn donor_warmup_costs_no_snapshot_bytes_and_failed_first_use_can_retry() {
    let donor = Arc::new(CodeSpace::default());
    let account = ResourceAccount::default();
    let context = donor
        .link_module(module(), SourceRegistry::default(), &account)
        .unwrap();
    let cold_account = ResourceAccount::default();
    let hot_account = ResourceAccount::default();
    let cold = donor.capture(&cold_account).unwrap();
    let _ = context.exec_function(0).unwrap();
    let hot = donor.capture(&hot_account).unwrap();
    assert_eq!(current(&cold_account), current(&hot_account));
    drop(cold);
    let probe = ResourceAccount::default();
    let space = hot.restore(&mut NameInterner::default(), &probe).unwrap();
    let minimum = current(&probe);
    let _ = payload(&space).executable.function_arc(0).unwrap();
    let body_bytes = current(&probe) - minimum;
    assert!(body_bytes > 0);
    drop(space);
    assert_eq!(current(&probe), 0);

    let capped = limited(minimum + body_bytes);
    let pressure = capped
        .reserve_exact(ResourceClass::SourceModuleBytes, body_bytes)
        .unwrap();
    let space = hot.restore(&mut NameInterner::default(), &capped).unwrap();
    let restored = payload(&space);
    assert!(restored.executable.function_arc(0).is_none());
    assert_eq!(current(&capped), minimum + body_bytes);
    drop(pressure);
    let block = restored.executable.function_arc(0).unwrap();
    assert_eq!(current(&capped), minimum + body_bytes);
    assert!(Arc::ptr_eq(
        &block,
        &restored.executable.function_arc(0).unwrap()
    ));
}

#[test]
fn dormant_image_admission_rolls_back_and_tables_outlive_directory() {
    let account = ResourceAccount::default();
    let donor = Arc::new(CodeSpace::default());
    donor
        .link_module(module(), SourceRegistry::default(), &account)
        .unwrap();
    donor.resolve_atoms(&mut NameInterner::default());
    let mut out = otter_gc::image_codec::ImageWriter::new();
    donor.capture(&account).unwrap().encode(&mut out, 0);
    let bytes: &'static [u8] = Box::leak(out.into_bytes().into_boxed_slice());
    let decode = |ledger: &ResourceAccount| {
        let mut input = otter_gc::image_codec::ImageReader::new(bytes);
        // SAFETY: the donor just encoded this directory with no external source references.
        unsafe { CodeSpaceSnapshot::decode(&mut input, 0, ledger) }
    };
    let probe = ResourceAccount::default();
    let image = decode(&probe).unwrap();
    let peak = probe
        .snapshot()
        .get(ResourceClass::SourceModuleBytes)
        .peak();
    let held = current(&probe);
    drop(image);
    assert_eq!(current(&probe), 0);
    let small = limited(peak - 1);
    assert!(decode(&small).is_none());
    assert_eq!(current(&small), 0);
    let exact = limited(peak);
    let image = decode(&exact).unwrap();
    let restored = image
        .restore(&mut NameInterner::default(), &account)
        .unwrap();
    let sibling = image
        .restore(&mut NameInterner::default(), &account)
        .unwrap();
    assert_eq!(current(&exact), held);
    drop(image);
    let shared = current(&exact);
    assert!(shared > 0 && shared < held);
    drop(restored);
    assert_eq!(current(&exact), shared);
    drop(sibling);
    assert_eq!(current(&exact), 0);
}

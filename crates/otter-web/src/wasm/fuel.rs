//! Meter synchronous Wasm execution against the calling isolate.
//!
//! # Contents
//! Export and start-function driver, import checkpoints and fuel settlement.
//!
//! # Invariants
//! Settle each interval once, including traps. Imported JS runs outside the
//! interval and consumes the same remaining budget. Never switch local tasks
//! with Wasmtime's thread-local trap handlers active.
//!
//! # See also
//! `super::run_import` and `super::boundary`.

use super::{Bridge, JsError, NativeCtx, StoreState};
use wasmtime::{AsContextMut, Store, StoreContextMut, Trap};

pub(super) fn start(
    ctx: &NativeCtx<'_>,
    mut store: StoreContextMut<'_, StoreState>,
) -> wasmtime::Result<()> {
    let limit = ctx.synchronous_work_limit();
    store.set_fuel(limit)?;
    store.data_mut().fuel_start = Some(limit);
    Ok(())
}

pub(super) fn settle(
    ctx: &mut NativeCtx<'_>,
    mut store: StoreContextMut<'_, StoreState>,
    exhausted: bool,
) -> wasmtime::Result<()> {
    let Some(limit) = store.data_mut().fuel_start.take() else {
        // A fatal import has already closed its interval.
        return Ok(());
    };
    let remaining = if exhausted { 0 } else { store.get_fuel()? };
    ctx.charge_guest_work(limit.saturating_sub(remaining))
        .map_err(|error| wasmtime::Error::new(JsError::Native(error)))
}

// Disarm under the same lock used by wake so a delayed interrupt cannot
// advance the epoch of a later invocation on this realm.
struct Epoch(std::sync::Mutex<Option<wasmtime::Engine>>);
impl std::task::Wake for Epoch {
    fn wake(self: std::sync::Arc<Self>) {
        if let Some(engine) = self.0.lock().expect("epoch lock").take() {
            engine.increment_epoch();
        }
    }
}

pub(super) fn drive<T>(
    ctx: &mut NativeCtx<'_>,
    store: &mut Store<StoreState>,
    run: impl FnOnce(&mut Store<StoreState>) -> wasmtime::Result<T>,
) -> wasmtime::Result<T> {
    start(ctx, store.as_context_mut())?;
    store.set_epoch_deadline(1);
    let epoch = std::sync::Arc::new(Epoch(std::sync::Mutex::new(Some(store.engine().clone()))));
    let result = ctx.with_guest_interrupt(epoch.clone().into(), |ctx| {
        let bridge = Bridge {
            ctx: std::ptr::from_mut(ctx) as usize,
        };
        store.data_mut().bridge = std::ptr::from_ref(&bridge) as usize;
        let result = NativeCtx::synchronous_foreign_call(|| run(store));
        store.data_mut().bridge = 0;
        result
    });
    epoch.0.lock().expect("epoch lock").take();
    let exhausted = matches!(
        result.as_ref().err().and_then(|e| e.downcast_ref::<Trap>()),
        Some(Trap::OutOfFuel)
    );
    let charge = settle(ctx, store.as_context_mut(), exhausted);
    if charge.is_err()
        && result
            .as_ref()
            .is_err_and(|e| e.is::<wasmtime::ThrownException>())
    {
        let _ = store.take_pending_exception();
    }
    charge?;
    result
}

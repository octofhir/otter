//! Thread-local suspension of a complete VM call chain.
//!
//! # Contents
//! A guarded native stack, its budget gate and the active stack bounds.
//!
//! # Invariants
//! The owning coroutine never migrates. Its activation records and GC roots
//! remain at their original addresses. Only the matching gate on the active
//! stack may yield. Cancellation resumes into the VM's interrupt path so
//! Rust unwinding never needs to cross trampoline or generated frames.
//!
//! # See also
//! [`crate::work_budget::WorkSliceGate`] and [`crate::Interpreter::jit_native_stack_limit`].

use crate::{
    InterruptFlag,
    work_budget::{WorkBudgetStats, WorkSliceGate},
};
use corosensei::{
    Coroutine, CoroutineResult, Yielder,
    stack::{DefaultStack, Stack},
};
use std::{cell::Cell, ops::ControlFlow, ptr::NonNull, sync::Arc};

type Target = Yielder<bool, WorkBudgetStats>;

#[derive(Clone, Copy)]
struct Active {
    id: *const (),
    target: NonNull<Target>,
    floor: usize,
    top: usize,
    foreign: bool,
}

thread_local! {
    static ACTIVE: Cell<Option<Active>> = const { Cell::new(None) };
}

pub(crate) fn stack_floor(marker: usize) -> Option<usize> {
    ACTIVE
        .get()
        .filter(|stack| (stack.floor..stack.top).contains(&marker))
        .map(|s| s.floor)
}

struct Restore(Option<Active>);
impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

pub(crate) fn defer_yield() -> bool {
    ACTIVE.get().is_some_and(|active| active.foreign)
}

impl crate::NativeCtx<'_> {
    /// Keep thread-local foreign frames on the current stack through re-entry.
    /// Hard limits and interrupt polls remain active inside the callback.
    pub fn synchronous_foreign_call<T>(run: impl FnOnce() -> T) -> T {
        let active = ACTIVE.get();
        let _restore = Restore(active);
        ACTIVE.set(active.map(|stack| Active {
            foreign: true,
            ..stack
        }));
        run()
    }

    /// Work available to a synchronous guest, including the rejecting step.
    #[must_use]
    pub fn synchronous_work_limit(&self) -> u64 {
        self.cx.interp.synchronous_work_limit()
    }

    /// Settle a synchronous guest batch before exposing its results to JS.
    pub fn charge_guest_work(&mut self, units: u64) -> Result<(), crate::NativeError> {
        let interp = &mut *self.cx.interp;
        interp.charge_native_loop_work(units).map_err(|error| {
            crate::native_function::vm_to_native_error(interp, error, "guest work")
        })
    }
}

struct Gate(Arc<()>);
impl WorkSliceGate for Gate {
    fn resume(&self, stats: WorkBudgetStats, interrupt: &InterruptFlag) -> bool {
        let Some(active) = ACTIVE.get() else {
            return false;
        };
        let marker = 0u8;
        if active.id != Arc::as_ptr(&self.0)
            || stack_floor(std::ptr::from_ref(&marker).addr()).is_none()
            || interrupt.is_set()
            || std::thread::panicking()
        {
            return false;
        }
        // SAFETY: only this coroutine publishes its borrowed yielder while
        // executing on its own stack. The parent restores the previous TLS
        // value on yield, return and panic. The Arc identity cannot be reused
        // while this gate exists. No pointer is stored in the sendable gate.
        unsafe { active.target.as_ref() }.suspend(stats)
    }
}

/// One non-migrating execution. The task must own all its inputs.
pub struct LocalExecution<T: 'static> {
    task: Coroutine<bool, WorkBudgetStats, T>,
    suspended: Option<Active>,
}

impl<T: 'static> LocalExecution<T> {
    /// Allocate a guarded stack before taking ownership of the task.
    ///
    /// # Errors
    /// Returns the OS allocation error if the stack cannot be mapped.
    pub fn new<S: 'static>(
        bytes: usize,
        state: S,
        run: impl FnOnce(S, Box<dyn WorkSliceGate>) -> T + 'static,
    ) -> Result<Self, (S, std::io::Error)> {
        let stack = match DefaultStack::new(bytes) {
            Ok(stack) => stack,
            Err(error) => return Err((state, error)),
        };
        let top = stack.base().get();
        let floor = top - bytes;
        let task = Coroutine::with_stack(stack, move |target, _| {
            let id = Arc::new(());
            ACTIVE.set(Some(Active {
                id: Arc::as_ptr(&id),
                target: NonNull::from(target),
                floor,
                top,
                foreign: false,
            }));
            run(state, Box::new(Gate(id)))
        });
        Ok(Self {
            task,
            suspended: None,
        })
    }

    /// Start or resume execution until the next budget boundary or completion.
    pub fn resume(&mut self, proceed: bool) -> ControlFlow<T, WorkBudgetStats> {
        let _restore = Restore(ACTIVE.replace(self.suspended.take()));
        match self.task.resume(proceed) {
            CoroutineResult::Yield(stats) => {
                self.suspended = ACTIVE.get();
                ControlFlow::Continue(stats)
            }
            CoroutineResult::Return(result) => ControlFlow::Break(result),
        }
    }
}

impl<T> Drop for LocalExecution<T> {
    fn drop(&mut self) {
        while self.suspended.is_some() {
            if let ControlFlow::Break(_) = self.resume(false) {
                break;
            }
        }
    }
}

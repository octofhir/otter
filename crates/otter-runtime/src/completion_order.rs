//! Optional admission-order delivery of managed async native completions.
//!
//! # Contents
//! [`CompletionOrder`] assigns one position per admitted future. A [`Ticket`]
//! either fills its position or removes it on inline settlement and cancellation.
//!
//! # Invariants
//! Every outstanding position owns an existing guaranteed admission, so
//! neither a slow head nor repeated cancellations can grow an unbounded queue.
//! Exactly one producer drains ready jobs. Posting and dropping host payloads
//! happen outside the mutex, including during reentrant cancellation.
//!
//! # See also
//! [`crate::runtime_activity::SpawnerCompletionSink`]

use otter_vm::host_completion::HostCompletionAdmission;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

type Post = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    next: u64,
    draining: bool,
    entries: BTreeMap<u64, Option<Post>>,
}

#[derive(Default)]
pub(crate) struct CompletionOrder(Mutex<Queue>);

struct Ticket {
    order: std::sync::Weak<CompletionOrder>,
    index: u64,
    admission: Option<HostCompletionAdmission>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.admission.is_some()
            && let Some(order) = self.order.upgrade()
        {
            order.finish(self.index, None);
        }
    }
}

impl CompletionOrder {
    pub(crate) fn admit(
        self: &Arc<Self>,
        admission: HostCompletionAdmission,
    ) -> Result<HostCompletionAdmission, String> {
        let mut queue = self.0.lock().expect("completion order");
        let index = queue.next;
        queue.next = index
            .checked_add(1)
            .ok_or("host completion sequence exhausted")?;
        queue.entries.insert(index, None);
        drop(queue);
        Ok(HostCompletionAdmission::new(Box::new(Ticket {
            order: Arc::downgrade(self),
            index,
            admission: Some(admission),
        })))
    }

    fn take(
        self: &Arc<Self>,
        token: HostCompletionAdmission,
    ) -> Result<(u64, HostCompletionAdmission), String> {
        let mut ticket = token
            .try_into_inner::<Ticket>()
            .map_err(|_| "foreign host admission")?;
        if !ticket.order.ptr_eq(&Arc::downgrade(self)) {
            return Err("host admission belongs to another isolate".into());
        }
        Ok((ticket.index, ticket.admission.take().expect("live ticket")))
    }

    pub(crate) fn inline(
        self: &Arc<Self>,
        token: HostCompletionAdmission,
    ) -> Result<HostCompletionAdmission, String> {
        let (index, admission) = self.take(token)?;
        self.finish(index, None);
        Ok(admission)
    }

    pub(crate) fn post(
        self: &Arc<Self>,
        token: HostCompletionAdmission,
        post: impl FnOnce(HostCompletionAdmission) + Send + 'static,
    ) -> Result<(), String> {
        let (index, admission) = self.take(token)?;
        self.finish(index, Some(Box::new(move || post(admission))));
        Ok(())
    }

    fn finish(&self, index: u64, post: Option<Post>) {
        let mut queue = self.0.lock().expect("completion order");
        if let Some(post) = post {
            *queue.entries.get_mut(&index).expect("live position") = Some(post);
        } else {
            queue.entries.remove(&index);
        }
        if queue.draining {
            return;
        }
        queue.draining = true;
        while let Some(first) = queue.entries.first_entry() {
            if first.get().is_none() {
                break;
            }
            let ready = first.remove().expect("ready position");
            drop(queue);
            ready();
            queue = self.0.lock().expect("completion order");
        }
        queue.draining = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(order: &Arc<CompletionOrder>) -> HostCompletionAdmission {
        order
            .admit(HostCompletionAdmission::new(Box::new(())))
            .unwrap()
    }

    #[test]
    fn reverse_delivery_skips_inline_and_cancelled_tickets() {
        let order = Arc::new(CompletionOrder::default());
        let first = ticket(&order);
        let inline = ticket(&order);
        let cancelled = ticket(&order);
        let last = ticket(&order);
        let (tx, rx) = std::sync::mpsc::channel();
        let tail = tx.clone();
        order.post(last, move |_| tail.send(2).unwrap()).unwrap();
        drop(order.inline(inline).unwrap());
        assert!(rx.try_recv().is_err());
        order
            .post(first, move |_| {
                drop(cancelled);
                tx.send(1).unwrap();
            })
            .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 2]);
        assert!(order.0.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn dropping_runner_releases_ready_results_behind_a_pending_head() {
        let order = Arc::new(CompletionOrder::default());
        let first = ticket(&order);
        let (tx, rx) = std::sync::mpsc::channel();
        order
            .post(ticket(&order), move |_| tx.send(()).unwrap())
            .unwrap();
        drop(order);
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        drop(first);
    }

    #[test]
    fn foreign_ticket_never_runs_on_another_isolate() {
        let a = Arc::new(CompletionOrder::default());
        let b = Arc::new(CompletionOrder::default());
        assert!(b.post(ticket(&a), |_| panic!("foreign delivery")).is_err());
        assert!(a.0.lock().unwrap().entries.is_empty());
    }
}

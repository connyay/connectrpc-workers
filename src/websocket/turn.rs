//! One event at a time for each stream.
//!
//! The runtime delivers a socket's next event while the handler of the last
//! one awaits. Left alone, a `B` would reach the handler before `on_open`
//! has let the stream in, and a `C` would end the stream before the last `B`
//! is answered. So an event waits for its [`Turn`] before it is looked at.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::future::poll_fn;
use std::task::{Context, Poll, Waker};

/// The events of one stream by ticket, in the order they came. It is the
/// first one's turn; the others leave a waker.
type Line = BTreeMap<u64, Option<Waker>>;

/// Keeps the events of each stream in order, for a
/// [`HibernatingServer`](super::HibernatingServer).
///
/// Keep one in a field of the Durable Object, next to its `State`, and lend
/// that one to every server. A new one for each event would know of no other
/// event, and so keep nothing in order.
///
/// It holds something only while an event is being handled. An idle stream
/// takes no space here, and hibernation loses nothing.
#[derive(Debug, Default)]
pub struct Turns {
    /// By connection id. A stream without events has no line.
    lines: RefCell<HashMap<String, Line>>,
}

impl Turns {
    /// For a new object, with no event in progress.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Join the line of the stream `id`, and wait for the events that joined
    /// before.
    pub(crate) async fn wait<'a>(&'a self, id: &'a str) -> Turn<'a> {
        let turn = self.join(id);
        poll_fn(|cx| turn.poll(cx)).await;
        turn
    }

    fn join<'a>(&'a self, id: &'a str) -> Turn<'a> {
        let mut lines = self.lines.borrow_mut();
        let line = lines.entry(id.to_owned()).or_default();
        let ticket = line.last_key_value().map_or(0, |(last, _)| last + 1);
        line.insert(ticket, None);
        Turn {
            turns: self,
            id,
            ticket,
        }
    }
}

/// An event's place in its stream's line, which dropping it gives up.
#[must_use = "the next event goes ahead once this is dropped"]
pub(crate) struct Turn<'a> {
    turns: &'a Turns,
    id: &'a str,
    ticket: u64,
}

impl Turn<'_> {
    fn poll(&self, cx: &Context<'_>) -> Poll<()> {
        let mut lines = self.turns.lines.borrow_mut();
        match lines.get_mut(self.id) {
            Some(line) if line.keys().next() != Some(&self.ticket) => {
                line.insert(self.ticket, Some(cx.waker().clone()));
                Poll::Pending
            }
            _ => Poll::Ready(()),
        }
    }

    /// Leave the line, and return the waker of the event now first in it.
    fn leave(&self) -> Option<Waker> {
        let mut lines = self.turns.lines.borrow_mut();
        let line = lines.get_mut(self.id)?;
        line.remove(&self.ticket);
        let Some(waker) = line.values_mut().next() else {
            lines.remove(self.id);
            return None;
        };
        waker.take()
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        // `leave` has let go of the lines: waking may poll the next event at
        // once.
        if let Some(waker) = self.leave() {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::{Pin, pin};

    /// The turn, if it has come.
    fn poll<'a>(turn: Pin<&mut impl Future<Output = Turn<'a>>>) -> Option<Turn<'a>> {
        match turn.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(turn) => Some(turn),
            Poll::Pending => None,
        }
    }

    fn is_idle(turns: &Turns) -> bool {
        turns.lines.borrow().is_empty()
    }

    #[test]
    fn events_of_a_stream_go_in_the_order_they_came() {
        let turns = Turns::new();
        let mut first = pin!(turns.wait("a"));
        let mut second = pin!(turns.wait("a"));
        let mut third = pin!(turns.wait("a"));
        let turn = poll(first.as_mut()).expect("nothing is ahead of the first");
        assert!(poll(second.as_mut()).is_none());
        assert!(poll(third.as_mut()).is_none());
        drop(turn);
        assert!(poll(third.as_mut()).is_none());
        let turn = poll(second.as_mut()).expect("the first is done");
        assert!(poll(third.as_mut()).is_none());
        drop(turn);
        assert!(poll(third.as_mut()).is_some());
        assert!(is_idle(&turns));
    }

    #[test]
    fn a_finished_event_wakes_the_next() {
        struct Flag(std::sync::atomic::AtomicBool);
        impl std::task::Wake for Flag {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let woken = std::sync::Arc::new(Flag(false.into()));
        let turns = Turns::new();
        let turn = poll(pin!(turns.wait("a"))).unwrap();
        let mut next = pin!(turns.wait("a"));
        let waker = Waker::from(woken.clone());
        assert!(
            next.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert!(!woken.0.load(std::sync::atomic::Ordering::SeqCst));
        drop(turn);
        assert!(woken.0.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn an_event_dropped_while_it_waits_holds_up_no_one() {
        let turns = Turns::new();
        let turn = poll(pin!(turns.wait("a"))).unwrap();
        let mut third = pin!(turns.wait("a"));
        {
            let mut second = pin!(turns.wait("a"));
            assert!(poll(second.as_mut()).is_none());
            assert!(poll(third.as_mut()).is_none());
        }
        drop(turn);
        assert!(poll(third.as_mut()).is_some());
        assert!(is_idle(&turns));
    }

    #[test]
    fn streams_do_not_wait_for_each_other() {
        let turns = Turns::new();
        let _turn = poll(pin!(turns.wait("a"))).unwrap();
        assert!(poll(pin!(turns.wait("b"))).is_some());
    }
}

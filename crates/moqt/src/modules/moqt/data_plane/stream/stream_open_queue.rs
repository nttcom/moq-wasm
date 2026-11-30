use std::{
    cmp::Reverse,
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use crate::modules::{executor::BoxFuture, extensions::mutex::lock};

/// Waiting order: the highest rank first, then the earliest arrival.
type Place = (Reverse<i32>, u64);

/// Hands a connection's stream credit to its highest-ranked waiting open.
///
/// The transport wakes every waiting open when credit returns and hands out
/// streams in poll order, so a track with many waiting groups re-opens at
/// once and takes most of the returned credit. Here one open is in flight at a time, and the stream it yields
/// goes to whichever waiter ranks highest when it arrives. The in-flight open
/// outlives the waiter that started it, so no opened stream is lost when that
/// waiter is outranked or dropped.
pub(crate) struct StreamOpenQueue<T> {
    state: Arc<Mutex<State<T>>>,
}

struct State<T> {
    waiting: BTreeMap<Place, Waker>,
    next_arrival: u64,
    in_flight: Option<BoxFuture<T>>,
}

impl<T> Default for StreamOpenQueue<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                waiting: BTreeMap::new(),
                next_arrival: 0,
                in_flight: None,
            })),
        }
    }
}

impl<T> StreamOpenQueue<T> {
    /// The next stream `open` yields once every open ranked above `rank`,
    /// and every earlier open of the same rank, has taken one. `open` starts
    /// a transport open; it is called only when none is in flight.
    pub(crate) fn open<F>(&self, rank: i32, open: F) -> RankedOpen<T, F>
    where
        F: FnMut() -> BoxFuture<T> + Unpin,
    {
        let mut state = lock(&self.state);
        let place = (Reverse(rank), state.next_arrival);
        state.next_arrival += 1;
        state.waiting.insert(place, Waker::noop().clone());
        RankedOpen {
            state: self.state.clone(),
            place,
            open,
            done: false,
        }
    }
}

pub(crate) struct RankedOpen<T, F> {
    state: Arc<Mutex<State<T>>>,
    place: Place,
    open: F,
    done: bool,
}

impl<T, F> Future for RankedOpen<T, F>
where
    F: FnMut() -> BoxFuture<T> + Unpin,
{
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        let mut state = lock(&this.state);
        state.waiting.insert(this.place, cx.waker().clone());
        if state.waiting.first_key_value().map(|(place, _)| *place) != Some(this.place) {
            return Poll::Pending;
        }
        let in_flight = state.in_flight.get_or_insert_with(&mut this.open);
        let Poll::Ready(stream) = in_flight.as_mut().poll(cx) else {
            return Poll::Pending;
        };
        state.in_flight = None;
        state.waiting.remove(&this.place);
        this.done = true;
        wake_first(&state);
        Poll::Ready(stream)
    }
}

impl<T, F> Drop for RankedOpen<T, F> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = lock(&self.state);
        let was_first =
            state.waiting.first_key_value().map(|(place, _)| *place) == Some(self.place);
        state.waiting.remove(&self.place);
        if state.waiting.is_empty() {
            // The open may own its connection, so drop it here: nothing waits
            // for a stream, and it must not keep the connection alive.
            let in_flight = state.in_flight.take();
            drop(state);
            drop(in_flight);
            return;
        }
        // The in-flight open woke only the dropped waiter.
        if was_first {
            wake_first(&state);
        }
    }
}

fn wake_first<T>(state: &State<T>) {
    if let Some((_, waker)) = state.waiting.first_key_value() {
        waker.wake_by_ref();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use proptest::prelude::*;

    use super::*;

    /// A transport that opens a stream for each unit of credit, numbering
    /// the streams it opens.
    #[derive(Clone, Default)]
    struct Credit(Arc<Mutex<(u32, u32)>>);

    impl Credit {
        fn grant(&self, credit: u32) {
            self.0.lock().unwrap().0 += credit;
        }

        fn opener(&self) -> impl FnMut() -> BoxFuture<u32> + Unpin + use<> {
            let credit = self.clone();
            move || {
                let credit = credit.clone();
                Box::pin(std::future::poll_fn(move |_| {
                    let mut state = credit.0.lock().unwrap();
                    if state.0 == 0 {
                        return Poll::Pending;
                    }
                    state.0 -= 1;
                    state.1 += 1;
                    Poll::Ready(state.1)
                }))
            }
        }
    }

    type Open = RankedOpen<u32, Box<dyn FnMut() -> BoxFuture<u32> + Unpin + Send>>;

    fn enqueue(queue: &StreamOpenQueue<u32>, credit: &Credit, rank: i32) -> Open {
        queue.open(rank, Box::new(credit.opener()) as Box<_>)
    }

    fn poll(open: &mut Open) -> Poll<u32> {
        Pin::new(open).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn freed_credit_goes_to_the_highest_rank_not_the_first_arrival() {
        // Arrange
        let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
        let mut low = enqueue(&queue, &credit, -200);
        let mut high = enqueue(&queue, &credit, -64);
        assert!(poll(&mut low).is_pending() && poll(&mut high).is_pending());
        // Act
        credit.grant(1);
        let (low_polled, high_polled) = (poll(&mut low), poll(&mut high));
        // Assert
        assert!(low_polled.is_pending());
        assert_eq!(high_polled, Poll::Ready(1));
    }

    #[test]
    fn equal_ranks_open_in_arrival_order() {
        // Arrange
        let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
        let mut first = enqueue(&queue, &credit, 0);
        let mut second = enqueue(&queue, &credit, 0);
        credit.grant(1);
        // Act
        let (second_polled, first_polled) = (poll(&mut second), poll(&mut first));
        // Assert
        assert!(second_polled.is_pending());
        assert_eq!(first_polled, Poll::Ready(1));
    }

    #[test]
    fn a_dropped_waiter_leaves_its_open_to_the_next() {
        // Arrange
        let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
        let mut first = enqueue(&queue, &credit, 0);
        let mut second = enqueue(&queue, &credit, 0);
        assert!(poll(&mut first).is_pending());
        // Act
        drop(first);
        credit.grant(1);
        // Assert
        assert_eq!(poll(&mut second), Poll::Ready(1));
    }

    #[derive(Debug, Clone)]
    enum Step {
        Enqueue(i32),
        Grant(u32),
        Drop(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            // Few ranks, so ties are common; the extremes are real ranks.
            prop_oneof![Just(i32::MIN), Just(i32::MAX), -3..=3i32].prop_map(Step::Enqueue),
            (0..=3u32).prop_map(Step::Grant),
            any::<usize>().prop_map(Step::Drop),
        ]
    }

    proptest! {
        /// Model: each opened stream goes to the highest-ranked waiter that
        /// was waiting, the earliest of equal ranks; and credit never sits
        /// unused while a waiter waits.
        #[test]
        fn every_stream_goes_to_the_first_waiter_in_rank_order(
            steps in prop::collection::vec(step(), 0..60),
            poll_order in prop::collection::vec(any::<usize>(), 60),
        ) {
            let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
            // (rank, arrival, open)
            let mut waiting: Vec<(i32, usize, Open)> = Vec::new();
            for (arrival, step) in steps.into_iter().enumerate() {
                match step {
                    Step::Enqueue(rank) => waiting.push((rank, arrival, enqueue(&queue, &credit, rank))),
                    Step::Grant(units) => credit.grant(units),
                    Step::Drop(index) if !waiting.is_empty() => {
                        waiting.remove(index % waiting.len());
                    }
                    Step::Drop(_) => {}
                }
                // Poll in a scrambled order until nothing moves.
                loop {
                    let mut opened = None;
                    for offset in 0..waiting.len() {
                        let index = (poll_order[arrival % poll_order.len()] + offset) % waiting.len();
                        if poll(&mut waiting[index].2).is_ready() {
                            opened = Some(index);
                            break;
                        }
                    }
                    let Some(index) = opened else { break };
                    let expected = waiting
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, (rank, arrival, _))| (Reverse(*rank), *arrival))
                        .map(|(index, _)| index);
                    prop_assert_eq!(Some(index), expected);
                    waiting.remove(index);
                }
                let unused = credit.0.lock().unwrap().0;
                prop_assert!(waiting.is_empty() || unused == 0);
            }
        }
    }
}

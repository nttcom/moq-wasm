use std::{
    cmp::Reverse,
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use tokio::sync::watch;

use crate::modules::executor::BoxFuture;

type Place = (Reverse<i32>, u64);

pub(crate) struct StreamOpenQueue<T> {
    state: Arc<Mutex<State<T>>>,
}

struct State<T> {
    waiting: BTreeMap<Place, Waker>,
    next_arrival: u64,
    in_flight: Option<BoxFuture<T>>,
    /// Whether the transport keeps the in-flight open waiting, which it does
    /// only while the peer grants no stream, or, over WebTransport, while flow
    /// control holds back the stream's header.
    out_of_credit: watch::Sender<bool>,
}

impl<T> Default for StreamOpenQueue<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                waiting: BTreeMap::new(),
                next_arrival: 0,
                in_flight: None,
                out_of_credit: watch::Sender::new(false),
            })),
        }
    }
}

impl<T> StreamOpenQueue<T> {
    /// `true` while an open waits for the peer to grant a stream, not only for
    /// the opens ahead of it.
    pub(crate) fn out_of_credit(&self) -> watch::Receiver<bool> {
        let state = self.state.lock().expect("stream open queue poisoned");
        state.out_of_credit.subscribe()
    }

    pub(crate) fn open<F>(&self, rank: i32, open: F) -> RankedOpen<T, F>
    where
        F: FnMut() -> BoxFuture<T> + Unpin,
    {
        let mut state = self.state.lock().expect("stream open queue poisoned");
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
        let mut state = this.state.lock().expect("stream open queue poisoned");
        state.waiting.insert(this.place, cx.waker().clone());
        if state.waiting.first_key_value().map(|(place, _)| *place) != Some(this.place) {
            return Poll::Pending;
        }
        let in_flight = state.in_flight.get_or_insert_with(&mut this.open);
        let Poll::Ready(stream) = in_flight.as_mut().poll(cx) else {
            set_out_of_credit(&state, true);
            return Poll::Pending;
        };
        state.in_flight = None;
        set_out_of_credit(&state, false);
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
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let was_first =
            state.waiting.first_key_value().map(|(place, _)| *place) == Some(self.place);
        state.waiting.remove(&self.place);
        if state.waiting.is_empty() {
            let in_flight = state.in_flight.take();
            set_out_of_credit(&state, false);
            drop(state);
            drop(in_flight);
            return;
        }
        if was_first {
            wake_first(&state);
        }
    }
}

fn set_out_of_credit<T>(state: &State<T>, out_of_credit: bool) {
    state
        .out_of_credit
        .send_if_modified(|current| std::mem::replace(current, out_of_credit) != out_of_credit);
}

fn wake_first<T>(state: &State<T>) {
    if let Some((_, waker)) = state.waiting.first_key_value() {
        waker.wake_by_ref();
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use proptest::prelude::*;

    use super::*;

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
    fn credit_is_lacking_only_while_the_first_waiter_waits_for_it() {
        // Arrange
        let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
        let out_of_credit = queue.out_of_credit();
        credit.grant(2);
        let mut first = enqueue(&queue, &credit, 0);
        let mut second = enqueue(&queue, &credit, 0);

        // Act: `second` waits behind `first` while there is credit, then none
        // is left for the third
        let behind = (poll(&mut second), *out_of_credit.borrow());
        let opened = (poll(&mut first), poll(&mut second), *out_of_credit.borrow());
        let mut third = enqueue(&queue, &credit, 0);
        let waiting = (poll(&mut third), *out_of_credit.borrow());
        drop(third);

        // Assert
        assert_eq!(behind, (Poll::Pending, false));
        assert_eq!(opened, (Poll::Ready(1), Poll::Ready(2), false));
        assert_eq!(waiting, (Poll::Pending, true));
        assert!(!*out_of_credit.borrow());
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
            prop_oneof![Just(i32::MIN), Just(i32::MAX), -3..=3i32].prop_map(Step::Enqueue),
            (0..=3u32).prop_map(Step::Grant),
            any::<usize>().prop_map(Step::Drop),
        ]
    }

    proptest! {
        #[test]
        fn every_stream_goes_to_the_first_waiter_in_rank_order(
            steps in prop::collection::vec(step(), 0..60),
            poll_order in prop::collection::vec(any::<usize>(), 60),
        ) {
            let (queue, credit) = (StreamOpenQueue::default(), Credit::default());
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

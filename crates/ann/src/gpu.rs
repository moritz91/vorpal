//! The GPU worker: how concurrent callers share one device.
//!
//! Two kinds of device work serve a search: the query's embedding (the CUDA encoder) and
//! the exact row scan (cuVS). Run per caller and side by side, they slow each other: many
//! small kernels from both interleave on the device, and an encoder forward measured
//! 2.3 ms alone took 8.9 ms beside a continuous search loop. Two rules fix that:
//!
//! - **Combining.** Each kind queues its callers' requests in a [`Combiner`]; whoever gets
//!   the device next answers every queued request of that kind in one batch: one forward
//!   for sixteen queries instead of sixteen, one scan for sixteen queries instead of
//!   sixteen. No thread is spawned: the callers themselves take turns as the worker.
//! - **Turns.** A batch holds the device [`turn`] while it runs, so the encoder's and
//!   cuVS's batches follow one another instead of interleaving.

use std::sync::{Arc, Mutex, MutexGuard};

/// The device turn: held for the length of one device batch (an encoder forward, a cuVS
/// search). Process-wide, for device 0, the only device either user opens.
pub fn turn() -> MutexGuard<'static, ()> {
  static TURN: Mutex<()> = Mutex::new(());
  TURN.lock().unwrap_or_else(|p| p.into_inner())
}

/// One caller's request and, once some batch has run it, its answer.
struct Slot<Q, A> {
  request: Mutex<Option<Q>>,
  answer: Mutex<Option<A>>,
}

/// Concurrent callers' requests answered in batches over a shared state `S` (the
/// device-side resources a batch uses).
pub struct Combiner<S, Q, A> {
  state: Mutex<S>,
  queue: Mutex<Vec<Arc<Slot<Q, A>>>>,
  max_batch: usize,
}

impl<S, Q, A> Combiner<S, Q, A> {
  pub fn new(state: S, max_batch: usize) -> Self {
    Combiner { state: Mutex::new(state), queue: Mutex::new(Vec::new()), max_batch: max_batch.max(1) }
  }

  /// The answer to `request`. Queues it, then either finds it answered by another
  /// caller's batch or takes the state and runs a batch itself: up to `max_batch` queued
  /// requests, oldest first, through `run`, which returns one answer per request in their
  /// order. Every caller passes the same `run`.
  pub fn call(&self, request: Q, run: impl Fn(&mut S, Vec<Q>) -> Vec<A>) -> A {
    let slot = Arc::new(Slot { request: Mutex::new(Some(request)), answer: Mutex::new(None) });
    lock(&self.queue).push(slot.clone());
    loop {
      if let Some(answer) = lock(&slot.answer).take() {
        return answer;
      }
      let mut state = lock(&self.state);
      // A caller that held the state before may have answered this request.
      if let Some(answer) = lock(&slot.answer).take() {
        return answer;
      }
      let batch: Vec<Arc<Slot<Q, A>>> = {
        let mut queue = lock(&self.queue);
        let cut = queue.len().min(self.max_batch);
        queue.drain(..cut).collect()
      };
      if batch.is_empty() {
        continue;
      }
      let requests: Vec<Q> = batch.iter().filter_map(|slot| lock(&slot.request).take()).collect();
      let answers = run(&mut state, requests);
      debug_assert_eq!(answers.len(), batch.len(), "one answer per request");
      for (slot, answer) in batch.iter().zip(answers) {
        *lock(&slot.answer) = Some(answer);
      }
    }
  }

  /// The state, for a caller with exclusive access (a drop).
  pub fn state_mut(&mut self) -> &mut S {
    self.state.get_mut().unwrap_or_else(|p| p.into_inner())
  }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_caller_gets_its_own_answer_and_batches_form() {
    let combiner = Arc::new(Combiner::new(Vec::<usize>::new(), 8));
    let threads: Vec<_> = (0..32usize)
      .map(|i| {
        let combiner = combiner.clone();
        std::thread::spawn(move || {
          combiner.call(i, |sizes, batch| {
            sizes.push(batch.len());
            std::thread::sleep(std::time::Duration::from_millis(2));
            batch.into_iter().map(|q| q * 10).collect()
          })
        })
      })
      .collect();
    for (i, t) in threads.into_iter().enumerate() {
      assert_eq!(t.join().unwrap(), i * 10);
    }
    let mut combiner = Arc::try_unwrap(combiner).ok().unwrap();
    let sizes = combiner.state_mut();
    assert_eq!(sizes.iter().sum::<usize>(), 32);
    assert!(sizes.iter().all(|&n| (1..=8).contains(&n)));
    assert!(sizes.len() < 32, "some calls were combined: {sizes:?}");
  }
}

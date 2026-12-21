//! Fair, bounded slot allocation for concurrent LLM work.
//!
//! A `SlotGate` hands out up to `capacity` leases at once, each carrying a
//! distinct slot index in `0..capacity`. Callers that find every slot busy
//! queue in arrival order (FIFO tickets) and wake as soon as ANY slot is
//! released — never parked on one particular slot. A lease returns its slot
//! when dropped (including on panic unwind).
//!
//! Used by:
//! - the codex app-server pool (`codex::with_app_server`): the index selects
//!   which pooled app-server process serves the turn;
//! - native per-line analysis (`native_mcp_analysis`): the gate bounds how
//!   many line calls are in flight at once (`line_analysis_concurrency`).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

#[derive(Debug)]
struct GateState {
    /// Free slot indices, used as a stack: slot 0 first, then the most
    /// recently released slot, so a lightly loaded pool keeps reusing its
    /// already-spawned (warm) slots.
    free: Vec<usize>,
    /// Tickets of the callers waiting for a slot, in arrival order.
    queue: VecDeque<u64>,
    next_ticket: u64,
}

#[derive(Debug)]
pub struct SlotGate {
    state: Mutex<GateState>,
    released: Condvar,
}

/// A held slot. The slot returns to the gate when the lease is dropped.
#[derive(Debug)]
pub struct SlotLease<'a> {
    gate: &'a SlotGate,
    index: usize,
}

impl SlotLease<'_> {
    pub fn index(&self) -> usize {
        self.index
    }
}

impl Drop for SlotLease<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        state.free.push(self.index);
        drop(state);
        // Every waiter re-checks whether it is now first in line; only the
        // head of the queue takes the slot (FIFO), the others sleep again.
        self.gate.released.notify_all();
    }
}

impl SlotGate {
    /// A gate with `capacity` slots (at least one).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            state: Mutex::new(GateState {
                free: (0..capacity).rev().collect(),
                queue: VecDeque::new(),
                next_ticket: 0,
            }),
            released: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        // A panic while holding the state lock cannot leave it inconsistent
        // (every mutation is a single push/pop), so poisoning is ignored.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take a free slot, waiting (FIFO) for the first one released when all
    /// are busy.
    pub fn acquire(&self) -> SlotLease<'_> {
        let mut state = self.lock();
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        state.queue.push_back(ticket);
        loop {
            if state.queue.front() == Some(&ticket) {
                if let Some(index) = state.free.pop() {
                    state.queue.pop_front();
                    drop(state);
                    // The next waiter may be able to take another free slot.
                    self.released.notify_all();
                    return SlotLease { gate: self, index };
                }
            }
            state = self.released.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// Run `jobs` closures of `work` each on their own thread through a gate
    /// of `slots`; returns (max concurrency observed, wall time, the indices
    /// each job ran on).
    fn run_jobs(slots: usize, jobs: usize, work: Duration) -> (usize, Duration, Vec<usize>) {
        let gate = Arc::new(SlotGate::new(slots));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let handles: Vec<_> = (0..jobs)
            .map(|_| {
                let (gate, in_flight, peak) = (gate.clone(), in_flight.clone(), peak.clone());
                std::thread::spawn(move || {
                    let lease = gate.acquire();
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(work);
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    lease.index()
                })
            })
            .collect();
        let indices = handles.into_iter().map(|h| h.join().unwrap()).collect();
        (peak.load(Ordering::SeqCst), started.elapsed(), indices)
    }

    #[test]
    fn waiters_run_in_waves_on_every_slot_not_serialised_on_one() {
        // 12 jobs, 4 slots, 150 ms each: 3 waves ≈ 450 ms. The former
        // "all busy → block on slot 0" policy serialised every job past the
        // first wave onto slot 0: 150 + 8 × 150 = 1350 ms.
        let (peak, elapsed, indices) = run_jobs(4, 12, Duration::from_millis(150));
        assert_eq!(peak, 4, "all slots used, never more");
        assert!(elapsed < Duration::from_millis(900), "ran in ~3 waves, took {elapsed:?}");
        assert!(elapsed >= Duration::from_millis(440), "bounded by the slot count, took {elapsed:?}");
        for slot in 0..4 {
            assert!(indices.contains(&slot), "slot {slot} served work: {indices:?}");
        }
        assert!(indices.iter().all(|i| *i < 4));
    }

    #[test]
    fn a_single_slot_serialises() {
        let (peak, elapsed, indices) = run_jobs(1, 3, Duration::from_millis(40));
        assert_eq!(peak, 1);
        assert!(elapsed >= Duration::from_millis(120));
        assert!(indices.iter().all(|i| *i == 0));
    }

    #[test]
    fn zero_capacity_is_one_slot() {
        let gate = SlotGate::new(0);
        assert_eq!(gate.lock().free, vec![0]);
        assert_eq!(gate.acquire().index(), 0);
    }

    #[test]
    fn waiters_are_served_in_arrival_order() {
        let gate = Arc::new(SlotGate::new(1));
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = gate.acquire();
        let mut handles = Vec::new();
        for n in 0..5 {
            let (waiter_gate, waiter_order) = (gate.clone(), order.clone());
            handles.push(std::thread::spawn(move || {
                let _lease = waiter_gate.acquire();
                waiter_order.lock().unwrap().push(n);
            }));
            // Let waiter `n` take its ticket before `n + 1` arrives.
            while gate.lock().queue.len() < n + 1 {
                std::thread::yield_now();
            }
        }
        drop(held);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_panicking_holder_returns_its_slot() {
        let gate = Arc::new(SlotGate::new(1));
        let g = gate.clone();
        let _ = std::thread::spawn(move || {
            let _lease = g.acquire();
            panic!("worker died");
        })
        .join();
        assert_eq!(gate.acquire().index(), 0, "slot released on unwind");
    }

    #[test]
    fn a_released_warm_slot_is_reused_first() {
        let gate = SlotGate::new(3);
        let a = gate.acquire();
        assert_eq!(a.index(), 0);
        drop(a);
        assert_eq!(gate.acquire().index(), 0, "warm slot 0 reused, slots 1-2 stay unspawned");
    }
}

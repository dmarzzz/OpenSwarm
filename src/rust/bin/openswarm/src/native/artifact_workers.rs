//! Bounded, ordered artifact checks for the native CLI's existing verification passes.

use std::{
    panic::resume_unwind,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

const WORKERS: usize = 4;

/// Run each check once with at most four active checks, retaining input order in the result.
///
/// The caller is one worker. Other workers claim the next index when free: fixed batches or
/// strides can serialize the two large guest images. Every started worker is joined before
/// returning, including after a worker panic. A failed thread creation only reduces parallelism;
/// the caller still drains the same queue. Callers inspect results in order, so a later fast
/// refusal cannot replace the first artifact error from the original serial pass.
pub(super) fn ordered<T: Sync, R: Send>(items: &[T], check: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut results = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else { break };
            results.push((index, check(item)));
        }
        results
    };
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 1..WORKERS.min(items.len()) {
            match thread::Builder::new().spawn_scoped(scope, work) {
                Ok(handle) => handles.push(handle),
                // No integrity check depends on having spare OS threads.
                Err(_) => break,
            }
        }
        let mut results = work();
        let mut panic = None;
        for handle in handles {
            match handle.join() {
                Ok(done) => results.extend(done),
                Err(error) if panic.is_none() => panic = Some(error),
                Err(_) => {}
            }
        }
        if let Some(error) = panic {
            resume_unwind(error);
        }
        let mut ordered: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
        for (index, result) in results {
            ordered[index] = Some(result);
        }
        ordered.into_iter().map(|result| result.expect("every artifact check completed")).collect()
    })
}

#[cfg(test)]
mod tests {
    use std::{
        panic::catch_unwind,
        sync::{mpsc, Condvar, Mutex},
        time::{Duration, Instant},
    };

    use super::*;

    struct Gate(Mutex<bool>, Condvar);

    impl Gate {
        fn wait(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut released = self.0.lock().unwrap();
            while !*released {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "worker gate timed out");
                released = self.1.wait_timeout(released, remaining).unwrap().0;
            }
        }

        fn release(&self) {
            *self.0.lock().unwrap() = true;
            self.1.notify_all();
        }
    }

    #[test]
    fn slow_early_checks_do_not_block_later_work_or_reorder_errors() {
        let items: Vec<_> = (0..20).collect();
        let gate = Gate(Mutex::new(false), Condvar::new());
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let completed = AtomicUsize::new(0);
        let (sent, received) = mpsc::channel();
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                ordered(&items, |&index| {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    sent.send(index).unwrap();
                    if index < 3 {
                        gate.wait();
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                    if index == 0 || index == 9 {
                        Err(index)
                    } else {
                        Ok(index)
                    }
                })
            });
            // Three blocked early files leave one worker free to reach the later large file.
            // Bounded receive and bounded worker waits also terminate a scheduling regression.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(9) => break,
                    Ok(_) => {}
                    Err(error) => {
                        gate.release();
                        panic!("later artifact was not scheduled: {error}");
                    }
                }
            }
            gate.release();
            let results = handle.join().unwrap();
            assert_eq!(results.len(), items.len());
            for (index, result) in results.iter().enumerate() {
                assert_eq!(result.as_ref().copied().unwrap_or_else(|e| *e), index);
            }
            assert_eq!(results.into_iter().collect::<Result<Vec<_>, _>>(), Err(0));
        });
        assert_eq!(peak.load(Ordering::SeqCst), WORKERS);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(completed.load(Ordering::SeqCst), items.len());
    }

    #[test]
    fn empty_and_single_checks_need_no_other_worker() {
        assert!(ordered::<u8, u8>(&[], |_| panic!("empty")).is_empty());
        let caller = thread::current().id();
        assert_eq!(ordered(&[7], |&n| (n, thread::current().id())), [(7, caller)]);
    }

    #[test]
    fn a_panicking_check_cannot_return_before_another_worker_finishes() {
        let panic_gate = Gate(Mutex::new(false), Condvar::new());
        let finish_gate = Gate(Mutex::new(false), Condvar::new());
        let active = AtomicUsize::new(0);
        let (started, observed) = mpsc::channel();
        let (panicking, at_panic) = mpsc::channel();
        let (returned, result) = mpsc::channel();
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let outcome = catch_unwind(|| {
                    ordered(&[0, 1], |&index| {
                        if index == 0 {
                            panic_gate.wait();
                            panicking.send(()).unwrap();
                            panic!("deliberate artifact failure");
                        }
                        active.fetch_add(1, Ordering::SeqCst);
                        started.send(()).unwrap();
                        finish_gate.wait();
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                });
                returned.send(outcome.is_err()).unwrap();
            });
            observed.recv_timeout(Duration::from_secs(5)).unwrap();
            panic_gate.release();
            at_panic.recv_timeout(Duration::from_secs(5)).unwrap();
            // The other check still owns work; unwind must join it before leaving the scope.
            assert!(matches!(
                result.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(active.load(Ordering::SeqCst), 1);
            finish_gate.release();
            assert!(result.recv_timeout(Duration::from_secs(5)).unwrap());
            handle.join().unwrap();
        });
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}

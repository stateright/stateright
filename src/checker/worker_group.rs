//! Manages the lifetime of the worker threads for a single model check.
//!
//! Each checker starts its workers through a [`WorkerGroup`]. The calling
//! thread can report progress while the workers explore the model.
//!
//! Scoped threads can borrow the model and cannot outlive the check.
//!
//! - If one worker panics, another may keep searching indefinitely.
//!   The panicking worker requests shutdown as soon as it starts
//!   unwinding, since the caller may already be joining another worker.
//! - Automatic joins replace the original panic with a generic one.
//!   We join every worker explicitly, then propagate the original panic
//!   to the caller.
//!
//! If the caller panics during startup or progress reporting, we stop
//! and join the workers while preserving the caller's panic.

use crate::ProgressWaker;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread::{self, Scope, ScopedJoinHandle};
use std::time::Duration;

pub(super) struct WorkerGroup<'s, 'env> {
    scope: &'s Scope<'s, 'env>,
    stop: &'env AtomicBool,
    completion: Option<Arc<Completion>>,
    handles: Vec<ScopedJoinHandle<'s, ()>>,
}

// Only workers retain this guard once startup ends. The last one wakes
// the caller even if a reporter keeps its own wake handle indefinitely.
struct Completion {
    finished: Arc<AtomicBool>,
    waker: ProgressWaker,
}

impl Drop for Completion {
    fn drop(&mut self) {
        // A pending wake can absorb this one, so publish completion first.
        self.finished.store(true, Ordering::Release);
        self.waker.wake();
    }
}

struct StopOnPanic<'a>(&'a AtomicBool);
impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

impl<'s> WorkerGroup<'s, '_> {
    pub(super) fn spawn(&mut self, name: String, work: impl FnOnce() + Send + 's) {
        let stop = self.stop;
        let completion = self.completion.clone();
        self.handles.push(
            thread::Builder::new()
                .name(name)
                .spawn_scoped(self.scope, move || {
                    let _completion = completion;
                    let _guard = StopOnPanic(stop);
                    work();
                })
                .expect("Failed to spawn a checker thread"),
        );
    }
}

impl WorkerGroup<'_, '_> {
    fn join(&mut self) {
        let mut failure = None;
        for handle in self.handles.drain(..) {
            if let Err(payload) = handle.join() {
                if failure.is_none() && !thread::panicking() {
                    failure = Some(payload);
                } else {
                    // A secondary panic payload may itself panic on drop.
                    std::mem::forget(payload);
                }
            }
        }
        if let Some(payload) = failure {
            std::panic::resume_unwind(payload);
        }
    }
}

impl Drop for WorkerGroup<'_, '_> {
    fn drop(&mut self) {
        if thread::panicking() {
            // Stop before joining if startup or the reporter unwinds.
            self.stop.store(true, Ordering::Relaxed);
            self.join();
        }
    }
}

pub(super) fn run<'env, R>(
    stop: &'env AtomicBool,
    start: impl for<'s> FnOnce(&mut WorkerGroup<'s, 'env>) -> R,
    mut observe: impl FnMut(&R, Option<ProgressWaker>) -> ControlFlow<(), Option<Duration>>,
) -> R {
    let finished = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let (sender, updates) = sync_channel(1);
        let waker = ProgressWaker(sender);
        let completion = Arc::new(Completion {
            finished: Arc::clone(&finished),
            waker: waker.clone(),
        });
        let mut first = Some(waker);
        let mut group = WorkerGroup {
            scope,
            stop,
            completion: Some(completion),
            handles: Vec::new(),
        };
        let run = start(&mut group);
        group.completion = None;
        while !finished.load(Ordering::Acquire) {
            let ControlFlow::Continue(interval) = observe(&run, first.take()) else {
                break;
            };
            if let Some(interval) = interval {
                let _ = updates.recv_timeout(interval);
            } else {
                let _ = updates.recv();
            }
        }
        group.join();
        run
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, panic_any};
    use std::sync::Barrier;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    #[test]
    fn panic_stops_a_sibling_before_the_caller_recovers() {
        let stop = AtomicBool::new(false);
        let exited = AtomicBool::new(false);
        let ready = Barrier::new(2);
        let result = catch_unwind(|| {
            run(
                &stop,
                |group| {
                    group.spawn("busy".into(), || {
                        ready.wait();
                        while !stop.load(Ordering::Relaxed) {
                            thread::yield_now();
                        }
                        exited.store(true, Ordering::Relaxed);
                    });
                    group.spawn("failure".into(), || {
                        ready.wait();
                        panic_any(42_u32)
                    });
                },
                |_, _| ControlFlow::Break(()),
            )
        });
        assert_eq!(result.unwrap_err().downcast_ref::<u32>(), Some(&42));
        assert!(exited.load(Ordering::Relaxed));
    }

    #[test]
    fn simultaneous_panics_propagate_one_original_payload() {
        let stop = AtomicBool::new(false);
        let ready = Barrier::new(2);
        let result = catch_unwind(|| {
            run(
                &stop,
                |group| {
                    for id in 0..2 {
                        let ready = &ready;
                        group.spawn(format!("worker-{id}"), move || {
                            ready.wait();
                            panic_any(id)
                        });
                    }
                },
                |_, _| ControlFlow::Break(()),
            )
        });
        assert!(matches!(
            result.unwrap_err().downcast_ref::<i32>(),
            Some(0 | 1)
        ));
    }

    #[test]
    fn caller_panic_survives_a_worker_panic_during_cleanup() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("secondary payload must not be dropped while unwinding");
            }
        }
        let stop = AtomicBool::new(false);
        let result = catch_unwind(|| {
            run(
                &stop,
                |group| {
                    group.spawn("worker".into(), || {
                        while !stop.load(Ordering::Relaxed) {
                            thread::yield_now();
                        }
                        panic_any(PanicOnDrop);
                    });
                },
                |_, _| panic!("reporter failed"),
            )
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"reporter failed")
        );
    }

    #[test]
    fn startup_failure_joins_already_started_threads() {
        let stop = AtomicBool::new(false);
        let exited = AtomicBool::new(false);
        let result = catch_unwind(|| {
            run(
                &stop,
                |group| {
                    group.spawn("started".into(), || {
                        while !stop.load(Ordering::Relaxed) {
                            thread::yield_now();
                        }
                        exited.store(true, Ordering::Relaxed);
                    });
                    panic!("startup failed")
                },
                |_: &(), _| ControlFlow::Break(()),
            )
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"startup failed")
        );
        assert!(exited.load(Ordering::Relaxed));
    }

    #[test]
    fn pending_wake_requests_are_coalesced() {
        let stop = AtomicBool::new(false);
        let (release, wait) = channel();
        let mut updates = 0;
        run(
            &stop,
            |group| {
                group.spawn("worker".into(), move || {
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            },
            |_, handle| {
                updates += 1;
                if let Some(waker) = handle {
                    for _ in 0..100 {
                        waker.wake();
                    }
                } else {
                    release.send(()).unwrap();
                }
                ControlFlow::Continue(None)
            },
        );
        assert_eq!(updates, 2); // The initial update and one for all 100 requests.
    }

    #[test]
    fn retaining_a_waker_does_not_prevent_completion() {
        let (finished, completion) = channel();
        thread::spawn(move || {
            let stop = AtomicBool::new(false);
            let (release, wait) = channel();
            let mut retained = None;
            run(
                &stop,
                |group| {
                    group.spawn("worker".into(), move || {
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    });
                },
                |_, handle| {
                    retained = handle;
                    release.send(()).unwrap();
                    ControlFlow::Continue(None)
                },
            );
            finished.send(retained.unwrap()).unwrap();
        });
        let waker = completion
            .recv_timeout(Duration::from_secs(5))
            .expect("worker group did not finish while the reporter held a waker");
        waker.wake();
    }

    #[test]
    fn worker_completion_is_recorded_even_if_the_wake_channel_is_full() {
        let finished = Arc::new(AtomicBool::new(false));
        let (sender, updates) = sync_channel(1);
        let waker = ProgressWaker(sender);
        let completion = Completion {
            finished: Arc::clone(&finished),
            waker: waker.clone(),
        };
        waker.wake();
        drop(completion);
        updates.try_recv().unwrap();
        assert!(finished.load(Ordering::Acquire));
        assert!(updates.try_recv().is_err());
    }

    #[test]
    fn last_worker_wakes_reporter_without_waiting_for_next_tick() {
        let stop = AtomicBool::new(false);
        let ready = Barrier::new(2);
        let start = Instant::now();
        run(
            &stop,
            |group| {
                group.spawn("worker".into(), || {
                    ready.wait();
                })
            },
            |_, _| {
                ready.wait();
                ControlFlow::Continue(Some(Duration::from_secs(30)))
            },
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!stop.load(Ordering::Relaxed));
    }
}

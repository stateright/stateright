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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::{self, Scope, ScopedJoinHandle};
use std::time::Duration;

pub(super) struct WorkerGroup<'s, 'env> {
    scope: &'s Scope<'s, 'env>,
    stop: &'env AtomicBool,
    completion: Option<Sender<()>>,
    handles: Vec<ScopedJoinHandle<'s, ()>>,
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
    mut observe: impl FnMut(&R) -> Option<Duration>,
) -> R {
    thread::scope(|scope| {
        let (completion, finished) = channel();
        let mut group = WorkerGroup {
            scope,
            stop,
            completion: Some(completion),
            handles: Vec::new(),
        };
        let run = start(&mut group);
        // No messages are sent. The last worker drops its sender and wakes
        // the reporter immediately, even if its next update is hours away.
        group.completion = None;
        let mut delay = Duration::ZERO;
        while let Err(RecvTimeoutError::Timeout) = finished.recv_timeout(delay) {
            let Some(interval) = observe(&run) else { break };
            delay = interval;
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
                |_| None,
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
                |_| None,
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
                |_| panic!("reporter failed"),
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
                |_: &()| None,
            )
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"startup failed")
        );
        assert!(exited.load(Ordering::Relaxed));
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
            |_| {
                ready.wait();
                Some(Duration::from_secs(30))
            },
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!stop.load(Ordering::Relaxed));
    }
}

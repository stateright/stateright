//! Monitor the progress of a model check and report its results.
//!
//! A check might take milliseconds or run for days. A progress reporter
//! lets you observe a search as it runs and optionally stop it early.
//!
//! - Use [`WriteReporter`] to print progress and results.
//! - Pass a closure to inspect progress periodically.
//! - Implement [`ProgressReporter`] to choose the reporting interval or
//!   handle both progress and completion.
//!
//! Reporters run on the calling thread, so they can borrow local data
//! without synchronization.
//!
//! # Examples
//!
//! [`WriteReporter`] prints periodic progress and the final result, even for
//! checks that finish before the first progress update.
//!
//! ```
//! # use stateright::{DfsChecker, Specification, report::WriteReporter};
//! # let model = ();
//! DfsChecker::parallel().check_with_reporter(
//!     &model,
//!     &Specification::new(&[]),
//!     WriteReporter::stdout(),
//! );
//! ```
//!
//! This closure requests cancellation when it sees a discovery. Closures
//! receive only progress updates, so use the returned [`Report`] for final counts.
//!
//! ```
//! # use stateright::*;
//! # let model = ();
//! use std::ops::ControlFlow;
//!
//! let report = DfsChecker::parallel().check_with_reporter(
//!     &model,
//!     &Specification::new(&[Property::sometimes("goal", &|_| true)]),
//!     |p: &Progress<'_, _>| {
//!         if p.discoveries().is_empty() {
//!             ControlFlow::Continue(())
//!         } else {
//!             ControlFlow::Break(())
//!         }
//!     },
//! );
//! println!("Explored {} states", report.state_count());
//! ```

use crate::{Model, Progress, Report};
use std::{fmt::Debug, hash::Hash, io::Write, ops::ControlFlow, time::Duration};

/// Receives progress snapshots on the calling thread. Return
/// [`ControlFlow::Break`] to request cooperative cancellation. Workers
/// finish any in-flight model callbacks before the check returns.
pub trait ProgressReporter<M: Model> {
    /// Inspect a snapshot while workers may continue checking.
    fn progress(&mut self, snapshot: &Progress<'_, M>) -> ControlFlow<()>;
    /// Called once after all workers join, including
    /// after cancellation or a check with no progress updates.
    fn finish(&mut self, _report: &Report<'_, M>) {}

    /// Wait one second between updates by default. The first can arrive immediately.
    fn interval(&self) -> Duration {
        Duration::from_secs(1)
    }
}
impl<M: Model, F: FnMut(&Progress<'_, M>) -> ControlFlow<()>> ProgressReporter<M> for F {
    fn progress(&mut self, snapshot: &Progress<'_, M>) -> ControlFlow<()> {
        self(snapshot)
    }
}

// Callers can borrow a reporter for the duration of a check.
// A blanket implementation for &mut R would overlap with the
// implementation for mutable closures.
impl<M: Model> ProgressReporter<M> for &mut (dyn ProgressReporter<M> + '_) {
    fn progress(&mut self, snapshot: &Progress<'_, M>) -> ControlFlow<()> {
        (**self).progress(snapshot)
    }

    fn finish(&mut self, report: &Report<'_, M>) {
        (**self).finish(report)
    }

    fn interval(&self) -> Duration {
        (**self).interval()
    }
}

/// Writes periodic counts followed by final statistics and discovery paths.
pub struct WriteReporter<W> {
    writer: W,
}
impl WriteReporter<std::io::Stdout> {
    /// Print progress and results to standard output.
    pub fn stdout() -> Self {
        Self::new(std::io::stdout())
    }
}

impl<W: Write> WriteReporter<W> {
    /// Write to this stream.
    pub fn new(writer: W) -> Self {
        Self { writer }
    }
}
impl<M: Model, W: Write> ProgressReporter<M> for WriteReporter<W>
where
    M::State: Debug + Hash + PartialEq,
    M::Action: Debug + PartialEq,
{
    fn progress(&mut self, r: &Progress<'_, M>) -> ControlFlow<()> {
        let count = r.state_count();
        let unique = r.unique_state_count();
        let depth = r.max_depth();
        let _ = writeln!(
            self.writer,
            "Checking. states={count}, unique={unique}, depth={depth}"
        );
        ControlFlow::Continue(())
    }

    fn finish(&mut self, r: &Report<'_, M>) {
        let count = r.state_count();
        let unique = r.unique_state_count();
        let depth = r.max_depth();
        let status = if r.was_cancelled() {
            "Cancelled"
        } else {
            "Done"
        };
        let _ = writeln!(
            self.writer,
            "{status}. states={count}, unique={unique}, depth={depth}, sec={}",
            r.duration().as_secs()
        );
        for p in r.specification().properties {
            if let Some(path) = r.discoveries().get(p.name) {
                let _ = write!(
                    self.writer,
                    "Discovered \"{}\" {} {}",
                    p.name,
                    r.discovery_classification(p.name),
                    path
                );
                let _ = writeln!(self.writer, "Action index path: {}", path.encode(r.model()));
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_util::Chain;
    use crate::{BfsChecker, DfsChecker, Path, Simulator, Specification, UniformChooser};
    use std::panic::{catch_unwind, panic_any};
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn progress_closure_is_not_called_again_after_cancellation() {
        let model = Chain { limit: &usize::MAX };
        let caller = thread::current().id();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut stop = |progress: &Progress<'_, Chain<'static>>| {
            assert_eq!(thread::current().id(), caller);
            assert!(std::ptr::eq(progress.model(), &model));
            calls.set(calls.get() + 1);
            ControlFlow::Break(())
        };
        let report = DfsChecker::default().threads(2).check_with_reporter(
            &model,
            &Specification::new(&[]),
            &mut stop,
        );
        assert!(report.was_cancelled());
        assert_eq!(calls.get(), 1);
        assert!(catch_unwind(std::panic::AssertUnwindSafe(|| report.assert_properties())).is_err());
        let report = Simulator::default().check_with_reporter(
            &model,
            &Specification::new(&[]),
            42,
            UniformChooser,
            &mut stop,
        );
        assert!(report.was_cancelled());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn reporter_panic_stops_workers_and_preserves_panic_payload() {
        let model = Chain { limit: &usize::MAX };
        let ready = Arc::new(Barrier::new(2));
        let result = catch_unwind(|| {
            let worker = Arc::clone(&ready);
            BfsChecker::default()
                .threads(4)
                .visitor(move |path: Path<usize, ()>| {
                    if *path.last_state() == 0 {
                        worker.wait();
                    }
                })
                .check_with_reporter(&model, &Specification::new(&[]), &mut |_: &Progress<
                    '_,
                    Chain<'static>,
                >| {
                    ready.wait();
                    panic_any(29_u32)
                });
        });
        assert_eq!(result.unwrap_err().downcast_ref::<u32>(), Some(&29));
        assert_eq!(Arc::strong_count(&ready), 1);
    }

    #[test]
    fn final_report_outlives_the_borrowed_reporter() {
        fn run_with_reporter<'a, M: Model + 'a>(
            check: impl FnOnce(&mut dyn ProgressReporter<M>) -> Report<'a, M>,
        ) -> Report<'a, M> {
            struct TestReporter<'s> {
                updates: usize,
                finishes: &'s mut usize,
            }

            impl<M: Model> ProgressReporter<M> for TestReporter<'_> {
                fn interval(&self) -> Duration {
                    Duration::from_millis(20)
                }

                fn progress(&mut self, _: &Progress<'_, M>) -> ControlFlow<()> {
                    self.updates += 1;
                    ControlFlow::Break(())
                }

                fn finish(&mut self, report: &Report<'_, M>) {
                    assert!(report.was_cancelled());
                    *self.finishes += 1;
                }
            }

            let mut finishes = 0;
            let mut reporter = TestReporter {
                updates: 0,
                finishes: &mut finishes,
            };
            let report = check(&mut reporter);
            assert_eq!(reporter.updates, 1);
            assert_eq!(finishes, 1);
            report
        }

        let limit = usize::MAX;
        let model = Chain { limit: &limit };
        let report = run_with_reporter(|reporter| {
            assert_eq!(
                ProgressReporter::interval(&reporter),
                Duration::from_millis(20)
            );
            DfsChecker::default()
                .timeout(Duration::from_secs(5))
                .check_with_reporter(&model, &Specification::new(&[]), reporter)
        });
        assert!(std::ptr::eq(report.model(), &model));
        assert!(report.was_cancelled());
    }
}

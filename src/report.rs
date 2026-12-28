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
//! For on-demand updates, share the [`ProgressWaker`] received by
//! [`ProgressReporter::set_waker`] with another thread. For example,
//! Explorer wakes the reporting thread when an HTTP request arrives.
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
//!     |p: &Report<'_, _>| {
//!         if p.discoveries().is_empty() {
//!             ControlFlow::Continue(())
//!         } else {
//!             ControlFlow::Break(())
//!         }
//!     },
//! );
//! println!("Explored {} states", report.state_count());
//! ```

use crate::{Model, Report};
use std::fmt::Debug;
use std::io::Write;
use std::ops::ControlFlow;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

/// Lets another thread request a progress update.
///
/// Implement [`ProgressReporter::set_waker`] on your reporter to receive
/// this handle before the first progress update, if there is one.
#[derive(Clone, Debug)]
pub struct ProgressWaker(pub(crate) SyncSender<()>);

impl ProgressWaker {
    /// Request an update without waiting for [`ProgressReporter::progress`]
    /// to run. One update can satisfy several requests.
    pub fn wake(&self) {
        // No need to retry if an update is already pending or the check has ended.
        let _ = self.0.try_send(());
    }
}

/// Receives progress snapshots on the calling thread. Return
/// [`ControlFlow::Break`] to request cooperative cancellation. Workers
/// finish any in-flight model callbacks before the check returns.
pub trait ProgressReporter<M: Model> {
    /// Called once before the first progress update, if there is one. A reporter
    /// can share this handle with a thread that receives requests for fresh results.
    fn set_waker(&mut self, _waker: ProgressWaker) {}

    /// Inspect a snapshot while workers may continue checking.
    fn progress(&mut self, snapshot: &Report<'_, M>) -> ControlFlow<()>;
    /// Called once after all workers join, including
    /// after cancellation or a check with no progress updates.
    fn finish(&mut self, _report: &Report<'_, M>) {}

    /// The first update can arrive immediately. After each update, wait for
    /// [`ProgressWaker::wake`], worker completion, or the specified interval
    /// (one second by default). Return `None` to disable periodic updates.
    fn interval(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }
}
impl<M: Model, F: FnMut(&Report<'_, M>) -> ControlFlow<()>> ProgressReporter<M> for F {
    fn progress(&mut self, snapshot: &Report<'_, M>) -> ControlFlow<()> {
        self(snapshot)
    }
}

// Callers can borrow a reporter for the duration of a check.
// A blanket implementation for &mut R would overlap with the
// implementation for mutable closures.
impl<M: Model> ProgressReporter<M> for &mut (dyn ProgressReporter<M> + '_) {
    fn set_waker(&mut self, waker: ProgressWaker) {
        (**self).set_waker(waker);
    }

    fn progress(&mut self, snapshot: &Report<'_, M>) -> ControlFlow<()> {
        (**self).progress(snapshot)
    }

    fn finish(&mut self, report: &Report<'_, M>) {
        (**self).finish(report)
    }

    fn interval(&self) -> Option<Duration> {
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
    M::State: Debug,
    M::Action: Debug,
{
    fn progress(&mut self, r: &Report<'_, M>) -> ControlFlow<()> {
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
        let status = r.status();
        let _ = writeln!(
            self.writer,
            "{status:?}. states={count}, unique={unique}, depth={depth}, sec={}",
            r.duration().as_secs()
        );
        for p in r.specification().properties {
            let _ = writeln!(self.writer, "{:?} {:?}", r.verdict(p.name), p.name);
            if let Some(path) = r.discoveries().get(p.name) {
                let _ = write!(
                    self.writer,
                    "Discovered \"{}\" {} {}",
                    p.name,
                    r.discovery_classification(p.name),
                    path
                );
                let _ = writeln!(
                    self.writer,
                    "Replay path: {}",
                    r.encode_discovery(p.name)
                        .expect("Every discovery has recorded indices")
                );
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_util::Chain;
    use crate::{
        BfsChecker, DfsChecker, HasDiscoveries, Path, Property, Simulator, Specification, Status,
        StopReason, UniformChooser, Verdict,
    };
    use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn write_reporter_prints_the_selected_initial_state_and_action_indices() {
        let report = crate::test_util::report_with_duplicate_choices();
        let mut output = Vec::new();
        WriteReporter::new(&mut output).finish(&report);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Replay path: 1/1")
        );
    }

    #[test]
    fn reaching_a_limit_does_not_imply_an_incomplete_search() {
        let model = Chain { limit: &2 };
        let spec = Specification::new(&[]);
        for report in [
            BfsChecker::default()
                .target_state_count(3)
                .check(&model, &spec),
            DfsChecker::default()
                .threads(3)
                .target_max_depth(4)
                .check(&model, &spec),
        ] {
            report.assert_exhaustive();
            report.assert_properties();
            assert_eq!(report.unique_state_count(), 3);
        }
        let report = BfsChecker::default()
            .target_max_depth(3)
            .check(&model, &spec);
        assert_eq!(report.status(), Status::Incomplete(StopReason::DepthLimit));
        let long = Chain { limit: &usize::MAX };
        let report = DfsChecker::default()
            .target_state_count(10)
            .check(&long, &spec);
        assert_eq!(report.status(), Status::Incomplete(StopReason::StateLimit));
        let report = BfsChecker::default()
            .timeout(Duration::ZERO)
            .check(&long, &spec);
        assert_eq!(report.status(), Status::Incomplete(StopReason::Timeout));
    }

    #[test]
    fn exhaustion_without_discoveries_satisfies_always_and_violates_sometimes() {
        let model = Chain { limit: &1 };
        let properties = [
            Property::always("safe", &|s| *s < 2),
            Property::sometimes("two", &|s| *s == 2),
        ];
        let report = model.check(&Specification::new(&properties));
        report.assert_exhaustive();
        report.assert_no_discovery("safe");
        report.assert_no_discovery("two");
        assert_eq!(report.verdict("safe"), Verdict::Satisfied);
        assert_eq!(report.verdict("two"), Verdict::Violated);
        assert!(catch_unwind(AssertUnwindSafe(|| report.assert_properties())).is_err());
    }

    #[test]
    #[should_panic(expected = "Unknown property \"saef\"")]
    fn assert_no_discovery_rejects_unknown_property_names() {
        Chain { limit: &1 }
            .check(&Specification::new(&[Property::always("safe", &|_| true)]))
            .assert_no_discovery("saef");
    }

    #[test]
    fn depth_limit_preserves_resolved_eventuality_verdicts() {
        let model = Chain { limit: &3 };
        let properties = [
            Property::eventually("one", &|s| *s == 1),
            Property::eventually("three", &|s| *s == 3),
            Property::always("safe", &|_| true),
        ];
        let report = DfsChecker::default()
            .target_max_depth(2)
            .check(&model, &Specification::new(&properties));
        assert_eq!(report.status(), Status::Incomplete(StopReason::DepthLimit));
        report.assert_no_discovery("one");
        assert_eq!(report.verdict("one"), Verdict::Satisfied);
        assert_eq!(report.verdict("three"), Verdict::Unknown);
        assert_eq!(report.verdict("safe"), Verdict::Unknown);
    }

    #[test]
    fn stopping_on_one_discovery_leaves_other_properties_unknown() {
        let model = Chain { limit: &usize::MAX };
        let properties = [
            Property::sometimes("zero", &|s| *s == 0),
            Property::always("safe", &|_| true),
        ];
        let report = BfsChecker::default()
            .finish_when(HasDiscoveries::Any)
            .check(&model, &Specification::new(&properties));
        assert_eq!(report.status(), Status::Incomplete(StopReason::FinishWhen));
        assert_eq!(report.verdict("zero"), Verdict::Satisfied);
        assert_eq!(report.verdict("safe"), Verdict::Unknown);
    }

    #[test]
    fn a_sampled_trace_cannot_prove_exhaustion() {
        let model = Chain { limit: &2 };
        let report =
            Simulator::default().check(&model, &Specification::new(&[]), 42, UniformChooser);
        assert_eq!(report.state_count(), 3);
        assert_eq!(report.status(), Status::Incomplete(StopReason::Simulation));
    }

    #[test]
    fn simulation_can_be_conclusive_without_being_exhaustive() {
        let model = Chain { limit: &usize::MAX };
        let properties = [Property::always("safe", &|_| true)];
        let report = Simulator::default().target_state_count(4).check(
            &model,
            &Specification::new(&properties),
            42,
            UniformChooser,
        );
        assert_eq!(report.status(), Status::Incomplete(StopReason::StateLimit));
        assert_eq!(report.verdict("safe"), Verdict::Unknown);
        assert!(catch_unwind(AssertUnwindSafe(|| report.assert_no_discovery("safe"))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| report.assert_properties())).is_err());
        let report = Simulator::default().target_max_depth(2).check(
            &model,
            &Specification::new(&[]),
            42,
            UniformChooser,
        );
        assert_eq!(report.status(), Status::Incomplete(StopReason::DepthLimit));
        let report = Simulator::default().check(
            &model,
            &Specification::new(&[Property::sometimes("initial", &|s| *s == 0)]),
            42,
            UniformChooser,
        );
        assert_eq!(report.status(), Status::Conclusive);
        report.assert_properties();
        assert!(catch_unwind(AssertUnwindSafe(|| report.assert_exhaustive())).is_err());
    }

    #[test]
    fn cancellation_during_the_last_expansion_preserves_the_result() {
        for (property, expected) in [
            (Property::always("root", &|_| true), Status::Exhaustive),
            (Property::sometimes("root", &|_| true), Status::Conclusive),
        ] {
            let model = Chain { limit: &0 };
            let ready = Arc::new(Barrier::new(2));
            let worker = Arc::clone(&ready);
            let report = BfsChecker::default()
                .threads(3)
                .visitor(move |_: Path<usize, ()>| {
                    worker.wait();
                })
                .check_with_reporter(
                    &model,
                    &Specification::new(&[property]),
                    |r: &Report<'_, Chain<'_>>| {
                        ready.wait();
                        assert_eq!(r.status(), Status::Running);
                        ControlFlow::Break(())
                    },
                );
            assert_eq!(report.status(), expected);
            report.assert_properties();
        }
    }

    #[test]
    fn assert_properties_panics_on_unknown_verdicts_during_progress() {
        let model = Chain { limit: &usize::MAX };
        let report = DfsChecker::default()
            .timeout(Duration::from_secs(5))
            .check_with_reporter(
                &model,
                &Specification::new(&[Property::always("safe", &|_| true)]),
                |r: &Report<'_, Chain<'static>>| {
                    assert_eq!(r.status(), Status::Running);
                    assert_eq!(r.verdict("safe"), Verdict::Unknown);
                    assert!(catch_unwind(AssertUnwindSafe(|| r.assert_properties())).is_err());
                    ControlFlow::Break(())
                },
            );
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
    }

    #[test]
    fn cancellation_preserves_established_verdicts() {
        struct Cancel<'a>(&'a mut Vec<Status>);
        impl ProgressReporter<Chain<'static>> for Cancel<'_> {
            fn interval(&self) -> Option<Duration> {
                Some(Duration::from_millis(1))
            }

            fn progress(&mut self, r: &Report<'_, Chain<'static>>) -> ControlFlow<()> {
                if r.discoveries().len() < 2 {
                    return ControlFlow::Continue(());
                }
                self.0.push(r.status());
                assert_eq!(r.verdict("zero"), Verdict::Satisfied);
                r.assert_discovery("zero", vec![]);
                assert_eq!(r.verdict("positive"), Verdict::Violated);
                assert_eq!(r.verdict("safe"), Verdict::Unknown);
                assert!(catch_unwind(AssertUnwindSafe(|| r.assert_no_discovery("safe"))).is_err());
                ControlFlow::Break(())
            }

            fn finish(&mut self, r: &Report<'_, Chain<'static>>) {
                self.0.push(r.status());
            }
        }

        let model = Chain { limit: &usize::MAX };
        let properties = [
            Property::always("safe", &|_| true),
            Property::sometimes("zero", &|s| *s == 0),
            Property::always("positive", &|s| *s > 0),
        ];
        let mut statuses = Vec::new();
        let report = DfsChecker::default()
            .timeout(Duration::from_secs(5))
            .check_with_reporter(
                &model,
                &Specification::new(&properties),
                Cancel(&mut statuses),
            );
        assert_eq!(
            statuses,
            [Status::Running, Status::Incomplete(StopReason::Cancelled)]
        );
        assert_eq!(report.status(), statuses[1]);
        assert_eq!(report.verdict("zero"), Verdict::Satisfied);
        assert_eq!(report.verdict("positive"), Verdict::Violated);
        assert_eq!(report.verdict("safe"), Verdict::Unknown);
    }

    #[test]
    fn progress_closure_is_not_called_again_after_cancellation() {
        let model = Chain { limit: &usize::MAX };
        let caller = thread::current().id();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut stop = |progress: &Report<'_, Chain<'static>>| {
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
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
        assert_eq!(calls.get(), 1);
        assert!(catch_unwind(AssertUnwindSafe(|| report.assert_properties())).is_err());
        let report = Simulator::default().check_with_reporter(
            &model,
            &Specification::new(&[]),
            42,
            UniformChooser,
            &mut stop,
        );
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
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
                .check_with_reporter(&model, &Specification::new(&[]), &mut |_: &Report<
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
    fn borrowed_reporter_can_request_updates_and_cancel() {
        fn run_with_reporter<'m, M: Model + 'm>(
            check: impl FnOnce(&mut dyn ProgressReporter<M>) -> Report<'m, M>,
        ) -> Report<'m, M> {
            struct TestReporter<'s> {
                updates: usize,
                waker: Option<ProgressWaker>,
                finishes: &'s mut usize,
            }

            impl<M: Model> ProgressReporter<M> for TestReporter<'_> {
                fn set_waker(&mut self, waker: ProgressWaker) {
                    self.waker = Some(waker);
                }

                fn interval(&self) -> Option<Duration> {
                    None
                }

                fn progress(&mut self, _: &Report<'_, M>) -> ControlFlow<()> {
                    self.updates += 1;
                    if self.updates == 1 {
                        // With periodic updates disabled, wake() requests the
                        // second call to progress, where we cancel the check.
                        self.waker.as_ref().unwrap().wake();
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break(())
                    }
                }

                fn finish(&mut self, report: &Report<'_, M>) {
                    assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
                    *self.finishes += 1;
                }
            }

            let mut finishes = 0;
            let mut reporter = TestReporter {
                updates: 0,
                waker: None,
                finishes: &mut finishes,
            };
            let report = check(&mut reporter);
            assert_eq!(reporter.updates, 2);
            assert_eq!(finishes, 1);
            report
        }

        let limit = usize::MAX;
        let model = Chain { limit: &limit };
        let report = run_with_reporter(|reporter| {
            assert_eq!(ProgressReporter::interval(&reporter), None);
            DfsChecker::default()
                .timeout(Duration::from_secs(5))
                .check_with_reporter(&model, &Specification::new(&[]), reporter)
        });
        assert!(std::ptr::eq(report.model(), &model));
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
    }
}

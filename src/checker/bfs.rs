//! Private module for selective re-export.

use crate::checker::{CheckContext, Discovery, Expectation, Path, Run, StopReason, liveness};
use crate::job_market::JobBroker;
use crate::{CheckerVisitor, Fingerprint, Model, Property, fingerprint};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use nohash_hasher::NoHashHasher;
use std::collections::VecDeque;
use std::hash::{BuildHasherDefault, Hash};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// While this file is currently quite similar to dfs.rs, a refactoring to lift shared
// behavior is being postponed until DPOR is implemented.

pub(crate) struct BfsRun {
    state_count: Arc<AtomicUsize>,
    max_depth: Arc<AtomicUsize>,
    generated:
        Arc<DashMap<Fingerprint, Option<Fingerprint>, BuildHasherDefault<NoHashHasher<u64>>>>,
    // In the original fingerprint-based Path construction, the value type of `discovery` was a
    // single fingerprint since the path could be reconstructed in reverse using the parent
    // relationships in `generated`. However, with action indices encoding, this is not possible,
    // so we must store a Vec (like in dfs.rs), with the loop start of a path ending in a cycle.
    discoveries: Arc<DashMap<&'static str, Discovery>>,
}
type Job<State> = (State, Fingerprint, NonZeroUsize, Vec<usize>);

impl BfsRun {
    pub(crate) fn spawn<'s, M>(
        workers: &mut super::WorkerGroup<'_, 's>,
        options: &super::Options<M>,
        context: &'s CheckContext<'_, '_, M>,
    ) -> Self
    where
        M: Model + Send + Sync + 's,
        M::State: Hash + Send + Clone + PartialEq + 's,
        M::Action: Clone + PartialEq,
    {
        let model = context.model;
        let target_state_count = options.target_state_count;
        let target_max_depth = options.target_max_depth;
        let thread_count = options.thread_count;
        let visitor = options.visitor.clone();
        let finish_when = Arc::new(options.finish_when.clone());

        let init_states: Vec<_> = model
            .init_states()
            .into_iter()
            .filter(|s| model.within_boundary(s))
            .collect();
        let state_count = Arc::new(AtomicUsize::new(init_states.len()));
        let max_depth = Arc::new(AtomicUsize::new(0));
        let generated = Arc::new({
            let generated = DashMap::default();
            for s in &init_states {
                generated.insert(fingerprint(s), None);
            }
            generated
        });
        let pending: VecDeque<_> = init_states
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                let fp = fingerprint(&s);
                (s, fp, NonZeroUsize::new(1).unwrap(), vec![i])
            })
            .collect();
        let discoveries = Arc::new(DashMap::default());

        let mut job_broker = JobBroker::new(thread_count);
        job_broker.push(pending);
        liveness::spawn(
            workers,
            context,
            Arc::clone(&discoveries),
            Arc::clone(&finish_when),
            target_state_count,
            target_max_depth,
        );

        // Dropping any broker closes the queue. Give the original to the
        // last worker so returning from spawn cannot close it prematurely.
        for (t, mut job_broker) in std::iter::repeat_n(job_broker, thread_count).enumerate() {
            let visitor = visitor.clone();
            let finish_when = Arc::clone(&finish_when);

            let state_count = Arc::clone(&state_count);
            let max_depth = Arc::clone(&max_depth);
            let generated = Arc::clone(&generated);
            let discoveries = Arc::clone(&discoveries);
            workers.spawn(format!("checker-{t}"), move || {
                log::debug!("{t}: Thread started.");
                let mut pending = VecDeque::new();
                loop {
                    // Step 1: Do work.
                    if pending.is_empty() {
                        pending = {
                            let jobs = job_broker.pop();
                            if jobs.is_empty() {
                                log::debug!(
                                    "{}: No more work. Shutting down... gen={}",
                                    t,
                                    generated.len()
                                );
                                return;
                            }
                            log::trace!("{}: Job found. size={}", t, jobs.len());
                            jobs
                        };
                    }
                    // Check stop conditions only with work in hand. The last
                    // batch may have exhausted the search at the limit.
                    if let Some(reason) = context.shutdown.interruption() {
                        context.skip(reason);
                        return;
                    }
                    Self::check_block(
                        context,
                        &state_count,
                        &generated,
                        &mut pending,
                        &discoveries,
                        &visitor,
                        1500,
                        target_max_depth,
                        &max_depth,
                    );
                    if pending.is_empty() {
                        continue;
                    }
                    if !context.spec.properties.is_empty()
                        && finish_when.matches(
                            &discoveries.iter().map(|r| *r.key()).collect(),
                            context.spec.properties,
                        )
                    {
                        log::debug!(
                            "{}: Discovery complete. Shutting down... gen={}",
                            t,
                            generated.len()
                        );
                        context.skip(StopReason::FinishWhen);
                        return;
                    }
                    if let Some(target_state_count) = target_state_count {
                        if target_state_count.get() <= state_count.load(Ordering::Relaxed) {
                            log::debug!(
                                "{}: Reached target state count. Shutting down... gen={}",
                                t,
                                generated.len()
                            );
                            context.skip(StopReason::StateLimit);
                            return;
                        }
                    }

                    // Step 2: Share work.
                    if pending.len() > 1 && thread_count > 1 {
                        job_broker.split_and_push(&mut pending);
                    }
                }
            });
        }
        BfsRun {
            state_count,
            max_depth,
            generated,
            discoveries,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_block<M: Model>(
        context: &CheckContext<'_, '_, M>,
        state_count: &AtomicUsize,
        generated: &DashMap<
            Fingerprint,
            Option<Fingerprint>,
            BuildHasherDefault<NoHashHasher<u64>>,
        >,
        pending: &mut VecDeque<Job<M::State>>,
        discoveries: &DashMap<&'static str, Discovery>,
        visitor: &Option<Arc<dyn CheckerVisitor<M> + Send + Sync>>,
        mut max_count: usize,
        target_max_depth: Option<NonZeroUsize>,
        global_max_depth: &AtomicUsize,
    ) where
        M::State: Hash + Clone + PartialEq,
        M::Action: Clone + PartialEq,
    {
        let model = context.model;
        let properties = context.spec.properties;

        let mut current_max_depth = global_max_depth.load(Ordering::Relaxed);
        let mut actions = Vec::new();
        loop {
            if context.shutdown.stopped() || max_count == 0 {
                return;
            }
            max_count -= 1;

            let (state, state_fp, max_depth, action_path) = match pending.pop_back() {
                None => return,
                Some(pair) => pair,
            };

            if max_depth.get() > current_max_depth {
                let _ = global_max_depth.compare_exchange(
                    current_max_depth,
                    max_depth.get(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                current_max_depth = max_depth.get();
            }

            if let Some(target_max_depth) = target_max_depth {
                if max_depth >= target_max_depth {
                    context.skip(StopReason::DepthLimit);
                    log::trace!("Skipping state as past max depth {max_depth}");
                    continue;
                }
            }

            if let Some(visitor) = visitor {
                visitor.visit(
                    model,
                    Path::from_action_indices(model, VecDeque::from(action_path.clone())),
                );
            }

            // Done if discoveries found for all properties.
            let mut is_awaiting_discoveries = properties.is_empty();
            for property in properties.iter() {
                match property {
                    Property {
                        expectation: Expectation::Always,
                        condition: always,
                        ..
                    } => {
                        if !always(&state) {
                            discoveries
                                .entry(property.name)
                                .or_insert_with(|| (action_path.clone(), None));
                        } else {
                            is_awaiting_discoveries = true;
                        }
                    }
                    Property {
                        expectation: Expectation::Sometimes,
                        condition: sometimes,
                        ..
                    } => {
                        if sometimes(&state) {
                            discoveries
                                .entry(property.name)
                                .or_insert_with(|| (action_path.clone(), None));
                        } else {
                            is_awaiting_discoveries = true;
                        }
                    }
                    Property {
                        expectation: Expectation::Eventually | Expectation::Reachable,
                        ..
                    } => {
                        // Checked by the liveness thread, so this only keeps counting states.
                        is_awaiting_discoveries |= !discoveries.contains_key(property.name);
                    }
                }
            }
            if !is_awaiting_discoveries {
                context.skip(StopReason::FinishWhen);
                return;
            }

            // Otherwise enqueue newly generated states (with related metadata).
            model.actions(&state, &mut actions);
            for (action_idx, action) in actions.drain(..).enumerate() {
                let Some(next_state) = model.next_state(&state, action) else {
                    continue;
                };
                // Skip if outside boundary.
                if !model.within_boundary(&next_state) {
                    continue;
                }
                state_count.fetch_add(1, Ordering::Relaxed);

                // Skip if already generated.
                let next_fingerprint = fingerprint(&next_state);
                match generated.entry(next_fingerprint) {
                    Entry::Vacant(next_entry) => {
                        next_entry.insert(Some(state_fp));
                    }
                    Entry::Occupied(_) => continue,
                }

                // Otherwise further checking is applicable.
                let mut next_action_path = Vec::with_capacity(action_path.len() + 1);
                next_action_path.extend_from_slice(&action_path);
                next_action_path.push(action_idx);
                pending.push_front((
                    next_state,
                    next_fingerprint,
                    NonZeroUsize::new(max_depth.get() + 1).unwrap(),
                    next_action_path,
                ));
            }
        }
    }
}

impl Run for BfsRun {
    fn state_count(&self) -> usize {
        self.state_count.load(Ordering::Relaxed)
    }

    fn unique_state_count(&self) -> usize {
        self.generated.len()
    }

    fn max_depth(&self) -> usize {
        self.max_depth.load(Ordering::Relaxed)
    }

    fn discoveries(&self) -> &DashMap<&'static str, Discovery> {
        &self.discoveries
    }

    fn checks_reachability(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod test {
    use crate::test_util::linear_equation_solver::*;
    use crate::*;

    #[test]
    fn visits_states_in_bfs_order() {
        let (recorder, accessor) = StateRecorder::new_with_accessor();
        BfsChecker::default()
            .visitor(recorder)
            .check(&Grid, &Specification::new(&[solvable::<2, 10, 14>()]));
        assert_eq!(
            accessor(),
            vec![
                // distance == 0
                (0, 0),
                // distance == 1
                (1, 0),
                (0, 1),
                // distance == 2
                (2, 0),
                (1, 1),
                (0, 2),
                // distance == 3
                (3, 0),
                (2, 1),
            ]
        );
    }

    #[test]
    fn can_complete_by_enumerating_all_states() {
        let report =
            BfsChecker::default().check(&Grid, &Specification::new(&[solvable::<2, 4, 7>()]));
        report.assert_no_discovery("solvable");
        assert_eq!(report.unique_state_count(), 256 * 256);
    }

    #[test]
    fn can_complete_by_eliminating_properties() {
        let report =
            BfsChecker::default().check(&Grid, &Specification::new(&[solvable::<2, 10, 14>()]));
        report.assert_properties();
        assert_eq!(report.unique_state_count(), 12);

        // bfs found this example...
        assert_eq!(
            report.discovery("solvable").unwrap().into_actions(),
            // (2*2 + 10*1) % 256 == 14
            vec![Guess::IncreaseX, Guess::IncreaseX, Guess::IncreaseY,]
        );
        // ... but there are of course other solutions, such as the following.
        report.assert_discovery(
            "solvable",
            // (2*0 + 10*27) % 256 == 14
            vec![Guess::IncreaseY; 27],
        );
    }

    // test that the checker shuts down all threads properly after a checker thread encounters a
    // panic in the model execution.
    #[test]
    #[should_panic]
    fn handles_panics_gracefully() {
        BfsChecker::default().threads(2).check(
            &crate::test_util::panicker::Panicker,
            &Specification::new(&[]),
        );
    }
}

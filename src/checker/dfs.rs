//! Private module for selective re-export.

use crate::checker::{CheckContext, Discovery, Expectation, Path, Run, StopReason, liveness};
use crate::job_market::JobBroker;
use crate::{CheckerVisitor, Fingerprint, Model, Property, fingerprint};
use dashmap::{DashMap, DashSet};
use nohash_hasher::NoHashHasher;
use std::collections::VecDeque;
use std::hash::{BuildHasherDefault, Hash};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

// While this file is currently quite similar to bfs.rs, a refactoring to lift shared
// behavior is being postponed until DPOR is implemented.

pub(crate) struct DfsRun {
    state_count: Arc<AtomicUsize>,
    max_depth: Arc<AtomicUsize>,
    generated: Arc<DashSet<Fingerprint, BuildHasherDefault<NoHashHasher<u64>>>>,
    discoveries: Arc<DashMap<&'static str, Discovery>>,
}

struct Job<State> {
    state: State,
    index: usize,
    depth: NonZeroUsize,
    // Only the first job a worker pops from a shared batch needs the parent path.
    parent_path: Option<Box<[usize]>>,
}

impl DfsRun {
    pub(crate) fn spawn<'s, M>(
        workers: &mut super::WorkerGroup<'_, 's>,
        options: &super::Options<M>,
        context: &'s CheckContext<'_, '_, M>,
    ) -> Self
    where
        M: Model + Send + Sync + 's,
        M::State: Hash + Send + Clone + PartialEq + 's,
    {
        let model = context.model;
        let symmetry = options.symmetry;
        let target_state_count = options.target_state_count;
        let target_max_depth = options.target_max_depth;
        let thread_count = options.thread_count;
        let visitor = options.visitor.clone();
        let finish_when = Arc::new(options.finish_when.clone());

        let init_states = model.init_states();
        let state_count = Arc::new(AtomicUsize::new(init_states.len()));
        let max_depth = Arc::new(AtomicUsize::new(0));
        let generated = Arc::new({
            let generated = DashSet::default();
            for s in &init_states {
                if let Some(representative) = symmetry {
                    generated.insert(fingerprint(&representative(s)));
                } else {
                    generated.insert(fingerprint(s));
                }
            }
            generated
        });
        let pending: VecDeque<_> = init_states
            .into_iter()
            .enumerate()
            .map(|(index, state)| Job {
                state,
                index,
                depth: NonZeroUsize::MIN,
                parent_path: None,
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
                let mut action_indices = Vec::new();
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
                        &mut action_indices,
                        &discoveries,
                        &visitor,
                        1500,
                        target_max_depth,
                        &max_depth,
                        symmetry,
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
                        // We pop from the back. Each contiguous batch starts with
                        // its deepest job. Every remaining job has a parent on
                        // that same path, so only the first pop needs a prefix.
                        job_broker.split_with(&mut pending, |batch| {
                            let first = batch.back_mut().unwrap();
                            first.parent_path =
                                Some(action_indices[..first.depth.get() - 1].into());
                        });
                    }
                }
            });
        }
        DfsRun {
            state_count,
            max_depth,
            generated,
            discoveries,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::type_complexity)]
    fn check_block<M: Model>(
        context: &CheckContext<'_, '_, M>,
        state_count: &AtomicUsize,
        generated: &DashSet<Fingerprint, BuildHasherDefault<NoHashHasher<u64>>>,
        pending: &mut VecDeque<Job<M::State>>,
        action_indices: &mut Vec<usize>,
        discoveries: &DashMap<&'static str, Discovery>,
        visitor: &Option<Arc<dyn CheckerVisitor<M> + Send + Sync>>,
        mut max_count: usize,
        target_max_depth: Option<NonZeroUsize>,
        global_max_depth: &AtomicUsize,
        symmetry: Option<fn(&M::State) -> M::State>,
    ) where
        M::State: Hash + Clone + PartialEq,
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

            let Some(Job {
                state,
                index,
                depth,
                parent_path,
            }) = pending.pop_back()
            else {
                return;
            };

            if let Some(parent_path) = parent_path {
                *action_indices = parent_path.into_vec();
            }
            // Depth includes the root index. Backtrack to the parent,
            // then append the root or action index that led to this state.
            action_indices.truncate(depth.get() - 1);
            debug_assert_eq!(action_indices.len(), depth.get() - 1);
            action_indices.push(index);
            if depth.get() > current_max_depth {
                let _ = global_max_depth.compare_exchange(
                    current_max_depth,
                    depth.get(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                current_max_depth = depth.get();
            }

            if let Some(target_max_depth) = target_max_depth {
                if depth >= target_max_depth {
                    context.skip(StopReason::DepthLimit);
                    log::trace!("Skipping state as past max depth {depth}");
                    continue;
                }
            }
            if let Some(visitor) = visitor {
                visitor.visit(model, Path::from_action_indices(model, action_indices));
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
                                .or_insert_with(|| (action_indices.clone(), None));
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
                                .or_insert_with(|| (action_indices.clone(), None));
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
                let next_state = match model.next_state(&state, &action) {
                    None => continue,
                    Some(next_state) => next_state,
                };

                state_count.fetch_add(1, Ordering::Relaxed);

                // Skip if already generated.
                let _next_fingerprint = if let Some(representative) = symmetry {
                    let representative_fingerprint = fingerprint(&representative(&next_state));
                    if !generated.insert(representative_fingerprint) {
                        continue;
                    }
                    // IMPORTANT: continue the path with the pre-canonicalized state/fingerprint to
                    // avoid jumping to another part of the state space for which there may not be
                    // a path extension from the previously collected path.
                    fingerprint(&next_state)
                } else {
                    let next_fingerprint = fingerprint(&next_state);
                    if !generated.insert(next_fingerprint) {
                        continue;
                    }
                    next_fingerprint
                };

                // Otherwise further checking is applicable.
                pending.push_back(Job {
                    state: next_state,
                    index: action_idx,
                    depth: depth.checked_add(1).unwrap(),
                    parent_path: None,
                });
            }
        }
    }
}

impl Run for DfsRun {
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
    use super::*;
    use crate::test_util::linear_equation_solver::*;
    use crate::*;

    #[test]
    fn dfs_visits_each_state_once_with_one_or_more_workers() {
        use std::sync::Mutex;

        // The two roots and their binary descendants cover 2..END exactly once.
        // Skip the first action so the replay index differs from the child number.
        const END: usize = 1 << 16;
        struct Tree;
        impl Model for Tree {
            type State = usize;
            type Action = usize;

            fn init_states(&self) -> Vec<usize> {
                vec![2, 3]
            }
            fn actions(&self, s: &usize, actions: &mut Vec<usize>) {
                if *s < END / 2 {
                    actions.extend([2, 0, 1]);
                }
            }
            fn next_state(&self, s: &usize, a: &usize) -> Option<usize> {
                (*a < 2).then_some(2 * s + a)
            }
        }

        for workers in [1, 4, 8] {
            let seen = Arc::new(Mutex::new(vec![false; END]));
            let visits = Arc::clone(&seen);
            let report = DfsChecker::default()
                .threads(workers)
                .visitor(move |path: Path<usize, usize>| {
                    let state = *path.last_state();
                    let mut visits = visits.lock().unwrap();
                    assert!(!visits[state], "duplicate replay of {state}");
                    visits[state] = true;
                })
                .check(&Tree, &Specification::new(&[]));
            assert_eq!(report.unique_state_count(), END - 2);
            assert!(seen.lock().unwrap()[2..].iter().all(|v| *v));
        }
    }

    #[test]
    fn visits_states_in_dfs_order() {
        let (recorder, accessor) = StateRecorder::new_with_accessor();
        DfsChecker::default()
            .visitor(recorder)
            .check(&Grid, &Specification::new(&[solvable::<2, 10, 14>()]));
        assert_eq!(
            accessor(),
            vec![
                (0, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 4),
                (0, 5),
                (0, 6),
                (0, 7),
                (0, 8),
                (0, 9),
                (0, 10),
                (0, 11),
                (0, 12),
                (0, 13),
                (0, 14),
                (0, 15),
                (0, 16),
                (0, 17),
                (0, 18),
                (0, 19),
                (0, 20),
                (0, 21),
                (0, 22),
                (0, 23),
                (0, 24),
                (0, 25),
                (0, 26),
                (0, 27),
            ]
        );
    }

    #[cfg(not(debug_assertions))] // too slow for debug build
    #[test]
    fn can_complete_by_enumerating_all_states() {
        let report =
            DfsChecker::default().check(&Grid, &Specification::new(&[solvable::<2, 4, 7>()]));
        report.assert_no_discovery("solvable");
        assert_eq!(report.unique_state_count(), 256 * 256);
    }

    #[test]
    fn can_complete_by_eliminating_properties() {
        let report =
            DfsChecker::default().check(&Grid, &Specification::new(&[solvable::<2, 10, 14>()]));
        report.assert_properties();
        assert_eq!(report.unique_state_count(), 55);

        // DFS found this example...
        assert_eq!(
            report
                .assert_any_discovery("solvable")
                .actions()
                .collect::<Vec<_>>(),
            [&Guess::IncreaseY; 27]
        ); // (2*0 + 10*27) % 256 == 14
        // ... but there are of course other solutions, such as the following.
        report.assert_discovery(
            "solvable",
            vec![Guess::IncreaseX, Guess::IncreaseY, Guess::IncreaseX],
        );
    }

    #[test]
    fn can_apply_symmetry_reduction() {
        use crate::actor::Id;
        #[derive(Clone, Debug, Eq, Hash, PartialEq)]
        struct Sys;
        #[derive(Clone, Debug, Eq, Hash, PartialEq)]
        struct SysState(Vec<ProcState>);
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        enum ProcState {
            // A process advances from `Loading` to `Running` to cycling between `Paused` and
            // `Running`. There is no way for a process to move from `Loading` to `Paused` or any
            // non-`Loading` state to `Loading`, but a previous implementation of symmetry
            // reduction would mistakenly collect a path with an invalid step because it would
            // enqueue the representative of a state rather than the original state.
            //
            // Here is an example of the steps that would manifest that bug:
            //
            // 1. System starts: `[Loading, Loading]`
            // 2. Second process advances: `[Loading, Running]`
            // 3. Second process advances: `[Loading, Paused]`
            //
            // But in the third state above, the representative function swaps the process order
            // because `Paused < Loading`, so the collected path becomes:
            //
            // 1. `[Loading, Loading]`
            // 2. `[Loading, Running]`
            // 3. `[Paused, Loading]`
            //
            // Both `Loading -> Loading -> Paused` (process 0) and `Loading -> Running -> Loading`
            // (process 1) are invalid.
            Paused,
            Loading,
            Running,
        }
        impl Model for Sys {
            type Action = Id;
            type State = SysState;
            fn init_states(&self) -> Vec<SysState> {
                vec![SysState(vec![ProcState::Loading, ProcState::Loading])]
            }
            fn actions(&self, _: &Self::State, actions: &mut Vec<Self::Action>) {
                // Either process can run next.
                actions.push(Id::from(0));
                actions.push(Id::from(1));
            }
            fn next_state(
                &self,
                state: &Self::State,
                action: &Self::Action,
            ) -> Option<Self::State> {
                let i = usize::from(*action);
                let mut state = state.clone();
                match state.0[i] {
                    ProcState::Loading => state.0[i] = ProcState::Running,
                    ProcState::Running => state.0[i] = ProcState::Paused,
                    ProcState::Paused => state.0[i] = ProcState::Running,
                }
                Some(state)
            }
        }
        impl Representative for SysState {
            fn representative(&self) -> Self {
                let plan = RewritePlan::from_values_to_sort(&self.0);
                SysState(plan.reindex(&self.0))
            }
        }
        impl Rewrite<Id> for ProcState {
            fn rewrite<S>(&self, _: &RewritePlan<Id, S>) -> Self {
                self.clone()
            }
        }

        let properties = [
            Property::always("visit all states", &|_: &SysState| true),
            Property::sometimes("a process pauses", &|s: &SysState| {
                s.0[0] == ProcState::Paused || s.0[1] == ProcState::Paused
            }),
        ];
        let spec = Specification::new(&properties);
        // 9 states without symmetry reduction.
        let report = DfsChecker::default().check(&Sys, &spec);
        assert_eq!(report.unique_state_count(), 9);
        let report = BfsChecker::default().check(&Sys, &spec);
        assert_eq!(report.unique_state_count(), 9);

        // 6 states with symmetry reduction. `PathRecorder` panics upon encountering an invalid
        // path, and this was observed in a previous implementation with a bug.
        let (visitor, _) = PathRecorder::new_with_accessor();
        let report = DfsChecker::default()
            .symmetry()
            .visitor(visitor)
            .check(&Sys, &spec);
        assert_eq!(report.unique_state_count(), 6);
    }

    #[test]
    #[should_panic(expected = "reached panic state")]
    fn propagates_model_panics_to_the_caller() {
        DfsChecker::default().threads(2).check(
            &crate::test_util::panicker::Panicker,
            &Specification::new(&[]),
        );
    }
}

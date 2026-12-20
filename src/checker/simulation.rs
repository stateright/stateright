//! Private module for selective re-export.

use crate::checker::{CheckContext, Discovery, Expectation, Path, Run, falsifies};
use crate::{CheckerVisitor, Model, Property, fingerprint};
use dashmap::DashMap;
use rand::RngExt;
use rand::SeedableRng;
use rand::rngs::StdRng;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::EventuallyBits;

/// Choose transitions in the model.
///
/// Created once for each thread.
pub trait Chooser<M: Model>: Send + Clone + 'static {
    /// State of the chooser during a run.
    type State;

    /// Create a new chooser state from this seed for the run.
    fn new_state(&self, seed: u64) -> Self::State;

    /// Choose the initial state for this simulation run.
    fn choose_initial_state(&self, state: &mut Self::State, initial_states: &[M::State]) -> usize;

    /// Choose the next action to take from the current state.
    fn choose_action(
        &self,
        state: &mut Self::State,
        current_state: &M::State,
        actions: &[M::Action],
    ) -> usize;
}

/// A chooser that makes uniform choices.
#[derive(Clone)]
pub struct UniformChooser;

/// A chooser that makes uniform choices.
pub struct UniformChooserState {
    // FIXME: use a reproducible rng, one that will not change over versions.
    rng: StdRng,
}

impl<M> Chooser<M> for UniformChooser
where
    M: Model,
{
    type State = UniformChooserState;

    fn new_state(&self, seed: u64) -> Self::State {
        UniformChooserState {
            rng: StdRng::seed_from_u64(seed),
        }
    }

    fn choose_initial_state(
        &self,
        state: &mut Self::State,
        initial_states: &[<M as Model>::State],
    ) -> usize {
        state.rng.random_range(0..initial_states.len())
    }

    fn choose_action(
        &self,
        state: &mut Self::State,
        _current_state: &<M as Model>::State,
        actions: &[<M as Model>::Action],
    ) -> usize {
        state.rng.random_range(0..actions.len())
    }
}

pub(crate) struct SimulationRun<'s, M: Model> {
    context: Arc<CheckContext<'s, M>>,

    state_count: Arc<AtomicUsize>,
    max_depth: Arc<AtomicUsize>,
    discoveries: Arc<DashMap<&'static str, Discovery>>,
}

impl<'s, M> SimulationRun<'s, M>
where
    M: Model + Send + Sync + 's,
    M::State: Hash + Send + 's,
{
    /// Create a simulation checker.
    ///
    /// `seed` is the seed for the random selection of actions between states.
    /// It is passed straight through to the first trace on the first thread to allow for
    /// reproducibility. For other threads and traces it is regenerated using a [`StdRng`].
    pub(crate) fn spawn<C: Chooser<M>>(
        workers: &mut super::WorkerGroup<'_, 's>,
        options: &super::Options<M>,
        context: Arc<CheckContext<'s, M>>,
        seed: u64,
        chooser: C,
    ) -> Self
    where
        M::State: Clone + PartialEq,
        M::Action: Clone + PartialEq,
    {
        let symmetry = options.symmetry;
        let target_state_count = options.target_state_count;
        let target_max_depth = options.target_max_depth;
        let visitor = options.visitor.clone();
        let finish_when = Arc::new(options.finish_when.clone());

        let state_count = Arc::new(AtomicUsize::new(0));
        let max_depth = Arc::new(AtomicUsize::new(0));
        let discoveries = Arc::new(DashMap::default());

        for t in 0..options.thread_count {
            let context = Arc::clone(&context);
            let visitor = visitor.clone();
            let finish_when = Arc::clone(&finish_when);

            let state_count = Arc::clone(&state_count);
            let max_depth = Arc::clone(&max_depth);
            let discoveries = Arc::clone(&discoveries);

            let chooser = chooser.clone();
            workers.spawn(format!("checker-{t}"), move || {
                let mut seed = seed.wrapping_add(t as u64);
                log::debug!("{t}: Thread started with seed={seed}.");
                // FIXME: use a reproducible rng, one that will not change over versions.
                let mut rng = StdRng::seed_from_u64(seed);
                loop {
                    if context.stopped() {
                        log::debug!("{t}: Got shutdown signal.");
                        break;
                    }

                    Self::check_trace_from_initial::<C>(
                        &context,
                        seed,
                        &chooser,
                        &state_count,
                        &discoveries,
                        &visitor,
                        target_max_depth,
                        &max_depth,
                        symmetry,
                    );

                    // Check whether we have found everything.
                    // All threads should reach this check and have the same result,
                    // leading them all to shut down together.
                    if finish_when.matches(
                        &discoveries.iter().map(|r| *r.key()).collect(),
                        &context.properties,
                    ) {
                        log::debug!("{t}: Discovery complete. Shutting down...");
                        return;
                    }
                    if let Some(target_state_count) = target_state_count {
                        if target_state_count.get() <= state_count.load(Ordering::Relaxed) {
                            log::debug!("{t}: Reached target state count. Shutting down...");
                            return;
                        }
                    }

                    seed = rng.random();
                    log::trace!("{t}: Generated new thread seed={seed}");
                }
            });
        }
        SimulationRun {
            context,
            state_count,
            max_depth,
            discoveries,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::type_complexity)]
    fn check_trace_from_initial<C: Chooser<M>>(
        context: &CheckContext<'_, M>,
        seed: u64,
        chooser: &C,
        state_count: &AtomicUsize,
        discoveries: &DashMap<&'static str, Discovery>,
        visitor: &Option<Arc<dyn CheckerVisitor<M> + Send + Sync>>,
        target_max_depth: Option<NonZeroUsize>,
        global_max_depth: &AtomicUsize,
        symmetry: Option<fn(&M::State) -> M::State>,
    ) where
        M::State: Clone + PartialEq,
        M::Action: Clone + PartialEq,
    {
        let model = context.model;
        let properties = &context.properties;

        let mut chooser_state = chooser.new_state(seed);

        let mut action_path = Vec::new();
        let mut state = {
            let mut initial_states = model.init_states();
            let index = chooser.choose_initial_state(&mut chooser_state, &initial_states);
            action_path.push(index);
            initial_states.swap_remove(index)
        };

        let mut current_max_depth = global_max_depth.load(Ordering::Relaxed);
        // The set of actions.
        let mut actions = Vec::new();
        // The fingerprints we've seen in this run, for preventing cycles, with where each was seen.
        let mut generated = HashMap::new();
        // Where the run's cycle starts, if it ends in one.
        let mut loop_start = None;
        let mut ebits = {
            let mut ebits = EventuallyBits::new();
            for (i, p) in context.properties.iter().enumerate() {
                if let Property {
                    expectation: Expectation::Eventually,
                    trigger: None,
                    ..
                } = p
                {
                    ebits.insert(i);
                }
            }
            ebits
        };
        if !model.within_boundary(&state) {
            return;
        }
        'outer: loop {
            if context.stopped() {
                return;
            }
            if action_path.len() - 1 > current_max_depth {
                let _ = global_max_depth.compare_exchange(
                    current_max_depth,
                    action_path.len() - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                current_max_depth = action_path.len() - 1;
            }
            if let Some(target_max_depth) = target_max_depth {
                if action_path.len() > target_max_depth.get() {
                    log::trace!(
                        "Skipping exploring more states as past max depth {}",
                        action_path.len() - 1
                    );
                    // return not break here as we do not know if this is terminal.
                    log::trace!("Reached max depth");
                    return;
                }
            }

            // check that we haven't already seen this state
            let seen = if let Some(representative) = symmetry {
                generated.insert(fingerprint(&representative(&state)), action_path.len() - 1)
            } else {
                generated.insert(fingerprint(&state), action_path.len() - 1)
            };
            if let Some(start) = seen {
                // found a loop, which with symmetry may return to an equivalent state instead
                log::trace!("Found a loop");
                // A leads-to condition that holds before its trigger in the cycle
                // will hold again after the trigger when the cycle repeats.
                if symmetry.is_none()
                    || !context.assuming.is_empty()
                    || ebits.iter().any(|i| properties[i].trigger.is_some())
                {
                    loop_start = Some(start);
                }
                break;
            }

            state_count.fetch_add(1, Ordering::Relaxed);

            if let Some(visitor) = visitor {
                visitor.visit(
                    model,
                    Path::from_action_indices(model, VecDeque::from(action_path.clone())),
                );
            }

            // Done if discoveries found for all properties.
            let mut is_awaiting_discoveries = properties.is_empty();
            for (i, property) in properties.iter().enumerate() {
                if discoveries.contains_key(property.name)
                    && (property.expectation == Expectation::Eventually)
                    && !ebits.contains(i)
                {
                    continue;
                }
                match property {
                    Property {
                        expectation: Expectation::Always,
                        condition: always,
                        ..
                    } => {
                        if !always(model, &state) {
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
                        if sometimes(model, &state) {
                            discoveries
                                .entry(property.name)
                                .or_insert_with(|| (action_path.clone(), None));
                        } else {
                            is_awaiting_discoveries = true;
                        }
                    }
                    Property {
                        expectation: Expectation::Reachable,
                        ..
                    } => {
                        // Only the BFS and DFS checkers check these.
                        is_awaiting_discoveries = true;
                    }
                    Property {
                        expectation: Expectation::Eventually,
                        condition: eventually,
                        trigger,
                        ..
                    } => {
                        // The checker early exits after finding discoveries for every property,
                        // and "eventually" property discoveries are only identified at terminal
                        // states, so if we are here it means we are still awaiting a corresponding
                        // discovery regardless of whether the eventually property is now satisfied
                        // (i.e. it might be falsifiable via a different path).
                        is_awaiting_discoveries = true;
                        if trigger.is_some_and(|t| t(model, &state)) {
                            ebits.insert(i);
                        }
                        if eventually(model, &state) {
                            ebits.remove(i);
                        }
                    }
                }
            }
            if !is_awaiting_discoveries {
                log::trace!("Found all discoveries");
                break;
            }

            // generate the possible next actions
            model.actions(&state, &mut actions);
            let mut indices: Vec<usize> = (0..actions.len()).collect();

            // generate the next state, repeatedly choosing an action until we get one or there are
            // no actions left to choose.
            loop {
                if actions.is_empty() {
                    // no actions to choose from
                    // break from the outer loop so that we still check eventually properties
                    log::trace!("No actions to choose from");
                    break 'outer;
                }

                // now pick one, noting its index among all the state's actions for the path
                let index = chooser.choose_action(&mut chooser_state, &state, &actions);
                let action = actions.swap_remove(index);
                let index = indices.swap_remove(index);

                // take the chosen action
                match model.next_state(&state, action) {
                    None => {
                        // this action was ignored, try and choose another
                        action_path.push(index);
                        log::trace!("No next state");
                    }
                    Some(next_state) if !model.within_boundary(&next_state) => continue,
                    Some(next_state) => {
                        action_path.push(index);
                        // now clear the actions for the next round
                        actions.clear();
                        state = next_state;
                        break;
                    }
                };
            }
        }
        // check the eventually properties, on a run that ends in a cycle only if it is fair
        let path = if let Some(start) = loop_start.filter(|_| !ebits.is_empty()) {
            let path =
                Path::from_action_indices(model, VecDeque::from(action_path.clone())).into_vec();
            if path[start].0 == state {
                Some(path)
            } else {
                // Only symmetry reduction allows us to treat distinct states
                // as equivalent. Fairness requires returning to the same state.
                if symmetry.is_none() || !context.assuming.is_empty() {
                    return;
                }

                // Only the symmetry representatives match. Check whether the
                // leads-to condition holds anywhere in the cycle without
                // marking the reported path as a loop.
                loop_start = None;
                for (i, p) in properties.iter().enumerate() {
                    if ebits.contains(i)
                        && p.trigger.is_some()
                        && path[start..].iter().any(|(s, _)| (p.condition)(model, s))
                    {
                        ebits.remove(i);
                    }
                }
                None
            }
        } else {
            None
        };
        for (i, property) in properties.iter().enumerate() {
            if ebits.contains(i) && path.as_ref().is_none_or(|p| falsifies(model, property, p)) {
                discoveries
                    .entry(property.name)
                    .or_insert_with(|| (action_path.clone(), loop_start));
            }
        }
    }
}

impl<M> Run<M> for SimulationRun<'_, M>
where
    M: Model,
    M::State: Hash,
{
    fn model(&self) -> &M {
        self.context.model
    }

    fn state_count(&self) -> usize {
        self.state_count.load(Ordering::Relaxed)
    }

    fn unique_state_count(&self) -> usize {
        // we do not keep track of all the states visited so can't provide an accurate unique state
        // count
        self.state_count.load(Ordering::Relaxed)
    }

    fn max_depth(&self) -> usize {
        self.max_depth.load(Ordering::Relaxed)
    }

    fn discoveries(&self) -> &DashMap<&'static str, Discovery> {
        &self.discoveries
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_util::linear_equation_solver::*;
    use crate::test_util::{Chain, dgraph::DGraph};
    use crate::{Fairness, PathRecorder, Progress, ProgressReporter, Report, Simulator};
    use std::ops::ControlFlow;
    use std::thread;
    use std::time::Duration;

    /// With this chooser, the simulator starts from the first initial state
    /// and always tries the first remaining action.
    #[derive(Clone)]
    struct ChooseFirst;

    impl<M: Model> Chooser<M> for ChooseFirst {
        type State = ();
        fn new_state(&self, _seed: u64) {}
        fn choose_initial_state(&self, _: &mut (), _: &[M::State]) -> usize {
            0
        }
        fn choose_action(&self, _: &mut (), _: &M::State, _: &[M::Action]) -> usize {
            0
        }
    }

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum ReplayAction {
        IgnoreFirst,
        IgnoreSecond,
        Advance,
        Finish,
    }
    use ReplayAction::{Advance, Finish, IgnoreFirst, IgnoreSecond};

    struct Ignores;

    impl Model for Ignores {
        type State = u8;
        type Action = ReplayAction;
        fn init_states(&self) -> Vec<u8> {
            vec![0]
        }
        fn actions(&self, state: &u8, actions: &mut Vec<Self::Action>) {
            if *state == 0 {
                actions.extend([IgnoreFirst, Advance, Finish]);
            }
        }
        fn next_state(&self, state: &u8, action: Self::Action) -> Option<u8> {
            match action {
                IgnoreFirst | IgnoreSecond => None,
                Advance => Some(state + 1),
                Finish => Some(state + 2),
            }
        }
        fn properties(&self) -> Vec<Property<Self>> {
            vec![Property::always("below 2", |_, state| *state < 2)]
        }
    }

    #[test]
    fn records_paths_that_replay_after_an_ignored_action() {
        // The simulator removes IgnoreFirst with swap_remove, moving Finish
        // to the front. Replay uses the model's full list, where Finish is
        // still last. The simulator used to record position 0 for both
        // attempts, so replay tried IgnoreFirst twice.
        let path = Simulator::default()
            .check(&Ignores, 0, ChooseFirst)
            .discovery("below 2")
            .unwrap();
        assert_eq!(path.into_actions(), vec![IgnoreFirst, Finish]);
    }

    #[test]
    fn can_discover_a_loop_that_never_satisfies_an_eventually_property() {
        let model = DGraph::with_property(Property::eventually("odd", |_, s| s % 2 == 1))
            .with_path(vec![0, 2, 4, 2]);
        let path = Simulator::default()
            .check(&model, 0, UniformChooser)
            .discovery("odd")
            .unwrap();
        assert_eq!(path.loop_start(), Some(1));
        assert_eq!(path.into_states(), vec![0, 2, 4, 2]);
    }

    #[test]
    fn can_discover_a_loop_after_a_leads_to_trigger() {
        let odd = || Property::leads_to("odd", |_, s| *s == 2, |_, s| s % 2 == 1);
        let model = DGraph::with_property(odd()).with_path(vec![1, 2, 4, 2]);
        let path = Simulator::default()
            .check(&model, 0, UniformChooser)
            .discovery("odd")
            .unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(1), vec![1, 2, 4, 2])
        );
        // The cycle passes 1 before reaching the trigger.
        Simulator::default()
            .target_state_count(1_000)
            .check(
                &DGraph::with_property(odd()).with_path(vec![0, 1, 2, 4, 0]),
                0,
                UniformChooser,
            )
            .assert_no_discovery("odd");
    }

    #[test]
    fn symmetry_checks_the_entire_leads_to_cycle() {
        let check = |states| {
            Simulator::default()
                .symmetry_fn(|s| *s)
                .target_state_count(10)
                .check(
                    &DGraph::with_property(Property::leads_to(
                        "answer",
                        |_, s| *s == 2,
                        |_, s| *s == 1,
                    ))
                    .with_path(states),
                    0,
                    ChooseFirst,
                )
                .discovery("answer")
        };
        // Each request at 2 is answered at 1 on the next lap.
        assert!(check(vec![0, 1, 2, 0]).is_none());
        // An answer in the prefix alone does not satisfy a recurring request.
        let path = check(vec![1, 2, 0, 2]).unwrap();
        assert_eq!(path.loop_start(), Some(1));
        assert_eq!(path.into_states(), vec![1, 2, 0, 2]);
    }

    #[test]
    fn a_response_before_the_trigger_counts_on_a_reduced_cycle() {
        // States 0 and 3 are interchangeable. Both lead to the response at 1.
        Simulator::default()
            .symmetry_fn(|s| s % 3)
            .target_state_count(10)
            .check(
                &DGraph::with_property(Property::leads_to(
                    "answer",
                    |_, s| *s == 2,
                    |_, s| *s == 1,
                ))
                .with_path(vec![0, 1, 2, 3, 1]),
                0,
                ChooseFirst,
            )
            .assert_no_discovery("answer");
    }

    #[test]
    fn a_pending_trigger_does_not_hide_an_independent_eventually_failure() {
        // The representative repeats at 2, before the concrete cycle closes.
        let model = DGraph::with_properties(vec![
            Property::eventually("odd", |_, s| s % 2 == 1),
            Property::leads_to("response", |_, _| true, |_, s| s % 2 == 1),
        ])
        .with_path(vec![0, 2, 0]);
        let report = Simulator::default()
            .symmetry_fn(|s| s % 2)
            .target_state_count(10)
            .check(&model, 0, ChooseFirst);
        assert_eq!(report.assert_any_discovery("odd").loop_start(), None);
        assert_eq!(report.assert_any_discovery("response").loop_start(), None);
    }

    #[test]
    fn ignores_loops_that_are_unfair() {
        // 0 and 2 cycle, and both can take the fair move to 1.
        Simulator::default()
            .target_state_count(1_000)
            .check(
                &DGraph::with_property(Property::eventually("odd", |_, s| s % 2 == 1))
                    .with_path(vec![0, 2, 0, 1])
                    .with_path(vec![2, 1])
                    .with_fairness(|_, a| *a == 1),
                0,
                UniformChooser,
            )
            .assert_no_discovery("odd");
    }

    #[test]
    fn symmetry_does_not_bypass_fairness() {
        // Identity symmetry must give the same result as no reduction.
        Simulator::default()
            .symmetry_fn(|s| *s)
            .target_state_count(10)
            .check(
                &DGraph::with_property(Property::eventually("done", |_, s| *s == 1))
                    .with_path(vec![0, 0, 1])
                    .with_fairness(|_, a| *a == 1),
                0,
                ChooseFirst,
            )
            .assert_no_discovery("done");
    }

    #[test]
    fn equivalent_states_alone_do_not_establish_a_fair_cycle() {
        // 0 and 2 are interchangeable. The move to 3 stays enabled at both.
        Simulator::default()
            .symmetry_fn(|s| s % 2)
            .target_state_count(10)
            .check(
                &DGraph::with_property(Property::eventually("done", |_, s| *s == 3))
                    .with_path(vec![0, 2, 0, 3])
                    .with_path(vec![2, 3])
                    .with_fairness(|_, a| *a == 3),
                0,
                ChooseFirst,
            )
            .assert_no_discovery("done");
    }

    // From 0, action 0 loops, 1 finishes, 2 leaves the boundary and 3 is ignored.
    struct FairRun(&'static [u8]);

    impl Model for FairRun {
        type State = u8;
        type Action = u8;

        fn init_states(&self) -> Vec<u8> {
            vec![0]
        }

        fn actions(&self, s: &u8, actions: &mut Vec<u8>) {
            if *s == 0 {
                actions.extend_from_slice(self.0);
            }
        }

        fn next_state(&self, _: &u8, a: u8) -> Option<u8> {
            (a != 3).then_some(a)
        }

        fn within_boundary(&self, s: &u8) -> bool {
            *s != 2
        }

        fn fairness(&self) -> Vec<Fairness<Self>> {
            vec![Fairness::weak(|_, a| *a == 1 || *a == 3)]
        }

        fn properties(&self) -> Vec<Property<Self>> {
            vec![Property::eventually("done", |_, s| *s == 1)]
        }
    }

    #[test]
    fn ignored_attempt_does_not_satisfy_fairness() {
        // The chooser tries 3, then 0. The enabled move to 1 is never taken.
        Simulator::default()
            .target_state_count(10)
            .check(&FairRun(&[3, 1, 0]), 0, ChooseFirst)
            .assert_no_discovery("done");
    }

    #[test]
    fn simulation_only_uses_in_bounds_successors() {
        Simulator::default()
            .target_state_count(10)
            .check(&FairRun(&[2, 1]), 0, ChooseFirst)
            .assert_no_discovery("done");
        // No in-bounds successor means the initial state itself is terminal.
        Simulator::default()
            .target_state_count(10)
            .check(&FairRun(&[2]), 0, ChooseFirst)
            .assert_discovery("done", vec![]);
    }

    #[test]
    fn symmetry_preserves_a_concrete_fair_loop() {
        let model = FairRun(&[0]);
        let path = Simulator::default()
            .symmetry_fn(|s| *s)
            .target_state_count(10)
            .check(&model, 0, ChooseFirst)
            .assert_any_discovery("done");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.into_states(), vec![0, 0]);
    }

    #[test]
    fn visitor_and_discovery_replay_after_two_ignored_actions() {
        struct IgnoresTwoActions;
        impl Model for IgnoresTwoActions {
            type State = u8;
            type Action = ReplayAction;
            fn init_states(&self) -> Vec<u8> {
                vec![0]
            }
            fn actions(&self, _state: &u8, actions: &mut Vec<Self::Action>) {
                // With ChooseFirst and swap_remove, the simulator tries
                // IgnoreFirst, IgnoreSecond, then Finish.
                actions.extend([IgnoreFirst, Advance, Finish, IgnoreSecond]);
            }
            fn next_state(&self, _state: &u8, action: Self::Action) -> Option<u8> {
                match action {
                    IgnoreFirst | IgnoreSecond => None,
                    Advance => Some(1),
                    Finish => Some(2),
                }
            }
            fn properties(&self) -> Vec<Property<Self>> {
                vec![Property::sometimes("done", |_, state| *state == 2)]
            }
        }

        let (visitor, paths) = PathRecorder::new_with_accessor();
        let report =
            Simulator::default()
                .visitor(visitor)
                .check(&IgnoresTwoActions, 0, ChooseFirst);
        let path = report.discovery("done").unwrap();
        assert!(paths().contains(&path));
        assert_eq!(*path.last_state(), 2);
        assert_eq!(path.encode(&IgnoresTwoActions), "0/0/3/2");
        assert_eq!(path.into_actions(), [IgnoreFirst, IgnoreSecond, Finish]);
    }

    #[test]
    fn can_complete_by_eliminating_properties() {
        let model = LinearEquation { a: 2, b: 10, c: 14 };
        let report = Simulator::default().check(&model, 0, UniformChooser);
        report.assert_properties();

        report.assert_discovery(
            "solvable",
            vec![Guess::IncreaseX, Guess::IncreaseY, Guess::IncreaseX],
        );
    }

    #[test]
    fn cancellation_calls_finish_once_on_the_calling_thread() {
        struct Stop<'a>(&'a mut usize, thread::ThreadId);
        impl ProgressReporter<Chain<'static>> for Stop<'_> {
            fn progress(&mut self, _: &Progress<'_, Chain<'static>>) -> ControlFlow<()> {
                ControlFlow::Break(())
            }

            fn finish(&mut self, report: &Report<'_, Chain<'static>>) {
                assert_eq!(thread::current().id(), self.1);
                assert!(report.was_cancelled());
                *self.0 += 1;
            }
        }
        let model = Chain {
            limit: &usize::MAX,
            properties: vec![],
        };
        let mut calls = 0;
        let report = Simulator::default().check_with_reporter(
            &model,
            42,
            UniformChooser,
            Stop(&mut calls, thread::current().id()),
        );
        assert!(report.was_cancelled());
        assert_eq!(calls, 1);
    }

    #[test]
    fn simulation_timeout_does_not_cause_an_eventuality_violation() {
        let model = Chain {
            limit: &usize::MAX,
            properties: vec![Property::eventually("finish", |_, _| false)],
        };
        let report = Simulator::default()
            .timeout(Duration::from_millis(25))
            .check(&model, 0, UniformChooser);
        assert!(report.was_cancelled());
        assert!(report.discovery("finish").is_none());
    }
}

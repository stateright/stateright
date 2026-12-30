//! Private module for selective re-export.

use crate::checker::{CheckContext, Discovery, Expectation, Path, Run, StopReason, falsifies};
use crate::{CheckerVisitor, Model, Property, fingerprint};
use dashmap::DashMap;
use rand::RngExt;
use rand::SeedableRng;
use rand::rngs::StdRng;
use std::collections::HashMap;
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

pub(crate) struct SimulationRun {
    state_count: Arc<AtomicUsize>,
    max_depth: Arc<AtomicUsize>,
    discoveries: Arc<DashMap<&'static str, Discovery>>,
}

impl SimulationRun {
    /// Start the simulation workers.
    ///
    /// `seed` is the seed for the random selection of actions between states.
    /// It is passed straight through to the first trace on the first thread to allow for
    /// reproducibility. For other threads and traces it is regenerated using a [`StdRng`].
    pub(crate) fn spawn<'s, M, C: Chooser<M>>(
        workers: &mut super::WorkerGroup<'_, 's>,
        options: &super::Options<M>,
        context: &'s CheckContext<'_, '_, M>,
        seed: u64,
        chooser: C,
    ) -> Self
    where
        M: Model + Send + Sync + 's,
        M::State: Hash + Send + Clone + PartialEq + 's,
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
                    if let Some(reason) = context.shutdown.interruption() {
                        context.skip(reason);
                        log::debug!("{t}: Got shutdown signal.");
                        break;
                    }

                    let initial_states = context.model.init_states();
                    if initial_states.is_empty() {
                        // With no initial states, there are no counterexamples
                        // to `eventually` properties.
                        let mut temporal = context.temporal.lock();
                        for p in context.spec.properties {
                            if p.expectation == Expectation::Eventually {
                                temporal.insert(p.name, Ok(()));
                            }
                        }
                        return;
                    }
                    Self::check_trace_from_initial(
                        context,
                        initial_states,
                        seed,
                        &chooser,
                        &state_count,
                        &discoveries,
                        &visitor,
                        target_max_depth,
                        target_state_count,
                        &max_depth,
                        symmetry,
                    );

                    if context.shutdown.stopped() {
                        continue;
                    }
                    if target_state_count
                        .is_some_and(|t| t.get() <= state_count.load(Ordering::Relaxed))
                    {
                        context.skip(StopReason::StateLimit);
                        return;
                    }
                    if context.spec.properties.is_empty() {
                        if target_state_count.is_none() {
                            context.skip(StopReason::Simulation);
                            return;
                        }
                    } else if finish_when.matches(
                        &discoveries.iter().map(|r| *r.key()).collect(),
                        context.spec.properties,
                    ) {
                        context.skip(StopReason::FinishWhen);
                        return;
                    }

                    seed = rng.random();
                    log::trace!("{t}: Generated new thread seed={seed}");
                }
            });
        }
        SimulationRun {
            state_count,
            max_depth,
            discoveries,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::type_complexity)]
    fn check_trace_from_initial<M: Model, C: Chooser<M>>(
        context: &CheckContext<'_, '_, M>,
        initial_states: Vec<M::State>,
        seed: u64,
        chooser: &C,
        state_count: &AtomicUsize,
        discoveries: &DashMap<&'static str, Discovery>,
        visitor: &Option<Arc<dyn CheckerVisitor<M> + Send + Sync>>,
        target_max_depth: Option<NonZeroUsize>,
        target_state_count: Option<NonZeroUsize>,
        global_max_depth: &AtomicUsize,
        symmetry: Option<fn(&M::State) -> M::State>,
    ) where
        M::State: Hash + Clone + PartialEq,
    {
        let model = context.model;
        let properties = context.spec.properties;
        let assuming = context.spec.assuming;

        let mut chooser_state = chooser.new_state(seed);

        let mut action_path = Vec::new();
        let mut state = {
            let index = chooser.choose_initial_state(&mut chooser_state, &initial_states);
            action_path.push(index);
            initial_states.into_iter().nth(index).unwrap()
        };

        let mut current_max_depth = global_max_depth.load(Ordering::Relaxed);
        // The set of actions.
        let mut actions = Vec::new();
        let mut indices = Vec::new();
        // The fingerprints we've seen in this run, for preventing cycles, with where each was seen.
        let mut generated = HashMap::new();
        // Where the run's cycle starts, if it ends in one.
        let mut loop_start = None;
        let mut ebits = {
            let mut ebits = EventuallyBits::new();
            for (i, p) in properties.iter().enumerate() {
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
        'outer: loop {
            if context.shutdown.stopped()
                || target_state_count
                    .is_some_and(|limit| state_count.load(Ordering::Relaxed) >= limit.get())
            {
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
                    if properties.is_empty() && target_state_count.is_none() {
                        context.skip(StopReason::DepthLimit);
                    }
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
                    || !assuming.is_empty()
                    || ebits.iter().any(|i| properties[i].trigger.is_some())
                {
                    loop_start = Some(start);
                }
                break;
            }

            state_count.fetch_add(1, Ordering::Relaxed);

            if let Some(visitor) = visitor {
                visitor.visit(model, Path::from_action_indices(model, &action_path));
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
                        expectation: Expectation::Reachable,
                        ..
                    } => {
                        unreachable!("Simulator rejects always_reachable before starting workers")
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
                        if trigger.is_some_and(|t| t(&state)) {
                            ebits.insert(i);
                        }
                        if eventually(&state) {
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
            indices.clear();
            indices.extend(0..actions.len());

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
                match model.next_state(&state, &action) {
                    None => {
                        log::trace!("No next state");
                    }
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
            let path = Path::from_action_indices(model, &action_path).into_vec();
            if path[start].0 == state {
                Some(path)
            } else {
                // Only symmetry reduction allows us to treat distinct states
                // as equivalent. Fairness requires returning to the same state.
                if symmetry.is_none() || !assuming.is_empty() {
                    return;
                }

                // Only the symmetry representatives match. Check whether the
                // leads-to condition holds anywhere in the cycle without
                // marking the reported path as a loop.
                loop_start = None;
                for (i, p) in properties.iter().enumerate() {
                    if ebits.contains(i)
                        && p.trigger.is_some()
                        && path[start..].iter().any(|(s, _)| (p.condition)(s))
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
            if ebits.contains(i)
                && path
                    .as_ref()
                    .is_none_or(|p| falsifies(model, assuming, property, p))
            {
                discoveries
                    .entry(property.name)
                    .or_insert_with(|| (action_path.clone(), loop_start));
            }
        }
    }
}

impl Run for SimulationRun {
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
    use crate::test_util::Chain;
    use crate::test_util::dgraph::DGraph;
    use crate::test_util::linear_equation_solver::*;
    use crate::{
        Fairness, PathRecorder, ProgressReporter, Report, Simulator, Specification, StateRecorder,
        Status, Verdict, restrict,
    };
    use std::{ops::ControlFlow, thread, time::Duration};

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

    struct ReplayRun(&'static [ReplayAction]);

    impl Model for ReplayRun {
        type State = u8;
        type Action = ReplayAction;
        fn init_states(&self) -> Vec<u8> {
            vec![0]
        }
        fn actions(&self, state: &u8, actions: &mut Vec<Self::Action>) {
            if *state == 0 {
                actions.extend_from_slice(self.0);
            }
        }
        fn next_state(&self, state: &u8, action: &Self::Action) -> Option<u8> {
            match action {
                IgnoreFirst | IgnoreSecond => None,
                Advance => Some(state + 1),
                Finish => Some(state + 2),
            }
        }
    }

    #[test]
    fn records_paths_that_replay_after_an_ignored_action() {
        // IgnoreFirst is rejected, so it shouldn't appear in the path.
        // Removing it with swap_remove moves Finish to the front, but
        // replay still needs its original index (2).
        let model = ReplayRun(&[IgnoreFirst, Advance, Finish]);
        let report = Simulator::default().check(
            &model,
            &Specification::new(&[Property::always("below 2", &|state| *state < 2)]),
            0,
            ChooseFirst,
        );
        let path = report.assert_any_discovery("below 2");
        assert_eq!(Path::try_from_indices(&model, [0, 2]).as_ref(), Some(path));
        assert!(Path::try_from_indices(&model, [0, 0, 2]).is_none());
        assert_eq!(path.encode(&model), "0/2");
        assert_eq!(path.actions().copied().collect::<Vec<_>>(), vec![Finish]);
    }

    #[test]
    fn can_discover_a_loop_that_never_satisfies_an_eventually_property() {
        let graph = DGraph::default().with_path(vec![0, 2, 4, 2]);
        let report = Simulator::default().check(
            &graph,
            &Specification::new(&[Property::eventually("odd", &|s| s % 2 == 1)]),
            0,
            UniformChooser,
        );
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(1));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 2, 4, 2]);
    }

    #[test]
    #[should_panic(expected = "Cannot verify \"zero\": always_reachable requires BFS or DFS")]
    fn simulation_rejects_always_reachable_properties() {
        Simulator::default().target_state_count(4).check(
            &DGraph::default().with_path(vec![0, 1]),
            &Specification::new(&[Property::always_reachable("zero", &|s| *s == 0)]),
            0,
            UniformChooser,
        );
    }

    #[test]
    #[should_panic(expected = "Cannot verify \"zero\": always_reachable requires BFS or DFS")]
    fn rejects_a_mixed_specification_before_visiting_or_reporting() {
        let properties = [
            Property::sometimes("initial", &|s| *s == 0),
            Property::always_reachable("zero", &|s| *s == 0),
        ];
        Simulator::default()
            .visitor(|_: Path<u8, u8>| panic!("unexpected visit"))
            .check_with_reporter(
                &DGraph::default().with_path(vec![0, 1]),
                &Specification::new(&properties),
                0,
                UniformChooser,
                |_: &Report<'_, DGraph>| panic!("unexpected progress update"),
            );
    }

    const ANSWER: Specification<u8, u8> =
        Specification::new(&[Property::leads_to("answer", &|s| *s == 2, &|s| *s == 1)]);

    #[test]
    fn detects_a_leads_to_violation_when_the_response_precedes_the_cycle() {
        let graph = DGraph::default().with_path(vec![1, 2, 4, 2]);
        for simulator in [
            Simulator::default(),
            Simulator::<DGraph>::default().symmetry_fn(|s| *s),
        ] {
            let report = simulator
                .target_state_count(4)
                .check(&graph, &ANSWER, 0, ChooseFirst);
            assert_eq!(report.verdict("answer"), Verdict::Violated);
            let path = report.assert_any_discovery("answer");
            assert_eq!(path.loop_start(), Some(1));
            assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![1, 2, 4, 2]);
        }
    }

    #[test]
    fn finds_no_leads_to_violation_when_the_response_recurs_in_the_cycle() {
        let graph = DGraph::default().with_path(vec![0, 1, 2, 4, 0]);
        for simulator in [
            Simulator::default(),
            Simulator::<DGraph>::default().symmetry_fn(|s| *s),
        ] {
            let (visitor, visited) = StateRecorder::new_with_accessor();
            let report = simulator.visitor(visitor).target_state_count(5).check(
                &graph,
                &ANSWER,
                0,
                ChooseFirst,
            );
            // The closing state is not visited again. The last 0 starts the next run.
            assert_eq!(visited(), vec![0, 1, 2, 4, 0]);
            assert_eq!(report.verdict("answer"), Verdict::Unknown);
        }
    }

    #[test]
    fn checks_leads_to_on_symmetry_reduced_cycles() {
        // States 0 and 3 are interchangeable. Only the first cycle includes 1.
        let simulator = Simulator::<DGraph>::default()
            .symmetry_fn(|s| s % 3)
            .target_state_count(5);
        let graph = DGraph::default().with_path(vec![0, 1, 2, 3, 1]);
        let report = simulator.check(&graph, &ANSWER, 0, ChooseFirst);
        assert_eq!(report.verdict("answer"), Verdict::Unknown);

        let graph = DGraph::default().with_path(vec![1, 0, 2, 3, 2]);
        let report = simulator.check(&graph, &ANSWER, 0, ChooseFirst);
        assert_eq!(report.verdict("answer"), Verdict::Violated);
        let path = report.assert_any_discovery("answer");
        assert_eq!(path.loop_start(), None);
        assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![1, 0, 2, 3]);
    }

    #[test]
    fn detects_both_leads_to_and_eventually_violations() {
        // The representative repeats at 2, before the concrete cycle closes.
        let graph = DGraph::default().with_path(vec![0, 2, 0]);
        let report = Simulator::default()
            .symmetry_fn(|s| s % 2)
            .target_state_count(10)
            .check(
                &graph,
                &Specification::new(&[
                    Property::eventually("odd", &|s| s % 2 == 1),
                    Property::leads_to("response", &|_| true, &|s| s % 2 == 1),
                ]),
                0,
                ChooseFirst,
            );
        assert_eq!(report.assert_any_discovery("odd").loop_start(), None);
        assert_eq!(report.assert_any_discovery("response").loop_start(), None);
    }

    #[test]
    fn ignores_unfair_loops_with_and_without_identity_symmetry() {
        // ChooseFirst cycles between 0 and 2, ignoring the enabled move to 3.
        let graph = DGraph::default()
            .with_path(vec![0, 2, 0, 3])
            .with_path(vec![2, 3]);
        let properties = [Property::eventually("done", &|s| *s == 3)];
        for simulator in [
            Simulator::default(),
            Simulator::<DGraph>::default().symmetry_fn(|s| *s),
        ] {
            let simulator = simulator.target_state_count(3);
            let report = simulator.check(&graph, &Specification::new(&properties), 0, ChooseFirst);
            assert_eq!(report.verdict("done"), Verdict::Violated);
            let path = report.assert_any_discovery("done");
            assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 2, 0]);

            let spec = Specification {
                properties: &properties,
                assuming: &[Fairness::weak(&|a| *a == 3)],
            };
            let report = simulator.check(&graph, &spec, 0, ChooseFirst);
            assert_eq!(report.verdict("done"), Verdict::Unknown);
        }
    }

    #[test]
    fn equivalent_states_alone_do_not_establish_a_fair_cycle() {
        let graph = DGraph::default().with_path(vec![0, 2, 0]);
        let spec = Specification {
            properties: &[Property::eventually("odd", &|s| s % 2 == 1)],
            assuming: &[Fairness::weak(&|a| a % 2 == 0)],
        };
        // The representative repeats at 2, before the concrete return to 0.
        let report = Simulator::default()
            .symmetry_fn(|s| s % 2)
            .target_state_count(3)
            .check(&graph, &spec, 0, ChooseFirst);
        assert_eq!(report.verdict("odd"), Verdict::Unknown);

        let report =
            Simulator::default()
                .target_state_count(3)
                .check(&graph, &spec, 0, ChooseFirst);
        assert_eq!(report.verdict("odd"), Verdict::Violated);
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 2, 0]);
    }

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum FairAction {
        Loop,
        FairLoop,
        Complete,
        Leave,
        Ignore,
    }
    use FairAction::{Complete, FairLoop, Ignore, Leave, Loop};

    const FAIR: Specification<'static, 'static, u8, FairAction> = Specification {
        properties: &[Property::eventually("done", &|s| *s == 1)],
        assuming: &[Fairness::weak(&|a| {
            matches!(a, Complete | Ignore | FairLoop)
        })],
    };
    struct FairRun(&'static [FairAction]);

    impl Model for FairRun {
        type State = u8;
        type Action = FairAction;

        fn init_states(&self) -> Vec<u8> {
            vec![0]
        }

        fn actions(&self, s: &u8, actions: &mut Vec<FairAction>) {
            if *s == 0 {
                actions.extend_from_slice(self.0);
            }
        }

        fn next_state(&self, _: &u8, action: &FairAction) -> Option<u8> {
            match action {
                Loop | FairLoop => Some(0),
                Complete => Some(1),
                Leave => Some(2),
                Ignore => None,
            }
        }
    }

    #[test]
    fn ignored_attempt_does_not_satisfy_fairness() {
        // Rejecting Ignore moves Loop ahead of Complete. The chooser keeps
        // taking Loop even though Complete remains enabled.
        assert_eq!(
            Simulator::default()
                .target_state_count(10)
                .check(&FairRun(&[Ignore, Complete, Loop]), &FAIR, 0, ChooseFirst)
                .verdict("done"),
            Verdict::Unknown
        );
    }

    #[test]
    fn a_fair_self_loop_can_violate_eventually_done() {
        let report = Simulator::default().target_state_count(3).check(
            &FairRun(&[FairLoop, Complete]),
            &FAIR,
            0,
            ChooseFirst,
        );
        assert_eq!(report.verdict("done"), Verdict::Violated);
        report.assert_discovery("done", vec![FairLoop]);
    }

    #[test]
    fn simulation_skips_excluded_successors() {
        let (visitor, visited) = StateRecorder::new_with_accessor();
        let model = restrict(&FairRun(&[Leave, Complete]), |s| *s != 2);
        let report = Simulator::default()
            .visitor(visitor)
            .target_state_count(2)
            .check(&model, &FAIR, 0, ChooseFirst);
        assert_eq!(visited(), vec![0, 1]);
        assert_eq!(report.verdict("done"), Verdict::Unknown);
    }

    #[test]
    fn excluding_the_only_successor_makes_the_initial_state_terminal() {
        let model = restrict(&FairRun(&[Leave]), |s| *s != 2);
        let report =
            Simulator::default()
                .target_state_count(2)
                .check(&model, &FAIR, 0, ChooseFirst);
        assert_eq!(report.verdict("done"), Verdict::Violated);
        report.assert_discovery("done", vec![]);
    }

    #[test]
    fn simulation_stops_at_the_initial_state_if_no_action_is_enabled() {
        let report = Simulator::default().target_state_count(2).check(
            &FairRun(&[Ignore, Ignore]),
            &FAIR,
            0,
            ChooseFirst,
        );
        let path = report.assert_any_discovery("done");
        assert_eq!(report.encode_discovery("done").as_deref(), Some("0"));
        assert_eq!(path.loop_start(), None);
        assert_eq!(report.max_depth(), 0);
    }

    #[test]
    fn simulation_records_which_self_loop_was_taken() {
        // Removing Ignore swaps FairLoop into the first slot. Replay
        // must use its original index (3), even though Loop also returns to 0.
        let report = Simulator::default().target_state_count(2).check(
            &FairRun(&[Ignore, Loop, Complete, FairLoop]),
            &FAIR,
            0,
            ChooseFirst,
        );
        let path = report.assert_any_discovery("done");
        assert_eq!(report.encode_discovery("done").as_deref(), Some("0/3"));
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.actions().copied().collect::<Vec<_>>(), [FairLoop]);
    }

    #[test]
    fn symmetry_preserves_a_concrete_fair_loop() {
        let report = Simulator::default()
            .symmetry_fn(|s| *s)
            .target_state_count(10)
            .check(&FairRun(&[Loop]), &FAIR, 0, ChooseFirst);
        let path = report.assert_any_discovery("done");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 0]);
    }

    #[test]
    fn ignored_actions_do_not_count_toward_the_depth_limit() {
        // With ChooseFirst and swap_remove, the simulator tries
        // IgnoreFirst, IgnoreSecond, then Finish.
        let model = ReplayRun(&[IgnoreFirst, Advance, Finish, IgnoreSecond]);
        let (visitor, paths) = PathRecorder::new_with_accessor();
        let report = Simulator::default()
            .visitor(visitor)
            .target_max_depth(2)
            .target_state_count(4)
            .check(
                &model,
                &Specification::new(&[Property::sometimes("done", &|state| *state == 2)]),
                0,
                ChooseFirst,
            );
        let path = report.discovery("done").unwrap();
        assert_eq!(report.max_depth(), 1);
        assert_eq!(*path.last_state(), 2);
        assert_eq!(report.encode_discovery("done").as_deref(), Some("0/2"));
        assert_eq!(paths().get(path).unwrap().encode(&model), "0/2");
        assert_eq!(path.actions().copied().collect::<Vec<_>>(), [Finish]);
    }

    #[test]
    fn can_complete_by_eliminating_properties() {
        let report = Simulator::default().check(
            &Grid,
            &Specification::new(&[solvable::<2, 10, 14>()]),
            0,
            UniformChooser,
        );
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
            fn progress(&mut self, _: &Report<'_, Chain<'static>>) -> ControlFlow<()> {
                ControlFlow::Break(())
            }

            fn finish(&mut self, report: &Report<'_, Chain<'static>>) {
                assert_eq!(thread::current().id(), self.1);
                assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
                *self.0 += 1;
            }
        }
        let model = Chain { limit: &usize::MAX };
        let mut calls = 0;
        let report = Simulator::default().check_with_reporter(
            &model,
            &Specification::new(&[]),
            42,
            UniformChooser,
            Stop(&mut calls, thread::current().id()),
        );
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
        assert_eq!(calls, 1);
    }

    #[test]
    fn simulation_timeout_does_not_cause_an_eventuality_violation() {
        let model = Chain { limit: &usize::MAX };
        let report = Simulator::default()
            .timeout(Duration::from_millis(25))
            .check(
                &model,
                &Specification::new(&[Property::eventually("finish", &|_| false)]),
                0,
                UniformChooser,
            );
        assert_eq!(report.status(), Status::Incomplete(StopReason::Timeout));
        assert!(report.discovery("finish").is_none());
    }
}

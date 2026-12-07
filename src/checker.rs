//! Private module for selective re-export.

mod bfs;
mod dfs;
mod explorer;
mod liveness;
mod on_demand;
mod path;
mod representative;
mod rewrite;
mod rewrite_plan;
mod simulation;
mod visitor;

use crate::has_discoveries::HasDiscoveries;
use crate::report::{ReportData, ReportDiscovery, Reporter};
use crate::{Expectation, Fingerprint, Model, Property};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use path::*;
pub use representative::*;
pub use rewrite::*;
pub use rewrite_plan::*;
pub use simulation::{Chooser, UniformChooser};
pub use visitor::*;

#[derive(Clone, Copy)]
pub(crate) enum ControlFlow {
    CheckFingerprint(Fingerprint),
    RunToCompletion,
}

/// The classification of a property discovery.
pub enum DiscoveryClassification {
    /// An example has been found.
    Example,
    /// A counterexample has been found.
    Counterexample,
}

impl Display for DiscoveryClassification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscoveryClassification::Example => write!(f, "example"),
            DiscoveryClassification::Counterexample => write!(f, "counterexample"),
        }
    }
}

/// A [`Model`] [`Checker`] builder. Instantiable via the [`Model::checker`] method.
///
/// # Example
///
/// ```
/// # use stateright::*; let model = ();
/// model.checker().threads(4).spawn_dfs().join().assert_properties();
/// ```
#[must_use = "This code constructs a builder, not a checker. \
              Consider calling spawn_bfs() or spawn_dfs()."]
pub struct CheckerBuilder<M: Model> {
    model: M,
    #[allow(clippy::type_complexity)]
    symmetry: Option<fn(&M::State) -> M::State>,
    target_state_count: Option<NonZeroUsize>,
    target_max_depth: Option<NonZeroUsize>,
    thread_count: usize,
    visitor: Option<Box<dyn CheckerVisitor<M> + Send + Sync>>,
    finish_when: HasDiscoveries,
    timeout: Option<Duration>,
}
impl<M: Model> CheckerBuilder<M> {
    pub(crate) fn new(model: M) -> Self {
        Self {
            model,
            target_state_count: None,
            target_max_depth: None,
            symmetry: None,
            thread_count: 1,
            visitor: None,
            finish_when: HasDiscoveries::All,
            timeout: None,
        }
    }

    #[allow(clippy::doc_overindented_list_items)]
    /// Starts a web service for interactively exploring a model ([demo](http://demo.stateright.rs:3000/)).
    ///
    /// ![Stateright Explorer screenshot](https://raw.githubusercontent.com/stateright/stateright/master/explorer.png)
    ///
    /// # Example
    ///
    /// ```no_run
    /// use stateright::{Checker, Model};
    ///
    /// #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    /// enum FizzBuzzAction { Fizz, Buzz, FizzBuzz }
    /// #[derive(Clone)]
    /// struct FizzBuzzModel { max: usize }
    ///
    /// impl Model for FizzBuzzModel {
    ///     type State = Vec<(usize, Option<FizzBuzzAction>)>;
    ///     type Action = Option<FizzBuzzAction>;
    ///     fn init_states(&self) -> Vec<Self::State> {
    ///         vec![Vec::new()]
    ///     }
    ///     fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
    ///         actions.push(
    ///             if state.len() % 15 == 0 {
    ///                 Some(FizzBuzzAction::FizzBuzz)
    ///             } else if state.len() % 5 == 0 {
    ///                 Some(FizzBuzzAction::Buzz)
    ///             } else if state.len() % 3 == 0 {
    ///                 Some(FizzBuzzAction::Fizz)
    ///             } else {
    ///                 None
    ///             });
    ///     }
    ///     fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
    ///         let mut state = state.clone();
    ///         state.push((state.len(), action));
    ///         Some(state)
    ///     }
    ///     fn within_boundary(&self, state: &Self::State) -> bool {
    ///         state.len() <= self.max
    ///     }
    /// }
    ///
    /// let _ = FizzBuzzModel { max: 30 }.checker().serve("localhost:3000");
    /// ```
    ///
    /// # API
    ///
    /// - `GET /` returns a web browser UI as HTML.
    /// - `GET /.status` returns information about the model checker status.
    /// - `GET /.states` returns available initial states and their indices.
    /// - `GET /.states/{init_state_index}/{action_index1}/{action_index2}/...` follows the specified
    ///    path of action indices and returns available actions with resulting states and their indices.
    /// - `GET /.states/.../{invalid-index}` returns 404.
    pub fn serve(self, addresses: impl std::net::ToSocketAddrs) -> std::sync::Arc<impl Checker<M>>
    where
        M: 'static + Model + Send + Sync,
        M::Action: Debug + Send + Sync + Clone + PartialEq,
        M::State: Debug + Hash + Send + Sync + Clone + PartialEq,
    {
        explorer::serve(self, addresses)
    }

    /// Spawns a breadth-first search model checker. This traversal strategy uses more memory than
    /// [`CheckerBuilder::spawn_dfs`] but will find the shortest [`Path`] to each discovery if
    /// checking is single threaded (the default behavior, which [`CheckerBuilder::threads`]
    /// overrides).
    ///
    /// This call does not block the current thread. Call [`Checker::join`] to block until checking
    /// completes.
    #[must_use = "Checkers run on background threads. \
                  Consider calling join() or report(...), for example."]
    pub fn spawn_bfs(self) -> impl Checker<M>
    where
        M: Model + Send + Sync + 'static,
        M::State: Hash + Send + Sync + Clone + PartialEq + 'static,
        M::Action: Clone + PartialEq,
    {
        bfs::BfsChecker::spawn(self)
    }

    /// Spawns an on-demand model checker. This traversal strategy doesn't compute any states until
    /// it is asked to, useful for lightweight exploration. Internally the exploration strategy is
    /// very similar to that of [`CheckerBuilder::spawn_bfs`].
    ///
    /// This call does not block the current thread. Call [`Checker::join`] to block until checking
    /// completes.
    #[must_use = "Checkers run on background threads. \
                  Consider calling join() or report(...), for example."]
    pub fn spawn_on_demand(self) -> impl Checker<M>
    where
        M: Model + Send + Sync + 'static,
        M::State: Hash + Send + Sync + Clone + PartialEq + 'static,
        M::Action: Clone + PartialEq,
    {
        on_demand::OnDemandChecker::spawn(self)
    }

    /// Spawns a depth-first search model checker. This traversal strategy uses dramatically less
    /// memory than [`CheckerBuilder::spawn_bfs`] at the cost of not finding the shortest [`Path`]
    /// to each discovery.
    ///
    /// This call does not block the current thread. Call [`Checker::join`] to block until
    /// checking completes.
    #[must_use = "Checkers run on background threads. \
                  Consider calling join() or report(...), for example."]
    pub fn spawn_dfs(self) -> impl Checker<M>
    where
        M: Model + Send + Sync + 'static,
        M::State: Hash + Send + Sync + Clone + PartialEq + 'static,
        M::Action: Clone + PartialEq,
    {
        dfs::DfsChecker::spawn(self)
    }

    /// Spawns a simulation model checker. This repeatedly traverses the model from initial states
    /// to a terminal state. This aims to provide faster coverage of deep states for models that
    /// cannot practically be checked exhaustively.
    ///
    /// This call does not block the current thread. Call [`Checker::join`] to block until
    /// checking completes.
    #[must_use = "Checkers run on background threads. \
                  Consider calling join() or report(...), for example."]
    pub fn spawn_simulation<C>(self, seed: u64, chooser: C) -> impl Checker<M>
    where
        M: Model + Send + Sync + 'static,
        M::State: Hash + Send + Sync + Clone + PartialEq + 'static,
        M::Action: Clone + PartialEq,
        C: Chooser<M>,
    {
        simulation::SimulationChecker::spawn::<C>(self, seed, chooser)
    }

    /// Enables symmetry reduction. Requires the [model state] to implement [`Representative`].
    ///
    /// [model state]: crate::Model::State
    pub fn symmetry(self) -> Self
    where
        M::State: Representative,
    {
        self.symmetry_fn(Representative::representative)
    }

    /// Enables symmetry reduction based on a representative function.
    ///
    /// [model state]: crate::Model::State
    pub fn symmetry_fn(self, representative: fn(&M::State) -> M::State) -> Self {
        Self {
            symmetry: Some(representative),
            ..self
        }
    }

    /// When to finish the checker run.
    pub fn finish_when(self, has_discoveries: HasDiscoveries) -> Self {
        Self {
            finish_when: has_discoveries,
            ..self
        }
    }

    /// Sets the number of states that the checker should aim to generate. For performance reasons
    /// the checker may exceed this number, but it will never generate fewer states if more exist.
    pub fn target_state_count(self, count: usize) -> Self {
        Self {
            target_state_count: NonZeroUsize::new(count),
            ..self
        }
    }

    /// Sets the maximum depth that the checker should aim to explore.
    pub fn target_max_depth(self, depth: usize) -> Self {
        Self {
            target_max_depth: NonZeroUsize::new(depth),
            ..self
        }
    }

    /// Sets the number of threads available for model checking. For maximum performance this
    /// should match the number of cores.
    pub fn threads(self, thread_count: usize) -> Self {
        Self {
            thread_count,
            ..self
        }
    }

    /// Indicates a function to be run on each evaluated state.
    pub fn visitor(self, visitor: impl CheckerVisitor<M> + Send + Sync + 'static) -> Self {
        Self {
            visitor: Some(Box::new(visitor)),
            ..self
        }
    }

    /// Set the timeout to limit the checker execution to.
    pub fn timeout(self, duration: Duration) -> Self {
        Self {
            timeout: Some(duration),
            ..self
        }
    }
}

/// Implementations perform [`Model`] checking.
///
/// Call [`Model::checker`] to instantiate a [`CheckerBuilder`]. Then call
/// [`CheckerBuilder::spawn_dfs`] or [`CheckerBuilder::spawn_bfs`].
pub trait Checker<M: Model> {
    /// Returns a reference to this checker's [`Model`].
    fn model(&self) -> &M;

    /// Asks the checker to check the given fingerprint if not done already.
    fn check_fingerprint(&self, _fingerprint: Fingerprint) {
        // nothing to do for most cases
    }

    /// Asks the checker to run to completion, no longer waiting for fingerprints.
    fn run_to_completion(&self) {
        // nothing to do for most cases
    }

    /// Indicate how many states have been generated including repeats. Always greater than or
    /// equal to [`Checker::unique_state_count`].
    fn state_count(&self) -> usize;

    /// Indicates how many unique states have been generated. Always less than or equal to
    /// [`Checker::state_count`].
    fn unique_state_count(&self) -> usize;

    /// Indicates the maximum depth that has been explored.
    fn max_depth(&self) -> usize;

    /// Returns a map from property name to corresponding "discovery" (indicated
    /// by a [`Path`]).
    fn discoveries(&self) -> HashMap<&'static str, Path<M::State, M::Action>>
    where
        M::State: Clone + PartialEq,
        M::Action: Clone + PartialEq;

    /// Blocks the current thread until checking [`is_done`] or each thread evaluates
    /// a specified maximum number of states.
    ///
    /// [`is_done`]: Self::is_done
    fn join(mut self) -> Self
    where
        Self: Sized,
    {
        for h in self.handles() {
            h.join().expect("Failed to join checker thread");
        }
        self
    }

    /// Extract the thread handles from this checker.
    fn handles(&mut self) -> Vec<JoinHandle<()>>;

    /// Indicates that either all properties have associated discoveries or all reachable states
    /// have been visited.
    fn is_done(&self) -> bool;

    /// Whether this checker supports [`Property::always_reachable`].
    /// Defaults to `false` so that checkers must explicitly opt in.
    fn checks_reachability(&self) -> bool {
        false
    }

    /// Looks up a discovery by property name. Panics if the property does not exist.
    fn discovery(&self, name: &'static str) -> Option<Path<M::State, M::Action>>
    where
        M::State: Clone + PartialEq,
        M::Action: Clone + PartialEq,
    {
        self.discoveries().remove(name)
    }

    /// Wait for all threads to finish whilst reporting, reporting the finish more accurately than
    /// the interval used for the reporting.
    fn join_and_report<R>(mut self, reporter: &mut R) -> Self
    where
        M::Action: Debug + PartialEq + Clone,
        M::State: Debug + Hash + PartialEq + Clone,
        Self: Sized + Send + Sync,
        R: Reporter<M> + Send,
    {
        let handles = self.handles();
        let reporter_mutex = Arc::new(Mutex::new(reporter));
        let reporter_mutex2 = Arc::clone(&reporter_mutex);

        std::thread::scope(|s| {
            let method_start = Instant::now();
            let slf = &self;
            let method_start2 = method_start;
            s.spawn(move || {
                // Loop checking the status until we're done.
                while !slf.is_done() {
                    reporter_mutex.lock().unwrap().report_checking(ReportData {
                        total_states: slf.state_count(),
                        unique_states: slf.unique_state_count(),
                        max_depth: slf.max_depth(),
                        duration: method_start.elapsed(),
                        done: false,
                    });
                    let delay = reporter_mutex.lock().unwrap().delay();
                    std::thread::sleep(delay);
                }
            });

            for h in handles {
                h.join().expect("Failed to join checker thread");
            }

            // Send a final report to say we're done.
            reporter_mutex2.lock().unwrap().report_checking(ReportData {
                total_states: self.state_count(),
                unique_states: self.unique_state_count(),
                max_depth: self.max_depth(),
                duration: method_start2.elapsed(),
                done: true,
            });

            // Finish with a discovery summary.
            let mut discoveries = BTreeMap::new();
            for (name, path) in slf.discoveries() {
                let discovery = ReportDiscovery {
                    path,
                    classification: slf.discovery_classification(name),
                };
                discoveries.insert(name, discovery);
            }
            reporter_mutex2
                .lock()
                .unwrap()
                .report_discoveries(slf.model(), discoveries);
        });
        self
    }

    /// Periodically emits a status message.
    fn report<R>(self, reporter: &mut R) -> Self
    where
        M::Action: Debug + PartialEq + Clone,
        M::State: Debug + Hash + PartialEq + Clone,
        Self: Sized,
        R: Reporter<M>,
    {
        // Start with the checking status.
        let method_start = Instant::now();
        while !self.is_done() {
            reporter.report_checking(ReportData {
                total_states: self.state_count(),
                unique_states: self.unique_state_count(),
                max_depth: self.max_depth(),
                duration: method_start.elapsed(),
                done: false,
            });
            let delay = reporter.delay();
            std::thread::sleep(delay);
        }
        reporter.report_checking(ReportData {
            total_states: self.state_count(),
            unique_states: self.unique_state_count(),
            max_depth: self.max_depth(),
            duration: method_start.elapsed(),
            done: true,
        });

        // Finish with a discovery summary.
        let mut discoveries = BTreeMap::new();
        for (name, path) in self.discoveries() {
            let discovery = ReportDiscovery {
                path,
                classification: self.discovery_classification(name),
            };
            discoveries.insert(name, discovery);
        }
        reporter.report_discoveries(self.model(), discoveries);

        self
    }

    /// Indicates whether a discovery is an `"example"` or `"counterexample"`.
    fn discovery_classification(&self, name: &str) -> DiscoveryClassification {
        let properties = self.model().properties();
        let property = properties.iter().find(|p| p.name == name).unwrap();
        match property.expectation {
            Expectation::Always | Expectation::Eventually | Expectation::Reachable => {
                DiscoveryClassification::Counterexample
            }
            Expectation::Sometimes => DiscoveryClassification::Example,
        }
    }

    /// Verifies that examples exist for all `sometimes` properties and that no
    /// counterexamples exist for the remaining properties.
    ///
    /// Panics if the model declares an `always_reachable` property that this
    /// checker does not support.
    fn assert_properties(&self)
    where
        M::Action: Debug + Clone + PartialEq,
        M::State: Debug + Clone + PartialEq,
    {
        for p in self.model().properties() {
            match p.expectation {
                Expectation::Always => self.assert_no_discovery(p.name),
                Expectation::Eventually => self.assert_no_discovery(p.name),
                Expectation::Reachable => self.assert_no_discovery(p.name),
                Expectation::Sometimes => {
                    self.assert_any_discovery(p.name);
                }
            }
        }
    }

    /// Panics if a particular discovery is not found.
    fn assert_any_discovery(&self, name: &'static str) -> Path<M::State, M::Action>
    where
        M::State: Clone + PartialEq,
        M::Action: Clone + PartialEq,
    {
        if let Some(found) = self.discovery(name) {
            return found;
        }
        assert!(
            self.is_done(),
            "Discovery for \"{name}\" not found, but model checking is incomplete."
        );
        panic!("Discovery for \"{name}\" not found.");
    }

    /// Panics if a discovery is found or if this checker does not support
    /// the specified property.
    fn assert_no_discovery(&self, name: &'static str)
    where
        M::Action: Debug + Clone + PartialEq,
        M::State: Debug + Clone + PartialEq,
    {
        if !self.checks_reachability() {
            assert!(
                !self
                    .model()
                    .properties()
                    .iter()
                    .any(|p| p.name == name && p.expectation == Expectation::Reachable),
                "Cannot verify {name:?}: always_reachable requires BFS or DFS"
            );
        }
        if let Some(found) = self.discovery(name) {
            panic!(
                "Unexpected \"{}\" {} {}Last state: {:?}\n",
                name,
                self.discovery_classification(name),
                found,
                found.last_state()
            );
        }
        assert!(
            self.is_done(),
            "Discovery for \"{name}\" not found, but model checking is incomplete."
        );
    }

    /// Panics if the specified actions do not result in a discovery for the specified property
    /// name.
    fn assert_discovery(&self, name: &'static str, actions: Vec<M::Action>)
    where
        M::State: Debug + Hash + PartialEq + Clone,
        M::Action: Debug + PartialEq + Clone,
    {
        let mut additional_info: Vec<&'static str> = Vec::new();

        let found = self.assert_any_discovery(name);
        for init_state in self.model().init_states() {
            if let Some(path) = Path::from_actions(self.model(), init_state, &actions) {
                let property = self.model().property(name);
                match property.expectation {
                    Expectation::Always => {
                        if !(property.condition)(self.model(), path.last_state()) {
                            return;
                        }
                    }
                    Expectation::Eventually => {
                        if falsifies(self.model(), &property, &path.into_vec()) {
                            return;
                        }
                        additional_info.push(
                            "incorrect counterexample satisfies eventually property, \
                             or neither ends nor ends in a fair cycle",
                        );
                    }
                    Expectation::Sometimes => {
                        if (property.condition)(self.model(), path.last_state()) {
                            return;
                        }
                    }
                    Expectation::Reachable => {
                        if !reaches(self.model(), path.last_state(), property.condition) {
                            return;
                        }
                        additional_info.push("a path from its last state satisfies the property");
                    }
                }
            }
        }
        let additional_info = if additional_info.is_empty() {
            "".to_string()
        } else {
            format!(" ({})", additional_info.join("; "))
        };
        panic!(
            "Invalid discovery for \"{}\"{}, but a valid one was found. found={:?}",
            name,
            additional_info,
            found.into_actions()
        );
    }
}

// EventuallyBits tracks one bit per 'eventually' property being checked. Properties are assigned
// bit-numbers just by counting the 'eventually' properties up from 0 in the properties list. If a
// bit is present in a bitset, the property has _not_ been found on this path yet. Bits are removed
// from the propagating bitset when we find a state satisfying an `eventually` property; these
// states are not considered discoveries. Only if we hit the "end" of a path (i.e. return to a known
// state / no further state) with any of these bits still 1, the path is considered a discovery,
// a counterexample to the property.
type EventuallyBits = id_set::IdSet;

// A discovery's action indices, and for a path ending in a cycle, the index of the state its last
// action returns to.
type Discovery = (Vec<usize>, Option<usize>);

/// Whether some path from `state` reaches a state satisfying `condition`.
fn reaches<M: Model>(model: &M, state: &M::State, condition: fn(&M, &M::State) -> bool) -> bool
where
    M::State: Hash + Clone,
{
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![state.clone()];
    while let Some(s) = pending.pop() {
        if condition(model, &s) {
            return true;
        }
        if seen.insert(crate::fingerprint(&s)) {
            let next = model.next_states(&s).into_iter();
            pending.extend(next.filter(|t| model.within_boundary(t)));
        }
    }
    false
}

/// Whether a path from an init state falsifies an `eventually` property: its condition never holds
/// after the init state, or after a state satisfying its trigger, on a path that ends in a state
/// with no successors or in a cycle that is fair to each class of [`Model::fairness`]. A cycle
/// repeats, so its condition must not hold anywhere on it.
fn falsifies<M: Model>(
    model: &M,
    property: &Property<M>,
    path: &[(M::State, Option<M::Action>)],
) -> bool
where
    M::State: PartialEq,
    M::Action: PartialEq,
{
    let fairness = model.fairness();
    let next = |s: &M::State| -> Vec<M::Action> {
        let steps = model.next_steps(s).into_iter();
        steps
            .filter(|(_, t)| model.within_boundary(t))
            .map(|(a, _)| a)
            .collect()
    };
    let (last, rest) = path.split_last().unwrap();
    let ends = next(&last.0).is_empty().then_some(rest.len());
    let loops = (0..rest.len()).filter(|&j| {
        rest[j].0 == last.0
            && fairness.iter().all(|f| {
                let cycle = &path[j..];
                let enabled = |s: &M::State| next(s).iter().any(|a| (f.0)(model, a));
                // Simulation records ignored attempts too. Only an enabled
                // action can count as taking a step in either fairness class.
                cycle.iter().any(|(s, a)| {
                    a.as_ref()
                        .is_some_and(|a| (f.0)(model, a) && next(s).contains(a))
                }) || if f.1 {
                    !cycle.iter().any(|(s, _)| enabled(s))
                } else {
                    cycle.iter().any(|(s, _)| !enabled(s))
                }
            })
    });
    ends.into_iter().chain(loops).any(|end| {
        (0..path.len()).any(|i| {
            property.trigger.map_or(i == 0, |t| t(model, &path[i].0))
                && path[i.min(end)..]
                    .iter()
                    .all(|(s, _)| !(property.condition)(model, s))
        })
    })
}

#[cfg(test)]
mod test_eventually_property_checker {
    use super::falsifies;
    use crate::test_util::dgraph::DGraph;
    use crate::{Checker, Model, Path, Property};

    fn eventually_odd() -> Property<DGraph> {
        Property::eventually("odd", |_, s| s % 2 == 1)
    }

    fn two_leads_to_odd() -> Property<DGraph> {
        Property::leads_to("odd", |_, s| *s == 2, |_, s| s % 2 == 1)
    }

    #[test]
    fn can_validate_leads_to() {
        // 0 never reaches an odd state, but 2 does.
        DGraph::with_property(two_leads_to_odd())
            .with_path(vec![0, 0])
            .with_path(vec![4, 2, 3, 2])
            .check()
            .assert_properties();
    }

    #[test]
    fn can_discover_leads_to_counterexample() {
        // 1 is odd, but no state after 2 is.
        let path = DGraph::with_property(two_leads_to_odd())
            .with_path(vec![1, 2, 4, 2])
            .check()
            .discovery("odd")
            .unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(1), vec![1, 2, 4, 2])
        );
        // 4 starts the path before 5 and starts the cycle after 2.
        let path = DGraph::with_property(two_leads_to_odd())
            .with_path(vec![4, 5, 2, 4, 6, 4])
            .check()
            .discovery("odd")
            .unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(3), vec![4, 5, 2, 4, 6, 4])
        );
    }

    #[test]
    fn can_validate() {
        DGraph::with_property(eventually_odd())
            .with_path(vec![1]) // satisfied at terminal init
            .with_path(vec![2, 3]) // satisfied at nonterminal init
            .with_path(vec![2, 6, 7]) // satisfied at terminal next
            .with_path(vec![4, 9, 10]) // satisfied at nonterminal next
            .check()
            .assert_properties();
        // Repeat with distinct state spaces since stateful checking skips visited states (which we
        // don't expect here, but this is defense in depth).
        DGraph::with_property(eventually_odd())
            .with_path(vec![1])
            .check()
            .assert_properties();
        DGraph::with_property(eventually_odd())
            .with_path(vec![2, 3])
            .check()
            .assert_properties();
        DGraph::with_property(eventually_odd())
            .with_path(vec![2, 6, 7])
            .check()
            .assert_properties();
        DGraph::with_property(eventually_odd())
            .with_path(vec![4, 9, 10])
            .check()
            .assert_properties();
    }

    #[test]
    fn can_discover_counterexample() {
        // i.e. can falsify
        assert_eq!(
            DGraph::with_property(eventually_odd())
                .with_path(vec![0, 1])
                .with_path(vec![0, 2])
                .check()
                .discovery("odd")
                .unwrap()
                .into_states(),
            vec![0, 2]
        );
        assert_eq!(
            DGraph::with_property(eventually_odd())
                .with_path(vec![0, 1])
                .with_path(vec![2, 4])
                .check()
                .discovery("odd")
                .unwrap()
                .into_states(),
            vec![2, 4]
        );
        assert_eq!(
            DGraph::with_property(eventually_odd())
                .with_path(vec![0, 1, 4, 6])
                .with_path(vec![2, 4, 8])
                .check()
                .discovery("odd")
                .unwrap()
                .into_states(),
            vec![2, 4, 6]
        );
    }

    #[test]
    fn can_discover_counterexample_when_revisiting_a_state() {
        let cycle = || DGraph::with_property(eventually_odd()).with_path(vec![0, 2, 4, 2]);
        let bfs = cycle().checker().spawn_bfs().join();
        let dfs = cycle().checker().spawn_dfs().join();
        for path in [bfs.discovery("odd"), dfs.discovery("odd")] {
            let path = path.unwrap();
            assert_eq!(path.loop_start(), Some(1));
            assert_eq!(path.into_states(), vec![0, 2, 4, 2]);
        }
        bfs.assert_discovery("odd", vec![2, 4, 2]);
        // Revisiting 4 on a path where no state is odd, after first visiting it from 1.
        assert_eq!(
            DGraph::with_property(eventually_odd())
                .with_path(vec![0, 2, 4])
                .with_path(vec![1, 4, 6])
                .check()
                .discovery("odd")
                .unwrap()
                .into_states(),
            vec![0, 2, 4, 6]
        );
    }

    #[test]
    fn can_validate_cycles_that_satisfy_the_property() {
        DGraph::with_property(eventually_odd())
            .with_path(vec![0, 2, 3, 2])
            .with_path(vec![4, 5, 4])
            .check()
            .assert_properties();
    }
    #[test]
    fn can_discover_counterexample_only_on_fair_cycles() {
        // 0 and 2 cycle, and both can move to 1.
        let graph = || {
            DGraph::with_property(eventually_odd())
                .with_path(vec![0, 2, 0, 1])
                .with_path(vec![2, 1])
        };
        let path = graph().check().discovery("odd").unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(0), vec![0, 2, 0])
        );
        // A fair move to 1 is never taken although it stays enabled.
        graph()
            .with_fairness(|_, a| *a == 1)
            .check()
            .assert_properties();
        // A fair move to an even state is taken.
        let path = graph()
            .with_fairness(|_, a| a % 2 == 0)
            .check()
            .discovery("odd")
            .unwrap();
        assert_eq!(path.into_states(), vec![0, 2, 0]);
        // Passing 4 disables the fair move to 1.
        let path = DGraph::with_property(eventually_odd())
            .with_path(vec![0, 2, 4, 0, 1])
            .with_path(vec![2, 1])
            .with_fairness(|_, a| *a == 1)
            .check()
            .discovery("odd")
            .unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(0), vec![0, 2, 4, 0])
        );
    }

    #[test]
    fn can_ignore_cycles_that_strong_fairness_rules_out() {
        // 0 and 1 alternate, and only 1 can move to 3: the move is enabled again and again, but not
        // throughout.
        let graph = || {
            DGraph::with_property(Property::eventually("three", |_, s| *s == 3))
                .with_path(vec![0, 1, 0])
                .with_path(vec![1, 3])
        };
        let path = graph()
            .with_fairness(|_, a| *a == 3)
            .check()
            .discovery("three")
            .unwrap();
        assert_eq!(
            (path.loop_start(), path.into_states()),
            (Some(0), vec![0, 1, 0])
        );
        graph()
            .with_strong_fairness(|_, a| *a == 3)
            .check()
            .assert_properties();
    }

    #[test]
    fn can_discover_a_fair_cycle_inside_a_component_that_strong_fairness_rules_out() {
        // A cycle through 2, which can move to 5, is unfair, but 0 and 4 still cycle without it.
        let path = DGraph::with_property(Property::eventually("five", |_, s| *s == 5))
            .with_path(vec![0, 2, 0, 4, 0])
            .with_path(vec![2, 5])
            .with_strong_fairness(|_, a| *a == 5)
            .check()
            .discovery("five")
            .unwrap();
        let (start, states) = (path.loop_start().unwrap(), path.into_states());
        assert!(!states[start..].contains(&2), "{states:?}");
    }

    #[test]
    fn can_validate_counterexamples_against_fairness() {
        let graph = DGraph::with_property(eventually_odd())
            .with_path(vec![0, 2, 0, 1])
            .with_path(vec![2, 1]);
        let path = Path::from_actions(&graph, 0, &[2, 0]).unwrap().into_vec();
        assert!(falsifies(&graph, &eventually_odd(), &path));
        let fair = graph.with_fairness(|_, a| *a == 1);
        assert!(!falsifies(&fair, &eventually_odd(), &path));
        // On a cycle through 0 and 2, only 0 can move to 1.
        let flicker = || DGraph::with_property(eventually_odd()).with_path(vec![0, 2, 0, 1]);
        let path = Path::from_actions(&flicker(), 0, &[2, 0])
            .unwrap()
            .into_vec();
        let weak = flicker().with_fairness(|_, a| *a == 1);
        assert!(falsifies(&weak, &eventually_odd(), &path));
        let strong = flicker().with_strong_fairness(|_, a| *a == 1);
        assert!(!falsifies(&strong, &eventually_odd(), &path));
    }

    type Condition = fn(&DGraph, &u8) -> bool;

    /// Whether a cycle through `set` is fair: one on which each weak class is taken or disabled
    /// somewhere, and each strong class enabled anywhere is taken. A component with a strong class
    /// that is enabled but never taken is tried again without the states that enable it.
    fn fair_cycle(
        set: &[usize],
        edges: &[(u8, u8)],
        weak: &[Condition],
        strong: &[Condition],
        graph: &DGraph,
    ) -> bool {
        let successors = |s: usize| {
            edges
                .iter()
                .filter(move |e| e.0 as usize == s)
                .map(|e| e.1 as usize)
        };
        let mut reach = vec![vec![false; 7]; 7];
        for &(a, b) in edges {
            let (a, b) = (a as usize, b as usize);
            reach[a][b] |= set.contains(&a) && set.contains(&b);
        }
        for k in 0..7 {
            for i in 0..7 {
                for j in 0..7 {
                    reach[i][j] |= reach[i][k] && reach[k][j];
                }
            }
        }
        set.iter().filter(|&&u| reach[u][u]).any(|&u| {
            let members: Vec<usize> = set
                .iter()
                .copied()
                .filter(|&m| reach[u][m] && reach[m][u])
                .collect();
            let enabled = |m: usize, f: &Condition| successors(m).any(|t| f(graph, &(t as u8)));
            let taken = |f: &Condition| {
                members
                    .iter()
                    .any(|&m| successors(m).any(|t| members.contains(&t) && f(graph, &(t as u8))))
            };
            if !weak
                .iter()
                .all(|f| taken(f) || members.iter().any(|&m| !enabled(m, f)))
            {
                return false;
            }
            let unmet: Vec<&Condition> = strong
                .iter()
                .filter(|f| !taken(f) && members.iter().any(|&m| enabled(m, f)))
                .collect();
            let rest: Vec<usize> = members
                .iter()
                .copied()
                .filter(|&m| !unmet.iter().any(|f| enabled(m, f)))
                .collect();
            unmet.is_empty() || fair_cycle(&rest, edges, weak, strong, graph)
        })
    }

    #[test]
    fn agrees_with_an_oracle_on_random_graphs() {
        let mut seed = 7u64;
        let mut random = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let classes: [Condition; 3] = [|_, a| a % 3 == 0, |_, a| *a < 3, |_, a| *a == 5];
        let triggers: [Option<Condition>; 3] =
            [None, Some(|_, s| *s == 2), Some(|_, s| s % 3 == 0)];
        for _ in 0..4_000 {
            let trigger = triggers[random(3) as usize];
            let mut graph = DGraph::with_property(match trigger {
                None => eventually_odd(),
                Some(trigger) => Property::leads_to("odd", trigger, |_, s| s % 2 == 1),
            });
            let (mut inits, mut edges) = (Vec::new(), Vec::new());
            let (mut weak, mut strong) = (Vec::new(), Vec::new());
            for _ in 0..1 + random(3) {
                let path: Vec<u8> = (0..1 + random(6)).map(|_| random(7) as u8).collect();
                inits.push(path[0]);
                edges.extend(path.windows(2).map(|w| (w[0], w[1])));
                graph = graph.with_path(path);
            }
            for class in classes {
                match random(4) {
                    0 => {
                        weak.push(class);
                        graph = graph.with_fairness(class);
                    }
                    1 => {
                        strong.push(class);
                        graph = graph.with_strong_fairness(class);
                    }
                    _ => {}
                }
            }
            // The states reachable from an even init state, or an even reachable state satisfying
            // the trigger, through even states.
            let mut reachable: Vec<bool> = (0..7).map(|s| inits.contains(&(s as u8))).collect();
            for _ in 0..7 {
                for &(a, b) in &edges {
                    reachable[b as usize] |= reachable[a as usize];
                }
            }
            let mut region: Vec<bool> = (0..7)
                .map(|s| {
                    s % 2 == 0
                        && match trigger {
                            None => inits.contains(&(s as u8)),
                            Some(trigger) => reachable[s] && trigger(&graph, &(s as u8)),
                        }
                })
                .collect();
            for _ in 0..7 {
                for &(a, b) in &edges {
                    region[b as usize] |= region[a as usize] && b % 2 == 0;
                }
            }
            let states: Vec<usize> = (0..7).filter(|&s| region[s]).collect();
            let falsified = states
                .iter()
                .any(|&s| !edges.iter().any(|e| e.0 as usize == s))
                || fair_cycle(&states, &edges, &weak, &strong, &graph);
            let checker = graph.clone().check();
            let discovery = checker.discovery("odd");
            assert_eq!(
                discovery.is_some(),
                falsified,
                "inits={inits:?} edges={edges:?} weak={} strong={}",
                weak.len(),
                strong.len()
            );
            if let Some(path) = discovery {
                if let Some(i) = path.loop_start() {
                    assert_eq!(path.clone().into_states()[i], *path.last_state());
                }
                checker.assert_discovery("odd", path.into_actions());
            }
        }
    }

    #[test]
    fn cannot_overwrite_discovery_when_having_other_properties() {
        assert_eq!(
            DGraph::with_properties(vec![
                eventually_odd(),
                Property::always("ge_0", |_, s| *s >= 10)
            ])
            .with_path(vec![12, 14])
            .with_path(vec![12, 15])
            .check()
            .discovery("odd")
            .unwrap()
            .into_states(),
            vec![12, 14]
        )
    }
}

#[cfg(test)]
mod test_first_discovery {
    use crate::test_util::dgraph::DGraph;
    use crate::{Checker, Model, Property};

    #[test]
    fn reports_a_shortest_counterexample_while_other_properties_keep_it_checking() {
        // "six" is never reached, so the check visits every violating state.
        let graph = || {
            DGraph::with_properties(vec![
                Property::always("below 2", |_, s| *s < 2),
                Property::sometimes("six", |_, s| *s == 6),
            ])
            .with_path(vec![0, 1, 2, 3, 4])
        };
        let bfs = graph().checker().spawn_bfs().join();
        assert_eq!(
            bfs.discovery("below 2").unwrap().into_states(),
            vec![0, 1, 2]
        );
        let dfs = graph().checker().spawn_dfs().join();
        assert_eq!(
            dfs.discovery("below 2").unwrap().into_states(),
            vec![0, 1, 2]
        );
    }
}

#[cfg(test)]
mod test_reachable_property_checker {
    use crate::test_util::dgraph::DGraph;
    use crate::{Checker, Model, Property};

    fn zero_reachable() -> Property<DGraph> {
        Property::always_reachable("zero", |_, s| *s == 0)
    }

    fn zero_becomes_unreachable() -> DGraph {
        DGraph::with_property(zero_reachable()).with_path(vec![0, 1])
    }

    #[test]
    fn both_exhaustive_checkers_detect_that_zero_becomes_unreachable() {
        let bfs = zero_becomes_unreachable().checker().spawn_bfs().join();
        let dfs = zero_becomes_unreachable().checker().spawn_dfs().join();
        assert!(bfs.checks_reachability() && dfs.checks_reachability());
        bfs.assert_discovery("zero", vec![1]);
        dfs.assert_discovery("zero", vec![1]);
    }

    #[test]
    #[should_panic(expected = "always_reachable requires BFS or DFS")]
    fn simulation_cannot_assert_skipped_reachability() {
        zero_becomes_unreachable()
            .checker()
            .target_state_count(4)
            .spawn_simulation(0, crate::UniformChooser)
            .join()
            .assert_properties();
    }

    #[test]
    #[should_panic(expected = "always_reachable requires BFS or DFS")]
    fn on_demand_cannot_assert_skipped_reachability() {
        let checker = zero_becomes_unreachable().checker().spawn_on_demand();
        checker.run_to_completion();
        while !checker.is_done() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        checker.assert_no_discovery("zero");
    }

    #[test]
    fn can_validate() {
        DGraph::with_property(zero_reachable())
            .with_path(vec![0, 1, 2, 0])
            .with_path(vec![0, 3, 0])
            .check()
            .assert_properties();
    }

    #[test]
    fn can_discover_a_dead_end_or_a_cycle_that_never_returns() {
        let checker = DGraph::with_property(zero_reachable())
            .with_path(vec![0, 1, 0])
            .with_path(vec![0, 2])
            .check();
        assert_eq!(checker.discovery("zero").unwrap().into_states(), vec![0, 2]);
        checker.assert_discovery("zero", vec![2]);
        let checker = DGraph::with_property(zero_reachable())
            .with_path(vec![0, 1, 2, 1])
            .check();
        assert_eq!(checker.discovery("zero").unwrap().into_states(), vec![0, 1]);
    }

    #[test]
    fn treats_states_past_the_target_depth_as_reaching_it() {
        DGraph::with_property(zero_reachable())
            .with_path(vec![0, 1, 2, 3, 0])
            .checker()
            .target_max_depth(3)
            .spawn_bfs()
            .join()
            .assert_no_discovery("zero");
    }

    #[test]
    fn agrees_with_a_transitive_closure_on_random_graphs() {
        let mut seed = 11u64;
        let mut random = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..2_000 {
            let mut graph = DGraph::with_property(zero_reachable());
            let (mut inits, mut edges) = (Vec::new(), Vec::new());
            for _ in 0..1 + random(3) {
                let path: Vec<u8> = (0..1 + random(6)).map(|_| random(5) as u8).collect();
                inits.push(path[0] as usize);
                edges.extend(path.windows(2).map(|w| (w[0] as usize, w[1] as usize)));
                graph = graph.with_path(path);
            }
            let mut reach: Vec<Vec<bool>> =
                (0..5).map(|s| (0..5).map(|t| s == t).collect()).collect();
            for &(a, b) in &edges {
                reach[a][b] = true;
            }
            for k in 0..5 {
                for i in 0..5 {
                    for j in 0..5 {
                        reach[i][j] |= reach[i][k] && reach[k][j];
                    }
                }
            }
            let trapped = (0..5).any(|s| inits.iter().any(|&i| reach[i][s]) && !reach[s][0]);
            let checker = graph.check();
            let discovery = checker.discovery("zero");
            assert_eq!(
                discovery.is_some(),
                trapped,
                "inits={inits:?} edges={edges:?}"
            );
            if let Some(path) = discovery {
                checker.assert_discovery("zero", path.into_actions());
            }
        }
    }
}

#[cfg(test)]
mod test_path {
    use super::*;
    use crate::test_util::linear_equation_solver::LinearEquation;
    use std::collections::VecDeque;

    #[test]
    fn can_build_path_from_action_indices() {
        let model = LinearEquation { a: 2, b: 10, c: 14 };
        let action_indices = VecDeque::from(vec![
            0, // init state index: (0, 0)
            0, // action index 0: IncreaseX
            0, // action index 0: IncreaseX
            1, // action index 1: IncreaseY
        ]);
        let path = Path::from_action_indices(&model, action_indices.clone());
        assert_eq!(path.last_state(), &(2, 1));
        assert_eq!(
            path.last_state(),
            &Path::final_state(&model, action_indices).unwrap()
        );
    }
}

#[cfg(test)]
mod test_report {
    use super::*;
    use crate::test_util::dgraph::DGraph;
    use crate::{Model, Property};
    use crate::{report::WriteReporter, test_util::linear_equation_solver::LinearEquation};

    #[test]
    fn report_includes_property_names_and_paths() {
        // BFS
        let mut written: Vec<u8> = Vec::new();
        LinearEquation { a: 2, b: 10, c: 14 }
            .checker()
            .spawn_bfs()
            .report(&mut WriteReporter::new(&mut written));
        let output = String::from_utf8(written).unwrap();
        // We skip verification of the initial "Checking" message due to execution timing uncertainty.
        // The reporter's periodic reporting mechanism may not have enough time to emit the initial
        // status message if model checking completes too quickly.
        assert!(
            output.contains("Done. states=15, unique=12, depth=4, sec="),
            "Output did not contain expected completion message (see test). output={output:?}`"
        );
        assert!(
            output.ends_with(
                "\
                Discovered \"solvable\" example Path[3]:\n\
                - IncreaseX\n\
                - IncreaseX\n\
                - IncreaseY\n\
                Action index path: 0/0/0/1\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );

        // A counterexample that ends in a cycle
        let mut written: Vec<u8> = Vec::new();
        DGraph::with_property(Property::eventually("odd", |_, s| s % 2 == 1))
            .with_path(vec![0, 2, 4, 2])
            .check()
            .report(&mut WriteReporter::new(&mut written));
        let output = String::from_utf8(written).unwrap();
        assert!(
            output.ends_with(
                "\
                Discovered \"odd\" counterexample Path[3]:\n\
                - 2\n\
                Loop:\n\
                - 4\n\
                - 2\n\
                Action index path: 0/0/0/0\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );

        // DFS
        let mut written: Vec<u8> = Vec::new();
        LinearEquation { a: 2, b: 10, c: 14 }
            .checker()
            .spawn_dfs()
            .report(&mut WriteReporter::new(&mut written));
        let output = String::from_utf8(written).unwrap();
        assert!(
            output.contains("Done. states=55, unique=55, depth=28, sec="),
            "Output did not contain expected completion message (see test). output={output:?}`"
        );
        assert!(
            output.ends_with(
                "\
                Discovered \"solvable\" example Path[27]:\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                - IncreaseY\n\
                Action index path: 0/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );
    }
}

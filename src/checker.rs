//! Private module for selective re-export.

mod bfs;
mod dfs;
mod liveness;
mod path;
mod representative;
mod rewrite;
mod rewrite_plan;
mod simulation;
mod visitor;
mod worker_group;

use crate::has_discoveries::HasDiscoveries;
pub use crate::report::{ProgressReporter, ProgressWaker};
use crate::{Expectation, Fairness, Model, Predicate, Property, Specification, SpecificationFor};
use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Display};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use worker_group::WorkerGroup;

struct Shutdown {
    stop: AtomicBool,
    deadline: Option<Instant>,
    reason: OnceLock<StopReason>,
}

impl Shutdown {
    fn request(&self, reason: StopReason) {
        self.reason.get_or_init(|| reason);
        self.stop.store(true, Ordering::Release);
    }

    fn interruption(&self) -> Option<StopReason> {
        // A panic also sets the stop flag. Its payload replaces the report.
        self.stopped()
            .then(|| self.reason.get().copied().unwrap_or(StopReason::Cancelled))
    }

    fn stopped(&self) -> bool {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.request(StopReason::Timeout)
        }
        self.stop.load(Ordering::Acquire)
    }
}

/// Shared by all workers for the duration of a single check.
struct CheckContext<'m, 's, M: Model> {
    model: &'m M,
    spec: &'s SpecificationFor<'s, 'm, M>,
    shutdown: Shutdown,
    // A stop request can arrive after the last state has been explored.
    // Only skipped work prevents a search from being exhaustive.
    skipped: OnceLock<StopReason>,
    temporal: parking_lot::Mutex<HashMap<&'static str, Result<(), StopReason>>>,
}

impl<'m, 's, M: Model> CheckContext<'m, 's, M> {
    fn skip(&self, reason: StopReason) {
        self.skipped.get_or_init(|| reason);
    }

    fn new(timeout: Option<Duration>, model: &'m M, spec: &'s SpecificationFor<'s, 'm, M>) -> Self {
        let mut names = HashSet::new();
        for p in spec.properties {
            assert!(
                names.insert(p.name),
                "Property with name '{}' already exists",
                p.name
            );
        }
        Self {
            model,
            spec,
            skipped: OnceLock::new(),
            temporal: Default::default(),
            shutdown: Shutdown {
                stop: AtomicBool::new(false),
                reason: OnceLock::new(),
                deadline: timeout.map(|d| Instant::now() + d),
            },
        }
    }
}

pub use path::*;
pub use representative::*;
pub use rewrite::*;
pub use rewrite_plan::*;
pub use simulation::{Chooser, UniformChooser};
pub use visitor::*;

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

// The checkers share configuration storage but expose different
// options. For example, BFS does not support symmetry reduction.
struct Options<M: Model> {
    #[allow(clippy::type_complexity)]
    symmetry: Option<fn(&M::State) -> M::State>,
    target_state_count: Option<NonZeroUsize>,
    target_max_depth: Option<NonZeroUsize>,
    thread_count: usize,
    visitor: Option<Arc<dyn CheckerVisitor<M> + Send + Sync>>,
    finish_when: HasDiscoveries,
    timeout: Option<Duration>,
}
impl<M: Model> Default for Options<M> {
    fn default() -> Self {
        Self {
            target_state_count: None,
            target_max_depth: None,
            symmetry: None,
            thread_count: 1,
            visitor: None,
            finish_when: HasDiscoveries::All,
            timeout: None,
        }
    }
}

macro_rules! impl_checker_options {
    ($name:ident) => {
        impl<M: Model> Default for $name<M> {
            fn default() -> Self {
                Self(Options::default())
            }
        }

        impl<M: Model> $name<M> {
            /// Use the available parallelism for search workers, falling back to one.
            pub fn parallel() -> Self {
                Self::default().threads(std::thread::available_parallelism().map_or(1, usize::from))
            }

            /// Set the number of search workers. Defaults to one. Panics if zero.
            pub fn threads(mut self, thread_count: usize) -> Self {
                assert!(thread_count > 0, "a check needs at least one worker");
                self.0.thread_count = thread_count;
                self
            }

            /// Aim to stop after generating this many states. Workers may overshoot.
            pub fn target_state_count(mut self, count: usize) -> Self {
                self.0.target_state_count = NonZeroUsize::new(count);
                self
            }

            /// Limit the search depth. A depth of zero disables the limit.
            ///
            /// BFS and DFS count initial states at depth 1. States at the limit
            /// contribute to the reported depth but are neither visited nor expanded.
            /// The separate liveness search may still evaluate predicates at the limit.
            ///
            /// Simulation starts at depth 0. Each transition counts as one step,
            /// even if the state stays the same. Rejected actions do not count.
            /// The simulator skips the resulting state if its depth reaches the limit.
            pub fn target_max_depth(mut self, depth: usize) -> Self {
                self.0.target_max_depth = NonZeroUsize::new(depth);
                self
            }

            /// Stop when the specified discoveries have been made.
            pub fn finish_when(mut self, has_discoveries: HasDiscoveries) -> Self {
                self.0.finish_when = has_discoveries;
                self
            }

            /// Visit each evaluated state.
            pub fn visitor(
                mut self,
                visitor: impl CheckerVisitor<M> + Send + Sync + 'static,
            ) -> Self {
                self.0.visitor = Some(Arc::new(visitor));
                self
            }

            /// Limit the duration of the search.
            pub fn timeout(mut self, duration: Duration) -> Self {
                self.0.timeout = Some(duration);
                self
            }
        }
    };
}

macro_rules! impl_symmetry_options {
    ($name:ident) => {
        impl<M: Model> $name<M> {
            /// Enable symmetry reduction using the state's [`Representative`] implementation.
            ///
            /// Only group states that are interchangeable under the specification.
            /// For example, if a property asks whether client 3 acquires a lock,
            /// swapping client 3 with another client can hide a counterexample.
            /// Keep client 3 fixed or disable symmetry reduction.
            pub fn symmetry(self) -> Self
            where
                M::State: Representative,
            {
                self.symmetry_fn(Representative::representative)
            }

            /// Enable symmetry reduction with a custom representative function.
            ///
            /// As with [`Self::symmetry`], the reduction must preserve the properties
            /// and fairness assumptions of the specification.
            pub fn symmetry_fn(mut self, representative: fn(&M::State) -> M::State) -> Self {
                self.0.symmetry = Some(representative);
                self
            }
        }
    };
}

/// Breadth-first search with a separate worker for liveness checks.
///
/// Symmetry reduction is available on [`DfsChecker`] and [`Simulator`].
///
/// ```compile_fail,E0599
/// stateright::BfsChecker::<()>::default().symmetry_fn(|s| *s);
/// ```
#[must_use]
pub struct BfsChecker<M: Model>(Options<M>);

impl_checker_options!(BfsChecker);

impl<M: Model> BfsChecker<M> {
    /// Starts breadth-first search. With one search worker, discoveries for state
    /// predicates follow shortest paths. Parallel workers can discover longer paths first.
    ///
    /// This blocks until all workers have joined.
    ///
    /// # Panics
    ///
    /// Panics for an invalid or unsupported [`Specification`]. Panics in the
    /// model and its predicates propagate to the caller.
    pub fn check<'m>(&self, model: &'m M, spec: &SpecificationFor<'_, 'm, M>) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        self.execute(model, spec, None)
    }

    /// Report progress on the calling thread and call [`ProgressReporter::finish`]
    /// with the final report before returning it.
    ///
    /// # Panics
    ///
    /// See [`Self::check`]. Panics in the reporter also propagate to the caller.
    pub fn check_with_reporter<'m>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        mut reporter: impl ProgressReporter<M>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        self.execute(model, spec, Some(&mut reporter))
    }

    fn execute<'m>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        reporter: Option<&mut dyn ProgressReporter<M>>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        let context = CheckContext::new(self.0.timeout, model, spec);
        drive(&context, reporter, |workers, context| {
            bfs::BfsRun::spawn(workers, &self.0, context)
        })
    }
}

/// Depth-first search with optional symmetry reduction and a separate worker for liveness checks.
#[must_use]
pub struct DfsChecker<M: Model>(Options<M>);

impl_checker_options!(DfsChecker);
impl_symmetry_options!(DfsChecker);

impl<M: Model> DfsChecker<M> {
    /// Starts depth-first search. This can use less memory than [`BfsChecker`]
    /// but does not guarantee shortest paths.
    ///
    /// This blocks until all workers have joined.
    ///
    /// # Panics
    ///
    /// Panics for an invalid or unsupported [`Specification`]. Panics in the
    /// model and its predicates propagate to the caller.
    pub fn check<'m>(&self, model: &'m M, spec: &SpecificationFor<'_, 'm, M>) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        self.execute(model, spec, None)
    }

    /// Report progress on the calling thread and call [`ProgressReporter::finish`]
    /// with the final report before returning it.
    ///
    /// # Panics
    ///
    /// See [`Self::check`]. Panics in the reporter also propagate to the caller.
    pub fn check_with_reporter<'m>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        mut reporter: impl ProgressReporter<M>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        self.execute(model, spec, Some(&mut reporter))
    }

    fn execute<'m>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        reporter: Option<&mut dyn ProgressReporter<M>>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
    {
        let context = CheckContext::new(self.0.timeout, model, spec);
        drive(&context, reporter, |workers, context| {
            dfs::DfsRun::spawn(workers, &self.0, context)
        })
    }
}

/// Repeated simulations using a seed and a strategy for choosing actions.
#[must_use]
pub struct Simulator<M: Model>(Options<M>);

impl_checker_options!(Simulator);
impl_symmetry_options!(Simulator);

impl<M: Model> Simulator<M> {
    /// Sample execution paths from initial states to reach deep states in models
    /// that are too large to check exhaustively.
    /// With an empty specification and no state budget, each worker
    /// samples one trace.
    /// A depth limit applies to each trace. The simulator can start new traces
    /// indefinitely unless you set a state budget or timeout.
    ///
    /// This blocks until all workers have joined.
    ///
    /// # Panics
    ///
    /// Panics for an invalid or unsupported [`Specification`]. Panics in the
    /// model and its predicates propagate to the caller.
    pub fn check<'m, C>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        seed: u64,
        chooser: C,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
        C: Chooser<M>,
    {
        self.execute(model, spec, seed, chooser, None)
    }

    /// Report progress on the calling thread and call [`ProgressReporter::finish`]
    /// with the final report before returning it.
    ///
    /// # Panics
    ///
    /// See [`Self::check`]. Panics in the reporter also propagate to the caller.
    pub fn check_with_reporter<'m, C>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        seed: u64,
        chooser: C,
        mut reporter: impl ProgressReporter<M>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
        C: Chooser<M>,
    {
        self.execute(model, spec, seed, chooser, Some(&mut reporter))
    }

    fn execute<'m, C>(
        &self,
        model: &'m M,
        spec: &SpecificationFor<'_, 'm, M>,
        seed: u64,
        chooser: C,
        reporter: Option<&mut dyn ProgressReporter<M>>,
    ) -> Report<'m, M>
    where
        M: Model + Send + Sync,
        M::State: Hash + Send + Sync + Clone + PartialEq,
        C: Chooser<M>,
    {
        for property in spec.properties {
            assert!(
                property.expectation != Expectation::Reachable,
                "Cannot verify {:?}: always_reachable requires BFS or DFS",
                property.name
            );
        }
        let context = CheckContext::new(self.0.timeout, model, spec);
        drive(&context, reporter, |workers, context| {
            simulation::SimulationRun::spawn(workers, &self.0, context, seed, chooser)
        })
    }
}

/// The overall status of a check. A completed check can still have
/// unresolved properties. See [`Report::verdict`] for individual results.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// A progress callback is observing the check.
    Running,
    /// The search exhausted the state space and resolved every property.
    Exhaustive,
    /// All requested properties were decided without exhaustive exploration.
    Conclusive,
    /// Some requested work remains unresolved.
    Incomplete(StopReason),
}

/// Why a check left work unresolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    /// The reporter requested cancellation.
    Cancelled,
    /// The deadline expired.
    Timeout,
    /// The search reached its state budget.
    StateLimit,
    /// A depth cutoff prevented expansion.
    DepthLimit,
    /// The configured discovery condition was met.
    FinishWhen,
    /// The simulator sampled paths without exhausting the model.
    Simulation,
}

/// The outcome of checking an individual property.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    /// The property holds.
    Satisfied,
    /// The property fails.
    Violated,
    /// The search has established neither outcome.
    Unknown,
}

/// Statistics, discoveries, and verdicts during and after a check.
///
/// An example satisfies a `sometimes` property. A counterexample refutes a
/// universal property. Only a completed search for that property can
/// establish that no such path exists.
///
/// ```
/// # use stateright::*;
/// # let model = ();
/// let report = model.check(&Specification::new(&[Property::sometimes("goal", &|_| true)]));
/// assert_eq!(report.verdict("goal"), Verdict::Satisfied);
/// report.assert_properties();
/// ```
pub struct Report<'m, M: Model> {
    status: Status,
    absent: HashSet<&'static str>,
    model: &'m M,
    properties: Vec<Property<'m, M::State>>,
    assuming: Vec<Fairness<'m, M::Action>>,
    elapsed: Duration,
    reachability: bool,
    states: usize,
    unique: usize,
    depth: usize,
    discoveries: HashMap<&'static str, Path<M::State, M::Action>>,
    discovery_indices: HashMap<&'static str, Box<[usize]>>,
}
impl<M: Model> Report<'_, M> {
    fn update(&mut self, run: &impl Run, elapsed: Duration, context: &CheckContext<'_, '_, M>)
    where
        M::State: Clone + PartialEq,
    {
        // A temporal search returns Ok(()) when it rules out a counterexample.
        // Err leaves the verdict unknown. complete() uses the stop reason.
        for (&name, result) in context.temporal.lock().iter() {
            if result.is_ok() {
                self.absent.insert(name);
            }
        }
        self.elapsed = elapsed;
        self.states = run.state_count();
        self.unique = run.unique_state_count();
        self.depth = run.max_depth();
        self.reachability = run.checks_reachability();
        // Workers publish the first witness for each property. Release the map
        // guard before replaying a new path through user code.
        for property in &self.properties {
            if self.discoveries.contains_key(property.name) {
                continue;
            }
            let discovery = run
                .discoveries()
                .get(property.name)
                .map(|d| d.value().clone());
            if let Some((indices, loop_start)) = discovery {
                let path =
                    Path::from_action_indices(self.model, &indices).with_loop_start(loop_start);
                self.discoveries.insert(property.name, path);
                self.discovery_indices
                    .insert(property.name, indices.into_boxed_slice());
            }
        }
    }
}

fn drive<'m, 'env, M: Model, R: Run>(
    context: &'env CheckContext<'m, 'env, M>,
    mut reporter: Option<&mut dyn ProgressReporter<M>>,
    start: impl for<'s> FnOnce(&mut WorkerGroup<'s, 'env>, &'env CheckContext<'m, 'env, M>) -> R,
) -> Report<'m, M>
where
    'm: 'env,
    M::State: Clone + PartialEq,
{
    let began = Instant::now();
    let mut report = Report {
        status: Status::Running,
        absent: HashSet::new(),
        model: context.model,
        properties: context.spec.properties.to_vec(),
        assuming: context.spec.assuming.to_vec(),
        elapsed: Duration::ZERO,
        states: 0,
        unique: 0,
        depth: 0,
        reachability: false,
        discoveries: HashMap::new(),
        discovery_indices: HashMap::new(),
    };
    let run = worker_group::run(
        &context.shutdown.stop,
        |workers| start(workers, context),
        |run, waker| {
            let Some(reporter) = reporter.as_deref_mut() else {
                return ControlFlow::Break(());
            };
            if let Some(waker) = waker {
                reporter.set_waker(waker);
            }
            report.update(run, began.elapsed(), context);
            if reporter.progress(&report).is_break() {
                context.shutdown.request(StopReason::Cancelled);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(reporter.interval())
        },
    );
    report.update(&run, began.elapsed(), context);
    report.complete(context);
    if let Some(reporter) = reporter {
        reporter.finish(&report);
    }
    report
}

trait Run {
    /// Indicate how many states have been generated including repeats. Always greater than or
    /// equal to [`Run::unique_state_count`].
    fn state_count(&self) -> usize;

    /// Indicates how many unique states have been generated. Always less than or equal to
    /// [`Run::state_count`].
    fn unique_state_count(&self) -> usize;

    /// Indicates the maximum depth that has been explored.
    fn max_depth(&self) -> usize;

    fn discoveries(&self) -> &dashmap::DashMap<&'static str, Discovery>;

    /// Whether this checker supports [`Property::always_reachable`].
    /// Defaults to `false` so that checkers must explicitly opt in.
    fn checks_reachability(&self) -> bool {
        false
    }
}

impl<M: Model> Report<'_, M> {
    /// The borrowed model.
    pub fn model(&self) -> &M {
        self.model
    }
    /// The properties and fairness assumptions used for this check.
    pub fn specification(&self) -> SpecificationFor<'_, '_, M> {
        Specification {
            properties: &self.properties,
            assuming: &self.assuming,
        }
    }
    /// Generated states including repeats.
    pub fn state_count(&self) -> usize {
        self.states
    }
    /// Distinct states generated. Simulation reports the total count because
    /// it does not retain all visited states.
    pub fn unique_state_count(&self) -> usize {
        self.unique
    }
    /// Greatest depth reached.
    pub fn max_depth(&self) -> usize {
        self.depth
    }
    /// Whether this engine checks reachability.
    pub fn checks_reachability(&self) -> bool {
        self.reachability
    }

    /// Elapsed time at this snapshot.
    pub fn duration(&self) -> Duration {
        self.elapsed
    }
    /// Borrow the path found for this property. If there is no path,
    /// [`Self::verdict`] tells you whether the search ruled out a discovery
    /// or the property is still unresolved.
    ///
    /// Use [`Path::states`] and [`Path::actions`] to inspect the path.
    pub fn discovery(&self, name: &str) -> Option<&Path<M::State, M::Action>> {
        self.discoveries.get(name)
    }
    /// Encode the initial state and action indices the checker chose for
    /// this discovery. Unlike [`Path::encode`], this preserves the exact
    /// choices even when the model offers the same action more than once.
    /// Returns `None` if there is no discovery for this name.
    pub fn encode_discovery(&self, name: &str) -> Option<String> {
        self.discovery_indices
            .get(name)
            .map(|indices| path::encode_indices(indices.iter().copied()))
    }
    /// Inspect all paths without copying them.
    pub fn discoveries(&self) -> &HashMap<&'static str, Path<M::State, M::Action>> {
        &self.discoveries
    }

    fn complete(&mut self, context: &CheckContext<'_, '_, M>) {
        // Each temporal property has its own search. Only always and
        // sometimes depend on exhausting the shared state traversal.
        let skipped = context.skipped.get().copied();
        if skipped.is_none() {
            for p in &self.properties {
                if matches!(p.expectation, Expectation::Always | Expectation::Sometimes)
                    && !self.discoveries.contains_key(p.name)
                {
                    self.absent.insert(p.name);
                }
            }
        }
        let reason = skipped.or_else(|| {
            let temporal = context.temporal.lock();
            self.properties
                .iter()
                .find_map(|p| temporal.get(p.name)?.err())
        });
        let resolved = self.discoveries.len() + self.absent.len();
        self.status = match reason {
            None => Status::Exhaustive,
            Some(_) if resolved > 0 && resolved == self.properties.len() => Status::Conclusive,
            Some(why) => Status::Incomplete(why),
        };
    }

    /// Only progress callbacks see [`Status::Running`].
    /// Cancellation and search limits do not invalidate conclusions
    /// already established by the search.
    pub fn status(&self) -> Status {
        self.status
    }

    /// Panics unless the search exhausted the state space.
    pub fn assert_exhaustive(&self) {
        assert_eq!(
            self.status,
            Status::Exhaustive,
            "expected exhaustive exploration"
        );
    }

    fn property(&self, name: &str) -> &Property<'_, M::State> {
        self.properties
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("Unknown property {name:?}"))
    }

    /// Whether a discovery would be an example or a counterexample.
    /// Panics if the specification has no property with this name.
    pub fn discovery_classification(&self, name: &str) -> DiscoveryClassification {
        let property = self.property(name);
        if property.expectation.discovery_is_failure() {
            DiscoveryClassification::Counterexample
        } else {
            DiscoveryClassification::Example
        }
    }

    /// Returns the current verdict. Panics for a name outside the specification.
    pub fn verdict(&self, name: &str) -> Verdict {
        let example = !self.property(name).expectation.discovery_is_failure();
        let found = self.discoveries.contains_key(name);
        if !found && !self.absent.contains(name) {
            Verdict::Unknown
        } else if found == example {
            Verdict::Satisfied
        } else {
            Verdict::Violated
        }
    }

    /// Panics on a violated or unknown property. An empty specification
    /// requests traversal, so it requires exhaustive exploration.
    pub fn assert_properties(&self)
    where
        M::Action: Debug,
        M::State: Debug,
    {
        if self.properties.is_empty() {
            self.assert_exhaustive();
        }
        for p in &self.properties {
            match self.verdict(p.name) {
                Verdict::Satisfied => {}
                Verdict::Unknown => panic!("Unknown verdict for {:?} ({:?})", p.name, self.status),
                Verdict::Violated if p.expectation.discovery_is_failure() => {
                    self.assert_no_discovery(p.name)
                }
                Verdict::Violated => panic!("No example for {:?}", p.name),
            }
        }
    }

    /// Borrow the path found for this property. Panics if no discovery was recorded.
    pub fn assert_any_discovery(&self, name: &str) -> &Path<M::State, M::Action> {
        self.discovery(name)
            .unwrap_or_else(|| panic!("Discovery for {name:?} not found."))
    }

    /// Asserts that the search ruled out a discovery for this property.
    ///
    /// Panics if a discovery exists, the verdict is unknown, or the
    /// property name is absent from the specification.
    pub fn assert_no_discovery(&self, name: &str)
    where
        M::Action: Debug,
        M::State: Debug,
    {
        if let Some(found) = self.discoveries.get(name) {
            panic!(
                "Unexpected \"{}\" {} {}Last state: {:?}\n",
                name,
                self.discovery_classification(name),
                found,
                found.last_state()
            );
        }
        self.property(name);
        assert!(
            self.absent.contains(name),
            "Cannot establish absence for {name:?} ({:?})",
            self.status
        );
    }

    /// Panics if the specified actions do not result in a discovery for the specified property
    /// name.
    pub fn assert_discovery(&self, name: &'static str, actions: Vec<M::Action>)
    where
        M::State: Debug + Hash + PartialEq + Clone,
        M::Action: Debug + PartialEq,
    {
        let mut additional_info: Vec<&'static str> = Vec::new();

        let found = self.assert_any_discovery(name);
        for init_state in self.model().init_states() {
            if let Some(path) = Path::from_actions(self.model(), init_state, &actions) {
                let spec = self.specification();
                let property = spec.properties.iter().find(|p| p.name == name).unwrap();
                match property.expectation {
                    Expectation::Always => {
                        if !(property.condition)(path.last_state()) {
                            return;
                        }
                    }
                    Expectation::Eventually => {
                        if falsifies(self.model(), spec.assuming, property, &path.into_vec()) {
                            return;
                        }
                        additional_info.push(
                            "incorrect counterexample satisfies eventually property, \
                             or neither ends nor ends in a fair cycle",
                        );
                    }
                    Expectation::Sometimes => {
                        if (property.condition)(path.last_state()) {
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
            found.actions().collect::<Vec<_>>()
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
fn reaches<M: Model>(model: &M, state: &M::State, condition: Predicate<'_, M::State>) -> bool
where
    M::State: Hash + Clone,
{
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![state.clone()];
    while let Some(s) = pending.pop() {
        if condition(&s) {
            return true;
        }
        if seen.insert(crate::fingerprint(&s)) {
            pending.extend(model.next_states(&s));
        }
    }
    false
}

/// Whether a path from an init state falsifies an `eventually` property: its condition never holds
/// after the init state, or after a state satisfying its trigger, on a path that ends in a state
/// with no successors or in a cycle that is fair to each class of [`Specification::assuming`]. A cycle
/// repeats, so its condition must not hold anywhere on it.
fn falsifies<M: Model>(
    model: &M,
    fairness: &[Fairness<'_, M::Action>],
    property: &Property<'_, M::State>,
    path: &[(M::State, Option<M::Action>)],
) -> bool
where
    M::State: PartialEq,
{
    let next = |s: &M::State| -> Vec<M::Action> {
        model.next_steps(s).into_iter().map(|(a, _)| a).collect()
    };
    let (last, rest) = path.split_last().unwrap();
    let ends = next(&last.0).is_empty().then_some(rest.len());
    let loops = (0..rest.len()).filter(|&j| {
        rest[j].0 == last.0
            && fairness.iter().all(|f| {
                let cycle = &path[j..];
                let enabled = |s: &M::State| next(s).iter().any(|a| (f.0)(a));
                cycle
                    .iter()
                    .any(|(_, a)| a.as_ref().is_some_and(|a| (f.0)(a)))
                    || if f.1 {
                        !cycle.iter().any(|(s, _)| enabled(s))
                    } else {
                        cycle.iter().any(|(s, _)| !enabled(s))
                    }
            })
    });
    ends.into_iter().chain(loops).any(|end| {
        (0..path.len()).any(|i| {
            property.trigger.map_or(i == 0, |t| t(&path[i].0))
                && path[i.min(end)..]
                    .iter()
                    .all(|(s, _)| !(property.condition)(s))
        })
    })
}

#[cfg(test)]
mod test_check {
    use super::{BfsChecker, DfsChecker, Simulator, UniformChooser};
    use crate::test_util::Chain;
    use crate::{Model, Property, Specification};
    use std::panic::{catch_unwind, panic_any};
    use std::thread;

    #[test]
    fn simultaneous_checks_borrow_the_same_model() {
        let limit = 8;
        let model = Chain { limit: &limit };
        let target = |state: &usize| *state == limit;
        let properties = [Property::sometimes("target", &target)];
        let spec = Specification::new(&properties);
        thread::scope(|scope| {
            scope.spawn(|| {
                model
                    .check(&spec)
                    .assert_discovery("target", vec![(); limit])
            });
            DfsChecker::default()
                .check(&model, &spec)
                .assert_properties();
        });
        Simulator::default()
            .check(&model, &spec, 42, UniformChooser)
            .assert_properties();
    }

    #[test]
    fn one_model_can_be_checked_against_different_properties() {
        let model = Chain { limit: &3 };
        let reaches = |target: usize| {
            let at_target = |state: &usize| *state == target;
            model
                .check(&Specification::new(&[Property::sometimes(
                    "target", &at_target,
                )]))
                .discovery("target")
                .map(|path| path.states().copied().collect::<Vec<_>>())
        };
        assert_eq!(reaches(2).unwrap(), vec![0, 1, 2]);
        assert!(reaches(4).is_none());
    }

    #[test]
    #[should_panic(expected = "Property with name 'target' already exists")]
    fn rejects_duplicate_property_names() {
        let properties = [
            Property::always("target", &|_| true),
            Property::sometimes("target", &|_| false),
        ];
        Chain { limit: &3 }.check(&Specification::new(&properties));
    }

    #[test]
    fn traversal_without_properties_continues_past_the_first_batch() {
        let model = Chain { limit: &2_000 };
        let spec = Specification::new(&[]);
        for threads in [1, 4] {
            let bfs = BfsChecker::default().threads(threads).check(&model, &spec);
            let dfs = DfsChecker::default().threads(threads).check(&model, &spec);
            assert_eq!(bfs.unique_state_count(), 2_001);
            assert_eq!(dfs.unique_state_count(), 2_001);
        }
    }

    #[test]
    fn liveness_panic_stops_parallel_search_and_preserves_the_payload() {
        let model = Chain { limit: &usize::MAX };
        let result = catch_unwind(|| {
            BfsChecker::default().threads(4).check(
                &model,
                &Specification::new(&[Property::eventually("finish", &|_| panic_any(17_u32))]),
            );
        });
        assert_eq!(result.unwrap_err().downcast_ref::<u32>(), Some(&17));
    }
}

#[cfg(test)]
mod test_eventually_property_checker {
    use super::falsifies;
    use crate::test_util::dgraph::DGraph;
    use crate::{
        BfsChecker, DfsChecker, Fairness, Model, Path, Property, Specification, StateRecorder,
        Verdict,
    };

    #[test]
    fn depth_limit_does_not_cause_an_eventuality_violation() {
        let properties = [Property::eventually("reach 3", &|s| *s == 3)];
        let spec = Specification::new(&properties);
        let graph = DGraph::default().with_path(vec![0, 1, 2, 3]);
        let (bfs, bfs_visited) = StateRecorder::new_with_accessor();
        let (dfs, dfs_visited) = StateRecorder::new_with_accessor();
        for report in [
            BfsChecker::default()
                .target_max_depth(3)
                .visitor(bfs)
                .check(&graph, &spec),
            DfsChecker::default()
                .target_max_depth(3)
                .visitor(dfs)
                .check(&graph, &spec),
        ] {
            assert_eq!(report.max_depth(), 3);
            assert_eq!(report.verdict("reach 3"), Verdict::Unknown);
            assert!(report.discovery("reach 3").is_none());
        }
        // The initial state has depth 1, so state 2 reaches the cutoff before it is visited.
        assert_eq!(bfs_visited(), vec![0, 1]);
        assert_eq!(dfs_visited(), vec![0, 1]);
    }

    const EVENTUALLY_ODD: Property<u8> = Property::eventually("odd", &|s| s % 2 == 1);
    const EVENTUALLY_ODD_SPEC: Specification<u8, u8> = Specification::new(&[EVENTUALLY_ODD]);
    const TWO_LEADS_TO_ODD_SPEC: Specification<u8, u8> =
        Specification::new(&[Property::leads_to("odd", &|s| *s == 2, &|s| s % 2 == 1)]);

    #[test]
    fn can_validate_leads_to() {
        // 0 never reaches an odd state, but 2 does.
        DGraph::default()
            .with_path(vec![0, 0])
            .with_path(vec![4, 2, 3, 2])
            .check(&TWO_LEADS_TO_ODD_SPEC)
            .assert_properties();
    }

    #[test]
    fn can_discover_leads_to_counterexample() {
        // 1 is odd, but no state after 2 is.
        let graph = DGraph::default().with_path(vec![1, 2, 4, 2]);
        let report = graph.check(&TWO_LEADS_TO_ODD_SPEC);
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(1));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), [1, 2, 4, 2]);
        // 4 starts the path before 5 and starts the cycle after 2.
        let graph = DGraph::default().with_path(vec![4, 5, 2, 4, 6, 4]);
        let report = graph.check(&TWO_LEADS_TO_ODD_SPEC);
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(3));
        assert_eq!(
            path.states().copied().collect::<Vec<_>>(),
            [4, 5, 2, 4, 6, 4]
        );
    }

    #[test]
    fn validates_eventuality_on_finite_paths() {
        DGraph::default()
            .with_path(vec![1]) // satisfied at a terminal initial state
            .with_path(vec![3, 8]) // satisfied at a nonterminal initial state
            .with_path(vec![2, 6, 7]) // satisfied at a terminal successor
            .with_path(vec![4, 9, 10]) // satisfied at a nonterminal successor
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
        // Repeat with distinct state spaces since stateful checking skips visited states.
        DGraph::default()
            .with_path(vec![1])
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
        DGraph::default()
            .with_path(vec![3, 8])
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
        DGraph::default()
            .with_path(vec![2, 6, 7])
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
        DGraph::default()
            .with_path(vec![4, 9, 10])
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
    }

    #[test]
    fn finds_eventuality_violations_on_finite_paths() {
        assert_eq!(
            DGraph::default()
                .with_path(vec![0, 1])
                .with_path(vec![0, 2])
                .check(&EVENTUALLY_ODD_SPEC)
                .assert_any_discovery("odd")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert_eq!(
            DGraph::default()
                .with_path(vec![0, 1])
                .with_path(vec![2, 4])
                .check(&EVENTUALLY_ODD_SPEC)
                .assert_any_discovery("odd")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![2, 4]
        );
        assert_eq!(
            DGraph::default()
                .with_path(vec![0, 1, 4, 6])
                .with_path(vec![2, 4, 8])
                .check(&EVENTUALLY_ODD_SPEC)
                .assert_any_discovery("odd")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![2, 4, 6]
        );
    }

    #[test]
    fn can_discover_counterexample_when_revisiting_a_state() {
        let graph = DGraph::default().with_path(vec![0, 2, 4, 2]);
        let bfs = BfsChecker::default().check(&graph, &EVENTUALLY_ODD_SPEC);
        let dfs = DfsChecker::default().check(&graph, &EVENTUALLY_ODD_SPEC);
        for path in [bfs.discovery("odd"), dfs.discovery("odd")] {
            let path = path.unwrap();
            assert_eq!(path.loop_start(), Some(1));
            assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 2, 4, 2]);
        }
        bfs.assert_discovery("odd", vec![2, 4, 2]);
        // Revisiting 4 on a path where no state is odd, after first visiting it from 1.
        assert_eq!(
            DGraph::default()
                .with_path(vec![0, 2, 4])
                .with_path(vec![1, 4, 6])
                .check(&EVENTUALLY_ODD_SPEC)
                .assert_any_discovery("odd")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 2, 4, 6]
        );
    }

    #[test]
    fn can_validate_cycles_that_satisfy_the_property() {
        DGraph::default()
            .with_path(vec![0, 2, 3, 2])
            .with_path(vec![4, 5, 4])
            .check(&EVENTUALLY_ODD_SPEC)
            .assert_properties();
    }
    #[test]
    fn can_discover_counterexample_only_on_fair_cycles() {
        // 0 and 2 cycle, and both can move to 1.
        let graph = DGraph::default()
            .with_path(vec![0, 2, 0, 1])
            .with_path(vec![2, 1]);
        let report = graph.check(&EVENTUALLY_ODD_SPEC);
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), [0, 2, 0]);
        // A fair move to 1 is never taken although it stays enabled.
        graph
            .check(&Specification {
                properties: &[EVENTUALLY_ODD],
                assuming: &[Fairness::weak(&|a| *a == 1)],
            })
            .assert_properties();
        // A fair move to an even state is taken.
        let report = graph.check(&Specification {
            properties: &[EVENTUALLY_ODD],
            assuming: &[Fairness::weak(&|a| a % 2 == 0)],
        });
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.states().copied().collect::<Vec<_>>(), vec![0, 2, 0]);
        // Passing 4 disables the fair move to 1.
        let graph = DGraph::default()
            .with_path(vec![0, 2, 4, 0, 1])
            .with_path(vec![2, 1]);
        let report = graph.check(&Specification {
            properties: &[EVENTUALLY_ODD],
            assuming: &[Fairness::weak(&|a| *a == 1)],
        });
        let path = report.assert_any_discovery("odd");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), [0, 2, 4, 0]);
    }

    #[test]
    fn can_ignore_cycles_that_strong_fairness_rules_out() {
        // 0 and 1 alternate, and only 1 can move to 3: the move is enabled again and again, but not
        // throughout.
        let properties = [Property::eventually("three", &|s| *s == 3)];
        let graph = DGraph::default()
            .with_path(vec![0, 1, 0])
            .with_path(vec![1, 3]);
        let report = graph.check(&Specification {
            properties: &properties,
            assuming: &[Fairness::weak(&|a| *a == 3)],
        });
        let path = report.assert_any_discovery("three");
        assert_eq!(path.loop_start(), Some(0));
        assert_eq!(path.states().copied().collect::<Vec<_>>(), [0, 1, 0]);
        graph
            .check(&Specification {
                properties: &properties,
                assuming: &[Fairness::strong(&|a| *a == 3)],
            })
            .assert_properties();
    }

    #[test]
    fn finds_a_fair_subcycle_under_strong_fairness() {
        // A cycle through 2, which can move to 5, is unfair, but 0 and 4 still cycle without it.
        let graph = DGraph::default()
            .with_path(vec![0, 2, 0, 4, 0])
            .with_path(vec![2, 5]);
        let report = graph.check(&Specification {
            properties: &[Property::eventually("five", &|s| *s == 5)],
            assuming: &[Fairness::strong(&|a| *a == 5)],
        });
        let path = report.assert_any_discovery("five");
        let start = path.loop_start().unwrap();
        assert!(path.states().skip(start).all(|s| *s != 2), "{path:?}");
    }

    #[test]
    fn report_retains_fairness_assumptions() {
        // Staying at 0 forever ignores the enabled move to 2. Staying at 1 is fair.
        let graph = DGraph::default()
            .with_path(vec![0, 0, 2])
            .with_path(vec![0, 1, 1]);
        let target = 2;
        let reached = |s: &u8| *s == target;
        let advance = |a: &u8| *a == target;
        let report = {
            let properties = [Property::eventually("target", &reached)];
            let assuming = [Fairness::weak(&advance)];
            graph.check(&Specification {
                properties: &properties,
                assuming: &assuming,
            })
        };
        report.assert_discovery("target", vec![1, 1]);
        let unfair = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            report.assert_discovery("target", vec![0]);
        }));
        assert!(unfair.is_err());
    }

    #[test]
    fn can_validate_counterexamples_against_fairness() {
        let graph = DGraph::default()
            .with_path(vec![0, 2, 0, 1])
            .with_path(vec![2, 1]);
        let path = Path::from_actions(&graph, 0, &[2, 0]).unwrap().into_vec();
        let weak = [Fairness::weak(&|a: &u8| *a == 1)];
        assert!(falsifies(&graph, &[], &EVENTUALLY_ODD, &path));
        assert!(!falsifies(&graph, &weak, &EVENTUALLY_ODD, &path));

        // On this cycle only 0 can move to 1.
        let flicker = DGraph::default().with_path(vec![0, 2, 0, 1]);
        let path = Path::from_actions(&flicker, 0, &[2, 0]).unwrap().into_vec();
        let strong = [Fairness::strong(&|a: &u8| *a == 1)];
        assert!(falsifies(&flicker, &weak, &EVENTUALLY_ODD, &path));
        assert!(!falsifies(&flicker, &strong, &EVENTUALLY_ODD, &path));
    }

    type Condition = crate::Predicate<'static, u8>;

    /// Whether a cycle through `set` is fair: one on which each weak class is taken or disabled
    /// somewhere, and each strong class enabled anywhere is taken. A component with a strong class
    /// that is enabled but never taken is tried again without the states that enable it.
    fn fair_cycle(
        set: &[usize],
        edges: &[(u8, u8)],
        weak: &[Condition],
        strong: &[Condition],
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
            let enabled = |m: usize, f: &Condition| successors(m).any(|t| f(&(t as u8)));
            let taken = |f: &Condition| {
                members
                    .iter()
                    .any(|&m| successors(m).any(|t| members.contains(&t) && f(&(t as u8))))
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
            unmet.is_empty() || fair_cycle(&rest, edges, weak, strong)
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
        let classes: [Condition; 3] = [&|a| a % 3 == 0, &|a| *a < 3, &|a| *a == 5];
        let triggers: [Option<Condition>; 3] = [None, Some(&|s| *s == 2), Some(&|s| s % 3 == 0)];
        for _ in 0..4_000 {
            let trigger = triggers[random(3) as usize];
            let mut graph = DGraph::default();
            let mut assuming = Vec::new();
            let properties = [match trigger {
                None => EVENTUALLY_ODD,
                Some(trigger) => Property::leads_to("odd", trigger, &|s| s % 2 == 1),
            }];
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
                        assuming.push(Fairness::weak(class));
                    }
                    1 => {
                        strong.push(class);
                        assuming.push(Fairness::strong(class));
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
                            Some(trigger) => reachable[s] && trigger(&(s as u8)),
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
                || fair_cycle(&states, &edges, &weak, &strong);
            let report = graph.check(&Specification {
                properties: &properties,
                assuming: &assuming,
            });
            let discovery = report.discovery("odd");
            assert_eq!(
                discovery.is_some(),
                falsified,
                "inits={inits:?} edges={edges:?} weak={} strong={}",
                weak.len(),
                strong.len()
            );
            if let Some(path) = discovery {
                if let Some(i) = path.loop_start() {
                    assert_eq!(path.states().nth(i), Some(path.last_state()));
                }
                report.assert_discovery("odd", path.actions().copied().collect());
            }
        }
    }

    #[test]
    fn retains_discoveries_when_checking_multiple_properties() {
        assert_eq!(
            DGraph::default()
                .with_path(vec![12, 14])
                .with_path(vec![12, 15])
                .check(&Specification::new(&[
                    EVENTUALLY_ODD,
                    Property::always("ge_10", &|s| *s >= 10)
                ]))
                .assert_any_discovery("odd")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![12, 14]
        )
    }
}

#[cfg(test)]
mod test_first_discovery {
    use crate::test_util::dgraph::DGraph;
    use crate::{BfsChecker, DfsChecker, Property, Specification};

    #[test]
    fn retains_the_first_counterexample_as_search_continues() {
        // "six" is never reached, so the check visits every violating state.
        let properties = [
            Property::always("below 2", &|s| *s < 2),
            Property::sometimes("six", &|s| *s == 6),
        ];
        let spec = Specification::new(&properties);
        let graph = DGraph::default().with_path(vec![0, 1, 2, 3, 4]);
        let bfs = BfsChecker::default().check(&graph, &spec);
        assert_eq!(
            bfs.assert_any_discovery("below 2")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let dfs = DfsChecker::default().check(&graph, &spec);
        assert_eq!(
            dfs.assert_any_discovery("below 2")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }
}

#[cfg(test)]
mod test_reachable_property_checker {
    use crate::test_util::dgraph::DGraph;
    use crate::{BfsChecker, DfsChecker, Model, Property, Specification, Verdict};

    const ZERO_REACHABLE: Specification<u8, u8> =
        Specification::new(&[Property::always_reachable("zero", &|s| *s == 0)]);

    fn zero_becomes_unreachable() -> DGraph {
        DGraph::default().with_path(vec![0, 1])
    }

    #[test]
    fn both_exhaustive_checkers_detect_that_zero_becomes_unreachable() {
        let graph = zero_becomes_unreachable();
        let bfs = BfsChecker::default().check(&graph, &ZERO_REACHABLE);
        let dfs = DfsChecker::default().check(&graph, &ZERO_REACHABLE);
        assert!(bfs.checks_reachability() && dfs.checks_reachability());
        bfs.assert_discovery("zero", vec![1]);
        dfs.assert_discovery("zero", vec![1]);
    }

    #[test]
    fn validates_reachability_from_every_state() {
        DGraph::default()
            .with_path(vec![0, 1, 2, 0])
            .with_path(vec![0, 3, 0])
            .check(&ZERO_REACHABLE)
            .assert_properties();
    }

    #[test]
    fn can_discover_a_dead_end_or_a_cycle_that_never_returns() {
        let graph = DGraph::default()
            .with_path(vec![0, 1, 0])
            .with_path(vec![0, 2]);
        let report = graph.check(&ZERO_REACHABLE);
        assert_eq!(
            report
                .assert_any_discovery("zero")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        report.assert_discovery("zero", vec![2]);
        let graph = DGraph::default().with_path(vec![0, 1, 2, 1]);
        let report = graph.check(&ZERO_REACHABLE);
        assert_eq!(
            report
                .assert_any_discovery("zero")
                .states()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn depth_cutoff_leaves_reachability_unknown() {
        let graph = DGraph::default().with_path(vec![0, 1, 2, 3, 0]);
        let report = BfsChecker::default()
            .target_max_depth(3)
            .check(&graph, &ZERO_REACHABLE);
        assert_eq!(report.verdict("zero"), Verdict::Unknown);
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
            let mut graph = DGraph::default();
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
            let report = graph.check(&ZERO_REACHABLE);
            let discovery = report.discovery("zero");
            assert_eq!(
                discovery.is_some(),
                trapped,
                "inits={inits:?} edges={edges:?}"
            );
            if let Some(path) = discovery {
                report.assert_discovery("zero", path.actions().copied().collect());
            }
        }
    }
}

#[cfg(test)]
mod test_path {
    use super::*;
    use crate::restrict;
    use crate::test_util::detour;
    use crate::test_util::linear_equation_solver::Grid;

    #[test]
    #[should_panic(expected = "Invalid discovery")]
    fn assert_discovery_rejects_paths_through_excluded_states() {
        let graph = detour();
        let model = restrict(&graph, |s| *s != 1);
        let report = model.check(&Specification::new(&[Property::sometimes("two", &|s| {
            *s == 2
        })]));
        report.assert_discovery("two", vec![1, 2]);
    }

    #[test]
    fn can_build_path_from_action_indices() {
        let model = Grid;
        let action_indices = vec![
            0, // init state index: (0, 0)
            0, // action index 0: IncreaseX
            0, // action index 0: IncreaseX
            1, // action index 1: IncreaseY
        ];
        let path = Path::from_action_indices(&model, &action_indices);
        assert_eq!(path.last_state(), &(2, 1));
        assert_eq!(Some(path), Path::try_from_indices(&model, action_indices));
        assert_eq!(Path::try_from_indices(&model, []), None);
        assert_eq!(Path::try_from_indices(&model, [0, usize::MAX]), None);
    }
}

#[cfg(test)]
mod test_report {
    use crate::test_util::dgraph::DGraph;
    use crate::{
        BfsChecker, DfsChecker, Property, Specification,
        report::WriteReporter,
        test_util::linear_equation_solver::{Grid, solvable},
    };

    #[test]
    fn report_includes_property_names_and_paths() {
        // BFS
        let mut written: Vec<u8> = Vec::new();
        let model = Grid;
        BfsChecker::default().check_with_reporter(
            &model,
            &Specification::new(&[solvable::<2, 10, 14>()]),
            WriteReporter::new(&mut written),
        );
        let output = String::from_utf8(written).unwrap();
        assert_eq!(output.matches("Conclusive.").count(), 1);
        // We skip verification of the initial "Checking" message due to execution timing uncertainty.
        // The reporter's periodic reporting mechanism may not have enough time to emit the initial
        // status message if model checking completes too quickly.
        assert!(
            output.contains("Conclusive. states=15, unique=12, depth=4, sec="),
            "Output did not contain expected completion message (see test). output={output:?}`"
        );
        assert!(
            output.ends_with(
                "\
                Discovered \"solvable\" example Path[3]:\n\
                - IncreaseX\n\
                - IncreaseX\n\
                - IncreaseY\n\
                Replay path: 0/0/0/1\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );

        // A counterexample that ends in a cycle
        let mut written: Vec<u8> = Vec::new();
        let graph = DGraph::default().with_path(vec![0, 2, 4, 2]);
        BfsChecker::default().check_with_reporter(
            &graph,
            &Specification::new(&[Property::eventually("odd", &|s| s % 2 == 1)]),
            WriteReporter::new(&mut written),
        );
        let output = String::from_utf8(written).unwrap();
        assert!(
            output.ends_with(
                "\
                Discovered \"odd\" counterexample Path[3]:\n\
                - 2\n\
                Loop:\n\
                - 4\n\
                - 2\n\
                Replay path: 0/0/0/0\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );

        // DFS
        let mut written: Vec<u8> = Vec::new();
        let model = Grid;
        DfsChecker::default().check_with_reporter(
            &model,
            &Specification::new(&[solvable::<2, 10, 14>()]),
            WriteReporter::new(&mut written),
        );
        let output = String::from_utf8(written).unwrap();
        assert!(
            output.contains("Conclusive. states=55, unique=55, depth=28, sec="),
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
                Replay path: 0/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1/1\n"
            ),
            "Output did not end as expected (see test). output={output:?}`"
        );
    }
}

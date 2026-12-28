//! A library for model checking systems, with an emphasis on distributed systems.
//!
//! Most of the docs are here, but a short book is being written to provide a gentler introduction:
//! "[Building Distributed Systems With Stateright](https://www.stateright.rs)."
//!
//! # Introduction to Model Checking
//!
//! [`Model`] implementations indicate how a system evolves, such as a set of actors
//! executing a distributed protocol on an IP network. Incidentally, that scenario
//! is so common for model checking that Stateright includes an [`actor::ActorModel`],
//! and unlike many model checkers, Stateright is also able to [spawn] these
//! actors on a real network.
//!
//! A [`Specification`] describes what to check about a model. For example, you
//! can check [`always`] and [`sometimes`] properties together.
//! An `always` [`Property`] (also known as a [safety property] or [invariant]) indicates that a
//! specific problematic outcome is not possible, such as data inconsistency. A
//! `sometimes` property on the other hand is used to ensure a particular outcome
//! is reachable, such as the ability for a distributed system to process a write
//! request.
//!
//! A checker will attempt to [discover] a counterexample
//! for every `always` property and an example for every `sometimes` property,
//! and these examples/counterexamples are indicated by sequences of system steps
//! known as [`Path`]s (also known as traces or behaviors). The presence of an
//! `always` discovery or the absence of a `sometimes` discovery indicate that
//! the model checker identified a problem with the code under test.
//!
//! # Example
//!
//! A toy example that solves a [sliding puzzle](https://en.wikipedia.org/wiki/Sliding_puzzle)
//! follows. In one search we check that every board has exactly one empty
//! square and find a sequence of moves that solves the puzzle.
//!
//! **TIP**: see the [`actor`] module documentation for an actor system example.
//! More sophisticated examples
//! are available in the [`examples/` directory of the repository](https://github.com/stateright/stateright/tree/master/examples)
//!
//! ```rust
//! use stateright::*;
//!
//! #[derive(Clone, Debug, Eq, PartialEq)]
//! enum Slide { Down, Up, Right, Left }
//!
//! struct Puzzle([u8; 9]);
//! impl Model for Puzzle {
//!     type State = [u8; 9];
//!     type Action = Slide;
//!
//!     fn init_states(&self) -> Vec<Self::State> {
//!         vec![self.0]
//!     }
//!
//!     fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
//!         actions.append(&mut vec![
//!             Slide::Down, Slide::Up, Slide::Right, Slide::Left
//!         ]);
//!     }
//!
//!     fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
//!         let empty = last_state.iter().position(|x| *x == 0).unwrap();
//!         let empty_y = empty / 3;
//!         let empty_x = empty % 3;
//!         let maybe_from = match action {
//!             Slide::Down  if empty_y > 0 => Some(empty - 3), // above
//!             Slide::Up    if empty_y < 2 => Some(empty + 3), // below
//!             Slide::Right if empty_x > 0 => Some(empty - 1), // left
//!             Slide::Left  if empty_x < 2 => Some(empty + 1), // right
//!             _ => None
//!         };
//!         maybe_from.map(|from| {
//!             let mut next_state = *last_state;
//!             next_state[empty] = last_state[from];
//!             next_state[from] = 0;
//!             next_state
//!         })
//!     }
//! }
//! let model = Puzzle([1, 4, 2,
//!                     3, 5, 8,
//!                     6, 7, 0]);
//! let properties = [
//!     Property::always("one empty square", &|state: &[u8; 9]| {
//!         state.iter().filter(|&&tile| tile == 0).count() == 1
//!     }),
//!     Property::sometimes("solved", &|state| state == &[0, 1, 2, 3, 4, 5, 6, 7, 8]),
//! ];
//! let report = model.check(&Specification::new(&properties));
//! report.assert_properties();
//! report.assert_discovery("solved", vec![
//!         Slide::Down,
//!         // ... results in:
//!         //       [1, 4, 2,
//!         //        3, 5, 0,
//!         //        6, 7, 8]
//!         Slide::Right,
//!         // ... results in:
//!         //       [1, 4, 2,
//!         //        3, 0, 5,
//!         //        6, 7, 8]
//!         Slide::Down,
//!         // ... results in:
//!         //       [1, 0, 2,
//!         //        3, 4, 5,
//!         //        6, 7, 8]
//!         Slide::Right,
//!         // ... results in:
//!         //       [0, 1, 2,
//!         //        3, 4, 5,
//!         //        6, 7, 8]
//!     ]);
//! ```
//!
//! By default, [`Model::check`] uses breadth-first search with a single search
//! worker. For larger models, [`BfsChecker`] and [`DfsChecker`] support parallel
//! search, and depth-first search can substantially reduce memory usage.
//! See also the [`explorer`] module for interactive exploration and visualization.
//!
//! # What to Read Next
//!
//! The [`actor`] and [`semantics`] submodules will be of particular interest to
//! most individuals.
//!
//! Also, as mentioned earlier, you can find [more examples](https://github.com/stateright/stateright/tree/master/examples)
//! in the Stateright repository.
//!
//! [`always`]: Property::always
//! [discover]: Report::discoveries
//! [invariant]: https://en.wikipedia.org/wiki/Invariant_(computer_science)
//! [`Model`]: Model
//! [safety property]: https://en.wikipedia.org/wiki/Safety_property
//! [`sometimes`]: Property::sometimes
//! [spawn]: actor::spawn()

#[warn(anonymous_parameters)]
#[warn(missing_docs)]
mod checker;
pub mod explorer;
mod has_discoveries;
mod job_market;
pub mod report;
mod restrict;
use std::fmt::Debug;
use std::hash::{Hash, Hasher};

#[cfg(test)]
mod test_util;

pub mod actor;
pub use checker::*;
pub use has_discoveries::HasDiscoveries;
pub use restrict::{Restricted, restrict};
pub mod semantics;
pub mod util;

/// This is the primary abstraction for Stateright. Implementations model a
/// nondeterministic system's evolution. If you are using Stateright's actor framework,
/// then you do not need to implement this interface and can instead leverage
/// [`actor::Actor`] and [`actor::ActorModel`].
///
/// Use [`Model::explore`] to browse paths or [`Model::check`] to verify properties.
/// Apply [`restrict()`] to the model to check or explore a subset of its state space.
///
/// # Replaying paths
///
/// Stateright records a [`Path`] as the index of its initial state followed
/// by the index of each action taken. To replay the path, Stateright asks
/// the model for the same choices and follows the recorded indices.
/// For example, `0/2` selects the first initial state and takes the third
/// candidate action, even if the first two are disabled.
///
/// [`Model::init_states`] and [`Model::actions`] must list the same choices
/// in the same order for the same inputs. If you collect actions from a
/// `HashMap`, for example, sort them before appending them.
/// [`Model::next_state`] must return the same result for the same state
/// and action.
pub trait Model: Sized {
    /// The type of state upon which this model operates.
    type State;

    /// The type of action that transitions between states.
    type Action;

    /// Return the initial states in a consistent order.
    fn init_states(&self) -> Vec<Self::State>;

    /// Append the candidate actions for this state in a consistent order.
    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>);

    /// Return the successor state, or `None` if the action is disabled.
    /// Returning `Some` with an unchanged state represents an enabled self-loop.
    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State>;

    /// Converts an action of this model to a more intuitive representation (e.g. for Explorer).
    fn format_action(&self, action: &Self::Action) -> String
    where
        Self::Action: Debug,
    {
        format!("{action:?}")
    }

    /// Converts a step of this model to a more intuitive representation (e.g. for Explorer).
    fn format_step(&self, last_state: &Self::State, action: Self::Action) -> Option<String>
    where
        Self::State: Debug,
    {
        self.next_state(last_state, action)
            .map(|next_state| format!("{next_state:#?}"))
    }

    /// Returns an [SVG](https://developer.mozilla.org/en-US/docs/Web/SVG) representation of a
    /// [`Path`] for this model.
    fn as_svg(&self, _path: Path<Self::State, Self::Action>) -> Option<String> {
        None
    }

    /// Return each enabled action paired with its successor state.
    fn next_steps(&self, last_state: &Self::State) -> Vec<(Self::Action, Self::State)> {
        // Must generate the actions twice because they are consumed by `next_state`.
        let mut actions1 = Vec::new();
        let mut actions2 = Vec::new();
        self.actions(last_state, &mut actions1);
        self.actions(last_state, &mut actions2);
        actions1
            .into_iter()
            .zip(actions2)
            .filter_map(|(action1, action2)| {
                self.next_state(last_state, action1)
                    .map(|state| (action2, state))
            })
            .collect()
    }

    /// Return the successor states of all enabled actions. This is slightly
    /// more efficient than calling [`Model::next_steps`] and discarding the actions.
    fn next_states(&self, last_state: &Self::State) -> Vec<Self::State> {
        let mut actions = Vec::new();
        self.actions(last_state, &mut actions);
        actions
            .into_iter()
            .filter_map(|action| self.next_state(last_state, action))
            .collect()
    }

    /// Checks this model using the default breadth-first search.
    /// For parallel search, see [`BfsChecker::parallel`]. For depth-first search
    /// or simulation, see [`DfsChecker`] and [`Simulator`].
    ///
    /// # Panics
    ///
    /// See [`BfsChecker::check`].
    fn check<'m>(&'m self, spec: &SpecificationFor<'_, 'm, Self>) -> Report<'m, Self>
    where
        Self: Send + Sync,
        Self::State: Hash + Send + Sync + Clone + PartialEq,
        Self::Action: Clone + PartialEq,
    {
        BfsChecker::default().check(self, spec)
    }

    /// Serves Explorer on the calling thread to browse paths
    /// without checking properties.
    /// See the [`explorer`] module for ways to customize how actions, outcomes,
    /// and paths appear in the browser.
    ///
    /// ```no_run
    /// # use stateright::Model;
    /// # let model = ();
    /// model.explore("localhost:3000")?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    fn explore(&self, address: impl std::net::ToSocketAddrs) -> std::io::Result<()>
    where
        Self::Action: Debug + Clone,
        Self::State: Debug + Clone,
    {
        explorer::serve(address, self)
    }
}

/// A predicate over a state or action.
///
/// The same input must give the same result throughout the check and when
/// the report replays a discovery. A predicate can capture a configuration
/// value such as a client ID. Reading the clock or a changing counter can
/// make a discovery impossible to reproduce.
pub type Predicate<'p, T> = &'p (dyn Fn(&T) -> bool + Sync);

/// A collection of properties and their fairness assumptions.
///
/// Can a client wait forever for a lock? The answer may depend on whether
/// the current holder eventually releases it. To check both cases, use the
/// same properties with different fairness assumptions.
///
/// ```
/// use stateright::{Fairness, Property, Specification};
///
/// struct State {
///     waiting: Vec<usize>,
///     owner: Option<usize>,
/// }
/// enum Action { Acquire(usize), Release(usize) }
///
/// let client = 3;
/// let waiting = |s: &State| s.waiting.contains(&client);
/// let acquired = |s: &State| s.owner == Some(client);
/// let properties = [Property::leads_to("progress", &waiting, &acquired)];
///
/// let unrestricted = Specification::<_, Action>::new(&properties);
/// let fair = Specification {
///     properties: &properties,
///     assuming: &[Fairness::weak(&|a| matches!(a, Action::Release(_)))],
/// };
/// ```
///
/// A [`Report`] copies the properties and fairness assumptions, so their
/// slices only need to live until the check returns. The report borrows
/// the predicates and may evaluate them again when replaying discoveries.
///
/// Checkers require unique property names. BFS and DFS support all properties.
/// [`Simulator`] rejects [`Property::always_reachable`] before simulation starts.
///
/// With an empty property slice, BFS and DFS explore the state space without
/// stopping for discoveries.
pub struct Specification<'s, 'p, S, A> {
    /// State properties to check in one search.
    pub properties: &'s [Property<'p, S>],
    /// Action classes assumed fair when checking liveness.
    pub assuming: &'s [Fairness<'p, A>],
}

impl<'s, 'p, S, A> Specification<'s, 'p, S, A> {
    /// Check these properties without additional fairness assumptions.
    pub const fn new(properties: &'s [Property<'p, S>]) -> Self {
        Self {
            properties,
            assuming: &[],
        }
    }
}

/// A [`Specification`] for the state and action types of model `M`.
///
/// Use this alias for type annotations such as `SpecificationFor<PaxosModel>`
/// and construct the value with [`Specification::new`] or a struct literal.
/// Any model with the same state and action types can share the specification.
pub type SpecificationFor<'s, 'p, M> =
    Specification<'s, 'p, <M as Model>::State, <M as Model>::Action>;

/// A named predicate, such as "an epoch *sometimes* has no leader" (for which the model
/// checker would find an example) or "an epoch *always* has at most one leader" (for which the
/// model checker would find a counterexample) or "a proposal is *eventually* accepted" (for
/// which the model checker would find a counterexample path leading from the initial state
/// through to a terminal state or a cycle).
pub struct Property<'p, S> {
    pub expectation: Expectation,
    pub name: &'static str,
    pub condition: Predicate<'p, S>,
    /// For an `eventually` property, the states from which its condition must eventually hold,
    /// or the init states if `None`.
    pub trigger: Option<Predicate<'p, S>>,
}
impl<'p, S> Property<'p, S> {
    /// An invariant that defines a [safety
    /// property](https://en.wikipedia.org/wiki/Safety_property). The model checker will try to
    /// discover a counterexample.
    pub const fn always(name: &'static str, condition: Predicate<'p, S>) -> Property<'p, S> {
        Property {
            expectation: Expectation::Always,
            name,
            condition,
            trigger: None,
        }
    }

    /// A [liveness property](https://en.wikipedia.org/wiki/Liveness) requiring `condition`
    /// to eventually hold. The model checker looks for a path from an initial state to a
    /// terminal state or a cycle along which `condition` never holds.
    ///
    /// A cycle is only a counterexample if it is fair to each class of [`Specification::assuming`]. The
    /// BFS and DFS checkers search for these paths on an additional thread, while the simulation
    /// checker only checks the paths that it simulates.
    pub const fn eventually(name: &'static str, condition: Predicate<'p, S>) -> Property<'p, S> {
        Property {
            expectation: Expectation::Eventually,
            name,
            condition,
            trigger: None,
        }
    }

    /// A [liveness property](https://en.wikipedia.org/wiki/Liveness) that each state satisfying
    /// `trigger` leads to one satisfying `condition`, i.e. TLA+'s `trigger ~> condition`, which
    /// holds at once if both hold in the same state. The model checker will try to discover a
    /// counterexample path through a state satisfying `trigger`, after which `condition` never holds,
    /// to a terminal state or a cycle, as for [`Property::eventually`].
    pub const fn leads_to(
        name: &'static str,
        trigger: Predicate<'p, S>,
        condition: Predicate<'p, S>,
    ) -> Property<'p, S> {
        Property {
            expectation: Expectation::Eventually,
            name,
            condition,
            trigger: Some(trigger),
        }
    }

    /// Something that stays possible: from every reachable state some path leads to a state
    /// satisfying `condition`, i.e. CTL's `AG EF condition`, such as a system that can always be
    /// reset. The model checker will try to discover a path to a state from which no path does.
    /// [`BfsChecker`] and [`DfsChecker`] search for these paths on a separate thread.
    /// [`Simulator`] rejects this property before starting because a sampled path
    /// cannot establish that no other path reaches the condition.
    pub const fn always_reachable(
        name: &'static str,
        condition: Predicate<'p, S>,
    ) -> Property<'p, S> {
        Property {
            expectation: Expectation::Reachable,
            name,
            condition,
            trigger: None,
        }
    }

    /// Something that should be possible in the model. The model checker will try to discover an
    /// example.
    pub const fn sometimes(name: &'static str, condition: Predicate<'p, S>) -> Property<'p, S> {
        Property {
            expectation: Expectation::Sometimes,
            name,
            condition,
            trigger: None,
        }
    }
}
impl<S> Clone for Property<'_, S> {
    fn clone(&self) -> Self {
        Property {
            expectation: self.expectation.clone(),
            name: self.name,
            condition: self.condition,
            trigger: self.trigger,
        }
    }
}

/// A fairness assumption about a class of actions, such as all the steps
/// a particular process can take.
///
/// An action is enabled if it produces a successor state.
/// A class is enabled if any of its actions is enabled.
///
/// - [Weak fairness](Self::weak) (TLA+'s `WF`) requires an action in the class
///   to eventually be taken if the class remains continuously enabled.
/// - [Strong fairness](Self::strong) (TLA+'s `SF`) requires actions in the class
///   to be taken infinitely often if the class is enabled infinitely often.
pub struct Fairness<'p, A>(Predicate<'p, A>, bool);

impl<'p, A> Fairness<'p, A> {
    /// Weak fairness for the actions that satisfy `condition`.
    pub const fn weak(condition: Predicate<'p, A>) -> Self {
        Fairness(condition, false)
    }

    /// Strong fairness for the actions that satisfy `condition`.
    pub const fn strong(condition: Predicate<'p, A>) -> Self {
        Fairness(condition, true)
    }
}

impl<A> Clone for Fairness<'_, A> {
    fn clone(&self) -> Self {
        Self(self.0, self.1)
    }
}

/// Indicates how a property is evaluated.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
pub enum Expectation {
    /// The property is true for all reachable states.
    Always,
    /// The property is eventually true for all behavior paths.
    Eventually,
    /// The property is true for at least one reachable state.
    Sometimes,
    /// The property can become true again from every reachable state.
    Reachable,
}

impl Expectation {
    pub const fn discovery_is_failure(&self) -> bool {
        match self {
            Expectation::Always => true,
            Expectation::Eventually => true,
            Expectation::Sometimes => false,
            Expectation::Reachable => true,
        }
    }
}

/// A state identifier. See [`fingerprint`].
type Fingerprint = std::num::NonZeroU64;

/// Converts a state to a [`Fingerprint`].
#[inline]
fn fingerprint<T: Hash>(value: &T) -> Fingerprint {
    let mut hasher = stable::hasher();
    value.hash(&mut hasher);
    Fingerprint::new(hasher.finish()).expect("hasher returned zero, an invalid fingerprint")
}

/// Implemented only for rustdoc. Do not take a dependency on this. It will likely be removed in a
/// future version of this library.
#[doc(hidden)]
impl Model for () {
    type State = ();
    type Action = ();
    fn init_states(&self) -> Vec<Self::State> {
        vec![()]
    }
    fn actions(&self, _: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.push(())
    }
    fn next_state(&self, _: &Self::State, _: Self::Action) -> Option<Self::State> {
        Some(())
    }
}

// Helpers for stable hashing, wherein hashes should not vary across builds.
mod stable {
    use std::hash::BuildHasher;

    use ahash::{AHasher, RandomState};

    const KEY1: u64 = 123_456_789_987_654_321;
    const KEY2: u64 = 98_765_432_123_456_789;
    // TODO: how to get these?
    const KEY3: u64 = 0;
    const KEY4: u64 = 0;

    pub(crate) fn hasher() -> AHasher {
        build_hasher().build_hasher()
    }

    pub(crate) fn build_hasher() -> RandomState {
        RandomState::with_seeds(KEY1, KEY2, KEY3, KEY4)
    }
}

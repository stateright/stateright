//! Private module for selective re-export.

use crate::Model;
use std::fmt::{Debug, Display, Formatter, Write};

/// A path describes an execution of a [`Model`], starting from an initial
/// state and following zero or more enabled actions.
///
/// A path may end in a cycle, returning to the state at [`Path::loop_start`].
/// Use [`Path::states`] and [`Path::actions`] to inspect the path, or
/// [`Path::into_vec`] to take ownership of its steps.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Path<State, Action> {
    steps: Vec<(State, Option<Action>)>,
    loop_start: Option<usize>,
}

pub(super) fn encode_indices(indices: impl IntoIterator<Item = usize>) -> String {
    let mut result = String::new();
    for index in indices {
        if !result.is_empty() {
            result.push('/');
        }
        write!(result, "{index}").unwrap();
    }
    result
}

impl<State, Action> Path<State, Action> {
    pub(crate) fn with_step(mut self, action: Action, next: State) -> Self {
        self.steps.last_mut().unwrap().1 = Some(action);
        self.steps.push((next, None));
        self
    }

    pub(crate) fn from_action_indices<M>(model: &M, indices: &[usize]) -> Self
    where
        M: Model<State = State, Action = Action>,
    {
        Self::replay(model, indices.iter().copied()).unwrap_or_else(|why| {
            panic!(
                "Unable to replay the recorded path: {why}.\n\n\
                 Replay requires consistent ordering of initial states and actions, \
                 as well as deterministic transitions. Check for changes in iteration \
                 order, especially when using a HashMap."
            )
        })
    }

    fn replay<M>(model: &M, mut indices: impl Iterator<Item = usize>) -> Result<Self, String>
    where
        M: Model<State = State, Action = Action>,
    {
        let initial_index = indices.next().ok_or("missing initial state index")?;
        let initial_states = model.init_states();
        let initial_count = initial_states.len();
        let mut state = initial_states.into_iter().nth(initial_index).ok_or_else(|| {
            format!("no initial state at index {initial_index}. Available initial state indices: 0..{initial_count}")
        })?;
        let mut steps = Vec::new();
        let mut candidates = Vec::new();
        for index in indices {
            let step = steps.len() + 1;
            model.actions(&state, &mut candidates);
            let count = candidates.len();
            let action = candidates.drain(..).nth(index).ok_or_else(|| {
                format!("step {step} has no action at index {index}. Available action indices: 0..{count}")
            })?;
            let next = model.next_state(&state, &action).ok_or_else(|| {
                format!("step {step} uses disabled action at index {index}. Candidate action indices: 0..{count}")
            })?;
            steps.push((state, Some(action)));
            state = next;
        }
        steps.push((state, None));
        Ok(Self {
            steps,
            loop_start: None,
        })
    }

    /// Build a path from values, choosing the first matching initial state
    /// and the first enabled occurrence of each action. Returns `None` if
    /// the initial state or any step is unavailable.
    pub fn from_actions<'a, M>(
        model: &M,
        init_state: State,
        actions: impl IntoIterator<Item = &'a Action>,
    ) -> Option<Self>
    where
        M: Model<State = State, Action = Action>,
        State: PartialEq,
        Action: PartialEq + 'a,
    {
        let mut state = model.init_states().into_iter().find(|s| *s == init_state)?;
        let mut steps = Vec::new();
        let mut candidates = Vec::new();
        for action in actions {
            model.actions(&state, &mut candidates);
            let (selected, next) = candidates
                .drain(..)
                .filter(|a| a == action)
                .find_map(|a| model.next_state(&state, &a).map(|next| (a, next)))?;
            steps.push((state, Some(selected)));
            state = next;
        }
        steps.push((state, None));
        Some(Self {
            steps,
            loop_start: None,
        })
    }

    /// Reconstruct a path from an initial state index followed by action
    /// indices, in the same order used by [`Path::encode`]. Use the same
    /// model and [restrictions](crate::restrict()). Returns `None` if the
    /// initial state index is missing, an index is out of range, or an
    /// action is disabled.
    /// Replay does not infer whether the path ends in a cycle.
    pub fn try_from_indices<M>(model: &M, indices: impl IntoIterator<Item = usize>) -> Option<Self>
    where
        M: Model<State = State, Action = Action>,
    {
        Self::replay(model, indices.into_iter()).ok()
    }

    /// Marks the path as ending in a cycle back to the state at `loop_start`.
    pub(crate) fn with_loop_start(mut self, loop_start: Option<usize>) -> Self {
        self.loop_start = loop_start;
        self
    }

    /// For a path that ends in a cycle, such as a counterexample to an `eventually` property, the
    /// index of the state that its last action returns to.
    pub fn loop_start(&self) -> Option<usize> {
        self.loop_start
    }

    /// Extracts the last state.
    pub fn last_state(&self) -> &State {
        &self.steps.last().unwrap().0
    }

    /// Visit the states in order, including the initial and final states.
    pub fn states(&self) -> impl Iterator<Item = &State> {
        self.steps.iter().map(|(state, _)| state)
    }

    /// Visit the actions in the order they were taken.
    pub fn actions(&self) -> impl Iterator<Item = &Action> {
        self.steps.iter().filter_map(|(_, action)| action.as_ref())
    }

    /// Extracts the states.
    pub fn into_states(self) -> Vec<State> {
        self.steps.into_iter().map(|(s, _a)| s).collect()
    }

    /// Extracts the actions.
    pub fn into_actions(self) -> Vec<Action> {
        self.steps.into_iter().filter_map(|(_s, a)| a).collect()
    }

    /// Pairs each state with the action taken from it. The final state is paired with `None`.
    pub fn into_vec(self) -> Vec<(State, Option<Action>)> {
        self.into()
    }

    /// Encode the initial state index and subsequent action indices
    /// as a slash-separated string.
    ///
    /// For example, `0/2` takes the third candidate from the first initial
    /// state, even if the first two candidates are disabled.
    ///
    /// This chooses the first matching initial state and the first matching
    /// action that produces each recorded successor. For the exact choices
    /// made by a checker, use [`crate::Report::encode_discovery`].
    /// For a cycle, keep [`Path::loop_start`] separately.
    ///
    /// # Panics
    ///
    /// Panics if the model cannot reproduce the path.
    pub fn encode<M>(&self, model: &M) -> String
    where
        M: Model<State = State, Action = Action>,
        State: PartialEq,
        Action: PartialEq,
    {
        let initial_index = model
            .init_states()
            .iter()
            .position(|s| s == &self.steps[0].0)
            .expect("Initial state missing from model");
        let mut candidates = Vec::new();
        let actions = self.steps.windows(2).map(|pair| {
            let (state, action) = &pair[0];
            model.actions(state, &mut candidates);
            candidates
                .drain(..)
                .position(|a| {
                    Some(&a) == action.as_ref()
                        && model.next_state(state, &a).as_ref() == Some(&pair[1].0)
                })
                .expect("Step missing from model")
        });
        encode_indices(std::iter::once(initial_index).chain(actions))
    }
}

impl<State, Action> From<Path<State, Action>> for Vec<(State, Option<Action>)> {
    fn from(source: Path<State, Action>) -> Self {
        source.steps
    }
}

impl<State, Action> Display for Path<State, Action>
where
    Action: Debug,
    State: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::result::Result<(), std::fmt::Error> {
        writeln!(f, "Path[{}]:", self.steps.len() - 1)?;
        for (i, (_state, action)) in self.steps.iter().enumerate() {
            if self.loop_start == Some(i) {
                writeln!(f, "Loop:")?;
            }
            if let Some(action) = action {
                writeln!(f, "- {action:?}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::restrict;

    #[test]
    fn checking_and_replay_do_not_require_cloneable_actions() {
        use crate::{DfsChecker, Property, Simulator, Specification, UniformChooser};

        struct Advance;
        struct Counter;
        impl Model for Counter {
            type State = u8;
            type Action = Advance;

            fn init_states(&self) -> Vec<u8> {
                vec![0]
            }
            fn actions(&self, state: &u8, actions: &mut Vec<Advance>) {
                if *state < 2 {
                    actions.push(Advance);
                }
            }
            fn next_state(&self, state: &u8, _: &Advance) -> Option<u8> {
                Some(state + 1)
            }
        }

        let properties = [Property::sometimes("two", &|s: &u8| *s == 2)];
        let spec = Specification::new(&properties);
        for report in [
            Counter.check(&spec),
            DfsChecker::default().check(&Counter, &spec),
            Simulator::default().check(&Counter, &spec, 0, UniformChooser),
        ] {
            assert_eq!(report.encode_discovery("two").as_deref(), Some("0/0/0"));
            let path = report.discovery("two").unwrap();
            assert!(path.states().copied().eq([0, 1, 2]));
            assert_eq!(report.assert_any_discovery("two").actions().count(), 2);
        }
        let path = Path::try_from_indices(&Counter, [0, 0, 0]).unwrap();
        assert_eq!(path.into_states(), [0, 1, 2]);
    }

    struct Route {
        minutes: u8,
        destination: u8,
        open: bool,
    }
    // Routes to the same destination compare equal, regardless of travel time or closures.
    impl PartialEq for Route {
        fn eq(&self, other: &Self) -> bool {
            self.destination == other.destination
        }
    }
    struct Routes;
    impl Model for Routes {
        type State = u8;
        type Action = Route;

        fn init_states(&self) -> Vec<u8> {
            vec![0]
        }
        fn actions(&self, _: &u8, actions: &mut Vec<Route>) {
            actions.extend(
                [(0, false), (1, true), (2, true)].map(|(minutes, open)| Route {
                    minutes,
                    destination: 1,
                    open,
                }),
            );
        }
        fn next_state(&self, elapsed: &u8, route: &Route) -> Option<u8> {
            route.open.then_some(elapsed + route.minutes)
        }
    }

    #[test]
    fn from_actions_chooses_the_first_enabled_match() {
        let route = Route {
            minutes: 2,
            destination: 1,
            open: true,
        };
        let path = Path::from_actions(&Routes, 0, &[route]).unwrap();
        assert_eq!(path.encode(&Routes), "0/1");
        assert_eq!(path.into_actions()[0].minutes, 1);
    }

    #[test]
    fn encode_skips_equal_actions_with_different_successors() {
        let path = Path::try_from_indices(&Routes, [0, 2]).unwrap();
        assert_eq!(*path.last_state(), 2);
        assert_eq!(path.encode(&Routes), "0/2");
    }

    #[test]
    fn try_from_indices_stops_reading_after_an_invalid_index() {
        for prefix in [vec![1], vec![0, 1]] {
            let tail = std::iter::from_fn(|| panic!("read past an invalid index"));
            assert!(Path::try_from_indices(&(), prefix.into_iter().chain(tail)).is_none());
        }
    }

    #[test]
    #[should_panic(
        expected = "no initial state at index 999. Available initial state indices: 0..1"
    )]
    fn from_action_indices_panics_on_an_invalid_initial_state_index() {
        Path::from_action_indices(&(), &[999]);
    }

    #[test]
    #[should_panic(expected = "step 2 has no action at index 999. Available action indices: 0..2")]
    fn from_action_indices_panics_on_an_invalid_action_index() {
        let graph = crate::test_util::dgraph::DGraph::default()
            .with_path(vec![0, 1, 2])
            .with_path(vec![0, 1, 3]);
        Path::from_action_indices(&graph, &[0, 0, 999]);
    }

    #[test]
    #[should_panic(
        expected = "step 1 uses disabled action at index 0. Candidate action indices: 0..2"
    )]
    fn from_action_indices_panics_if_an_action_is_disabled() {
        let graph = crate::test_util::detour();
        let model = restrict(&graph, |s| *s != 1);
        Path::from_action_indices(&model, &[0, 0]);
    }
}

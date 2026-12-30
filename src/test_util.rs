//! Utilities for tests.

use crate::Model;

/// A path from zero through the given limit. Borrowing the limit
/// lets tests exercise models containing non-`'static` references.
/// A limit of `usize::MAX` keeps the search busy until cancellation
/// or a worker panic.
pub struct Chain<'a> {
    pub limit: &'a usize,
}

impl Model for Chain<'_> {
    type State = usize;
    type Action = ();

    fn init_states(&self) -> Vec<usize> {
        vec![0]
    }

    fn actions(&self, state: &usize, actions: &mut Vec<()>) {
        if state < self.limit {
            actions.push(());
        }
    }

    fn next_state(&self, state: &usize, _: &()) -> Option<usize> {
        Some(state + 1)
    }
}

/// State 0 can reach state 2 directly or through state 1.
pub fn detour() -> dgraph::DGraph {
    dgraph::DGraph::default()
        .with_path(vec![0, 1, 2])
        .with_path(vec![0, 2])
}

/// The simulator chooses the second of two identical initial states and
/// the second of two identical actions. The recorded indices are `1/1`,
/// but encoding the path by value yields `0/0`.
pub fn report_with_duplicate_choices() -> crate::Report<'static, impl Model<State = u8, Action = u8>>
{
    use crate::{Chooser, Property, Simulator, Specification};

    #[derive(Clone)]
    struct ChooseSecond;
    impl<M: Model> Chooser<M> for ChooseSecond {
        type State = ();
        fn new_state(&self, _: u64) {}
        fn choose_initial_state(&self, _: &mut (), _: &[M::State]) -> usize {
            1
        }
        fn choose_action(&self, _: &mut (), _: &M::State, _: &[M::Action]) -> usize {
            1
        }
    }

    static MODEL: fn(Option<&u8>, &mut Vec<u8>) = |state, choices| match state {
        None => choices.extend([0, 0]),
        Some(0) => choices.extend([1, 1]),
        _ => {}
    };
    Simulator::default().check(
        &MODEL,
        &Specification::new(&[Property::sometimes("one", &|s| *s == 1)]),
        0,
        ChooseSecond,
    )
}

/// A machine that cycles between two states.
pub mod binary_clock {
    use crate::*;

    #[derive(Clone)]
    pub struct BinaryClock;

    #[derive(Clone, Debug, PartialEq)]
    pub enum BinaryClockAction {
        GoLow,
        GoHigh,
    }

    pub type BinaryClockState = i8;

    impl Model for BinaryClock {
        type State = BinaryClockState;
        type Action = BinaryClockAction;

        fn init_states(&self) -> Vec<Self::State> {
            vec![0, 1]
        }

        fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
            if *state == 0 {
                actions.push(BinaryClockAction::GoHigh);
            } else {
                actions.push(BinaryClockAction::GoLow);
            }
        }

        fn next_state(&self, _state: &Self::State, action: &Self::Action) -> Option<Self::State> {
            match action {
                BinaryClockAction::GoLow => Some(0),
                BinaryClockAction::GoHigh => Some(1),
            }
        }
    }
}

/// A directed graph, specified via paths from initial states.
pub mod dgraph {
    use crate::Model;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    pub struct DGraph {
        inits: BTreeSet<u8>,
        edges: BTreeMap<u8, BTreeSet<u8>>,
    }

    impl DGraph {
        pub fn with_path(mut self, path: Vec<u8>) -> Self {
            self.inits.insert(path[0]);
            for pair in path.windows(2) {
                self.edges.entry(pair[0]).or_default().insert(pair[1]);
            }
            self
        }
    }

    impl Model for DGraph {
        type State = u8;
        type Action = u8;

        fn init_states(&self) -> Vec<Self::State> {
            self.inits.clone().into_iter().collect()
        }

        fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
            if let Some(dsts) = self.edges.get(state) {
                actions.extend(dsts);
            }
        }

        fn next_state(&self, _: &Self::State, action: &Self::Action) -> Option<Self::State> {
            Some(*action)
        }
    }
}

/// A model defined by a function.
pub mod function {
    use crate::*;

    impl<T: Clone> Model for fn(Option<&T>, &mut Vec<T>) {
        type State = T;
        type Action = T;
        fn init_states(&self) -> Vec<Self::State> {
            let mut actions = Default::default();
            self(None, &mut actions);
            actions
        }
        fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
            self(Some(state), actions);
        }
        fn next_state(&self, _: &Self::State, action: &Self::Action) -> Option<Self::State> {
            Some(action.clone())
        }
    }
}

/// A system that solves a linear Diophantine equation in `u8`.
pub mod linear_equation_solver {
    use crate::*;

    /// Explore pairs of wrapping bytes independently of the equation being solved.
    pub struct Grid;

    pub fn solvable<const A: u8, const B: u8, const C: u8>() -> Property<'static, (u8, u8)> {
        Property::sometimes("solvable", &|&(x, y)| {
            A.wrapping_mul(x).wrapping_add(B.wrapping_mul(y)) == C
        })
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub enum Guess {
        IncreaseX,
        IncreaseY,
    }

    impl Model for Grid {
        type State = (u8, u8);
        type Action = Guess;

        fn init_states(&self) -> Vec<Self::State> {
            vec![(0, 0)]
        }

        fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
            actions.push(Guess::IncreaseX);
            actions.push(Guess::IncreaseY);
        }

        fn next_state(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State> {
            let (x, y) = *state;
            match action {
                Guess::IncreaseX => Some((x.wrapping_add(1), y)),
                Guess::IncreaseY => Some((x, y.wrapping_add(1))),
            }
        }
    }
}

/// A model that panicks during checking.
pub mod panicker {
    use crate::*;

    pub struct Panicker;

    impl Model for Panicker {
        type State = usize;

        type Action = usize;

        fn init_states(&self) -> Vec<Self::State> {
            vec![0]
        }

        fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
            actions.push(1);
        }

        fn next_state(
            &self,
            last_state: &Self::State,
            action: &Self::Action,
        ) -> Option<Self::State> {
            if *last_state == 5 {
                panic!("reached panic state");
            }
            Some(last_state + action)
        }
    }
}

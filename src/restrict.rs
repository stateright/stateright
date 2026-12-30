use crate::{Model, Path};
use std::fmt::Debug;

/// Restrict a [`Model`] to states that satisfy a predicate.
///
/// The restriction excludes initial states that fail the predicate and
/// disables actions that would lead to an excluded state.
///
/// A restriction can change whether a property holds. For example, a
/// counter restricted to values at most 10 stops at 10, so it never
/// reaches 11. A [depth limit](crate::BfsChecker::target_max_depth)
/// on the search can instead leave the question unresolved.
///
/// ```
/// use stateright::{BfsChecker, Model, Property, Specification, Verdict, restrict};
///
/// struct Counter;
/// impl Model for Counter {
///     type State = u32;
///     type Action = ();
///
///     fn init_states(&self) -> Vec<u32> { vec![0] }
///     fn actions(&self, _: &u32, actions: &mut Vec<()>) { actions.push(()); }
///     fn next_state(&self, n: &u32, _: &()) -> Option<u32> { n.checked_add(1) }
/// }
///
/// let properties = [Property::eventually("reaches 11", &|n: &u32| *n == 11)];
/// let spec = Specification::new(&properties);
/// let bounded = restrict(&Counter, |n| *n <= 10);
/// assert_eq!(bounded.check(&spec).verdict("reaches 11"), Verdict::Violated);
///
/// let report = BfsChecker::default().target_max_depth(10).check(&Counter, &spec);
/// assert_eq!(report.verdict("reaches 11"), Verdict::Unknown);
/// ```
///
/// If the restriction excludes all initial states, [`always`](crate::Property::always)
/// and [`eventually`](crate::Property::eventually) properties are trivially satisfied,
/// and [`sometimes`](crate::Property::sometimes) properties are violated.
///
/// Replaying a [`Path`] requires the same restriction because initial state
/// indices refer to the filtered list. Actions retain their original
/// indices, even when disabled.
pub fn restrict<M: Model, F: Fn(&M::State) -> bool>(model: &M, allowed: F) -> Restricted<'_, M, F> {
    Restricted { model, allowed }
}

/// A model restricted to a subset of its state space by [`restrict()`].
pub struct Restricted<'m, M, F> {
    model: &'m M,
    allowed: F,
}

impl<M: Model, F: Fn(&M::State) -> bool> Model for Restricted<'_, M, F> {
    type State = M::State;
    type Action = M::Action;

    fn init_states(&self) -> Vec<Self::State> {
        self.model
            .init_states()
            .into_iter()
            .filter(&self.allowed)
            .collect()
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        self.model.actions(state, actions)
    }

    fn next_state(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State> {
        self.model.next_state(state, action).filter(&self.allowed)
    }

    fn format_action(&self, action: &Self::Action) -> String
    where
        Self::Action: Debug,
    {
        self.model.format_action(action)
    }

    fn format_step(&self, state: &Self::State, action: &Self::Action) -> Option<String>
    where
        Self::State: Debug,
    {
        self.model.format_step(state, action)
    }

    fn as_svg(&self, path: Path<Self::State, Self::Action>) -> Option<String> {
        self.model.as_svg(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::dgraph::DGraph;
    use crate::{
        BfsChecker, DfsChecker, Fairness, PathRecorder, Property, Simulator, Specification,
        UniformChooser, Verdict,
    };

    fn graph_with_three_initial_states() -> DGraph {
        DGraph::default()
            .with_path(vec![0])
            .with_path(vec![1, 0])
            .with_path(vec![1, 2])
            .with_path(vec![3])
    }

    #[test]
    fn replay_uses_filtered_initial_state_indices_and_original_action_indices() {
        let graph = graph_with_three_initial_states();
        let model = restrict(&graph, |s| *s >= 1);
        assert_eq!(model.init_states(), [1, 3]);
        assert_eq!(graph.init_states(), [0, 1, 3]);
        assert!(Path::from_actions(&model, 0, &[]).is_none());
        assert!(Path::from_actions(&model, 1, &[0]).is_none());
        assert!(Path::try_from_indices(&model, [0, 0]).is_none());

        let path = Path::try_from_indices(&model, [1]).unwrap();
        assert_eq!(path.into_states(), [3]);
        assert_eq!(
            Path::try_from_indices(&model, [0, 1])
                .unwrap()
                .into_states(),
            [1, 2]
        );
        assert_eq!(
            Path::from_actions(&model, 1, &[2]).unwrap().encode(&model),
            "0/1"
        );
    }

    #[test]
    fn bfs_and_dfs_report_discovery_paths_in_the_restricted_model() {
        let graph = graph_with_three_initial_states();
        let model = restrict(&graph, |s| *s >= 1);
        let properties = [
            Property::sometimes("two", &|s| *s == 2),
            Property::always("not three", &|s| *s != 3),
            Property::always("not zero", &|s| *s != 0),
        ];
        let spec = Specification::new(&properties);
        // Initial states 1 and 3 now have indices 0 and 1. The disabled action
        // from 1 to 0 still occupies slot 0, so reaching 2 takes action 1.
        for report in [
            model.check(&spec),
            DfsChecker::default().check(&model, &spec),
        ] {
            report.assert_no_discovery("not zero");
            assert_eq!(report.encode_discovery("two").as_deref(), Some("0/1"));
            assert_eq!(report.encode_discovery("not three").as_deref(), Some("1"));
            let path = report.assert_any_discovery("not three");
            assert_eq!(path.states().copied().collect::<Vec<_>>(), [3]);
            let path = report.assert_any_discovery("two");
            assert_eq!(path.encode(&model), "0/1");
            assert_eq!(path.states().copied().collect::<Vec<_>>(), [1, 2]);
            report.assert_discovery("two", vec![2]);
        }
    }

    #[test]
    fn visitors_record_only_paths_allowed_by_the_restriction() {
        let graph = graph_with_three_initial_states();
        let min_state = 1;
        let model = restrict(&graph, |s| *s >= min_state);
        let spec = Specification::new(&[]);
        let (record_bfs, bfs_paths) = PathRecorder::new_with_accessor();
        let (record_dfs, dfs_paths) = PathRecorder::new_with_accessor();
        BfsChecker::default()
            .visitor(record_bfs)
            .check(&model, &spec);
        DfsChecker::default()
            .visitor(record_dfs)
            .check(&model, &spec);

        for paths in [bfs_paths(), dfs_paths()] {
            let mut states: Vec<_> = paths.into_iter().map(Path::into_states).collect();
            states.sort();
            assert_eq!(states, [vec![1], vec![1, 2], vec![3]]);
        }
    }

    #[test]
    fn excluding_all_initial_states_exhausts_the_search() {
        let model = restrict(&(), |_| false);
        let properties = [
            Property::always("safe", &|_| false),
            Property::sometimes("reachable", &|_| true),
            Property::eventually("done", &|_| false),
        ];
        let spec = Specification::new(&properties);
        for report in [
            model.check(&spec),
            DfsChecker::default().check(&model, &spec),
            Simulator::default().check(&model, &spec, 0, UniformChooser),
        ] {
            assert_eq!(report.state_count(), 0);
            assert_eq!(report.status(), crate::Status::Exhaustive);
            assert_eq!(report.verdict("safe"), Verdict::Satisfied);
            assert_eq!(report.verdict("reachable"), Verdict::Violated);
            assert_eq!(report.verdict("done"), Verdict::Satisfied);
        }
    }

    #[test]
    fn excluding_the_only_successor_makes_the_initial_state_terminal() {
        let graph = DGraph::default().with_path(vec![0, 1]);
        let model = restrict(&graph, |s| *s == 0);
        let properties = [Property::eventually("one", &|s| *s == 1)];
        let spec = Specification::new(&properties);
        assert_eq!(graph.check(&spec).verdict("one"), Verdict::Satisfied);
        let report = model.check(&spec);
        assert_eq!(report.assert_any_discovery("one").encode(&model), "0");
        report.assert_discovery("one", vec![]);
    }

    #[test]
    fn excluding_the_exit_makes_the_self_loop_fair() {
        let graph = DGraph::default()
            .with_path(vec![1, 0])
            .with_path(vec![1, 1]);
        let model = restrict(&graph, |s| *s == 1);
        let spec = Specification {
            properties: &[Property::eventually("exit", &|s| *s == 0)],
            assuming: &[Fairness::strong(&|a| *a == 0)],
        };
        assert_eq!(graph.check(&spec).verdict("exit"), Verdict::Satisfied);
        for report in [
            model.check(&spec),
            DfsChecker::default().check(&model, &spec),
            Simulator::default()
                .target_state_count(2)
                .check(&model, &spec, 0, UniformChooser),
        ] {
            let path = report.assert_any_discovery("exit");
            assert_eq!(path.encode(&model), "0/1");
            assert_eq!(path.loop_start(), Some(0));
            assert_eq!(path.states().copied().collect::<Vec<_>>(), [1, 1]);
            report.assert_discovery("exit", vec![1]);
        }
    }
}

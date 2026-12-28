use crate::{Model, Path};
use std::collections::HashSet;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

/// Receives the [`Path`] to each state evaluated by the checker.
///
/// Implementations include [`PathRecorder`], [`StateRecorder`], and
/// `impl<M: Model> `[`Fn`]`(Path<M::State, M::Action>)`.
///
/// # Example
///
/// ```
/// # use stateright::*; let model = ();
/// DfsChecker::default()
///     .visitor(|p: Path<_, _>| println!("\t{:?}", p.last_state()))
///     .check(&model, &Specification::new(&[]));
/// ```
pub trait CheckerVisitor<M: Model> {
    /// Called when the checker evaluates the last state in `path`.
    fn visit(&self, model: &M, path: Path<M::State, M::Action>);
}
impl<M, F> CheckerVisitor<M> for F
where
    M: Model,
    F: Fn(Path<M::State, M::Action>),
{
    fn visit(&self, _: &M, path: Path<M::State, M::Action>) {
        self(path)
    }
}

/// A [`CheckerVisitor`] that records the distinct [paths](Path) visited by the model checker.
///
/// # Example
///
/// ```
/// # use stateright::*; let model = ();
/// # let expected_paths = vec![
/// #   Path::from_actions(&model, (), Vec::new()).unwrap(),
/// # ].into_iter().collect();
/// let (recorder, accessor) = PathRecorder::new_with_accessor();
/// DfsChecker::default().visitor(recorder).check(&model, &Specification::new(&[]));
/// assert_eq!(accessor(), expected_paths);
/// ```
#[allow(clippy::type_complexity)]
pub struct PathRecorder<State, Action>(Arc<Mutex<HashSet<Path<State, Action>>>>);
impl<M> CheckerVisitor<M> for PathRecorder<M::State, M::Action>
where
    M: Model,
    M::Action: Eq + Hash,
    M::State: Eq + Hash,
{
    fn visit(&self, _: &M, path: Path<M::State, M::Action>) {
        self.0.lock().unwrap().insert(path);
    }
}
impl<State, Action> PathRecorder<State, Action>
where
    State: Clone,
    Action: Clone,
{
    /// Returns a recorder and a function that clones the paths recorded so far.
    #[allow(clippy::type_complexity)]
    pub fn new_with_accessor() -> (Self, impl Fn() -> HashSet<Path<State, Action>>) {
        let recorder = Self(Arc::new(Mutex::new(Default::default())));
        let accessor = {
            let r = Arc::clone(&recorder.0);
            move || r.lock().unwrap().clone()
        };
        (recorder, accessor)
    }
}

/// A [`CheckerVisitor`] that records each state evaluated by the checker,
/// including repeated visits.
///
/// # Example
///
/// ```
/// # use stateright::*; let model = ();
/// # let expected_states = vec![()];
/// let (recorder, accessor) = StateRecorder::new_with_accessor();
/// DfsChecker::default().visitor(recorder).check(&model, &Specification::new(&[]));
/// assert_eq!(accessor(), expected_states);
/// ```
pub struct StateRecorder<State>(Arc<Mutex<Vec<State>>>);
impl<M> CheckerVisitor<M> for StateRecorder<M::State>
where
    M: Model,
    M::State: Clone,
{
    fn visit(&self, _: &M, path: Path<M::State, M::Action>) {
        self.0.lock().unwrap().push(path.last_state().clone())
    }
}
impl<State> StateRecorder<State>
where
    State: Clone,
{
    /// Returns a recorder and a function that clones the states recorded so far.
    pub fn new_with_accessor() -> (Self, impl Fn() -> Vec<State>) {
        let recorder = Self(Arc::new(Mutex::new(Default::default())));
        let accessor = {
            let r = Arc::clone(&recorder.0);
            move || r.lock().unwrap().clone()
        };
        (recorder, accessor)
    }
}

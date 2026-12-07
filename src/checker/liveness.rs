//! Private module for selective re-export.

use crate::checker::Discovery;
use crate::{Expectation, Fingerprint, HasDiscoveries, Model, fingerprint};
use dashmap::DashMap;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::SystemTime;

/// Checks `eventually` properties on a thread of its own, as finding a path that never satisfies
/// one requires a sequential search, and sets the returned flag once done.
pub(crate) fn spawn<M>(
    model: Arc<M>,
    discoveries: Arc<DashMap<&'static str, Discovery>>,
    finish_when: Arc<HasDiscoveries>,
    close_at: Option<SystemTime>,
    target_state_count: Option<NonZeroUsize>,
    target_max_depth: Option<NonZeroUsize>,
) -> (JoinHandle<()>, Arc<AtomicBool>)
where
    M: Model + Send + Sync + 'static,
    M::State: Hash,
{
    let done = Arc::new(AtomicBool::new(false));
    let guard = Done(Arc::clone(&done));
    let handle = std::thread::Builder::new()
        .name("liveness".to_owned())
        .spawn(move || {
            let _guard = guard;
            let properties = model.properties();
            let stop = |count: usize| {
                close_at.is_some_and(|t| SystemTime::now() >= t)
                    || target_state_count.is_some_and(|t| t.get() <= count)
                    || finish_when
                        .matches(&discoveries.iter().map(|r| *r.key()).collect(), &properties)
            };
            for property in &properties {
                if property.expectation != Expectation::Eventually {
                    continue;
                }
                if let Some(path) =
                    counterexample(&*model, property.condition, target_max_depth, &stop)
                {
                    discoveries.insert(property.name, path);
                }
            }
        })
        .expect("Failed to spawn a thread");
    (handle, done)
}

/// Marks liveness checking done even if the model panics, so the checker does not wait forever.
struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct Node<State> {
    low: usize,
    on_stack: bool,
    edges: Vec<(usize, usize)>,
    todo: Vec<(usize, State)>,
}

/// Finds the action indices of a path on which `condition` never holds and that ends either in a
/// state with no successors or in a cycle, with the index of the state that cycle returns to, using
/// Tarjan's algorithm over the states where it does not hold. Node ids are assigned in visiting
/// order, so a node's id is also its Tarjan index.
fn counterexample<M>(
    model: &M,
    condition: fn(&M, &M::State) -> bool,
    target_max_depth: Option<NonZeroUsize>,
    stop: &dyn Fn(usize) -> bool,
) -> Option<Discovery>
where
    M: Model,
    M::State: Hash,
{
    let mut ids: HashMap<Fingerprint, usize> = HashMap::new();
    let mut nodes: Vec<Node<M::State>> = Vec::new();
    let mut stack = Vec::new();
    let mut actions = Vec::new();
    for (init, state) in model.init_states().into_iter().enumerate() {
        let fp = fingerprint(&state);
        if !model.within_boundary(&state) || condition(model, &state) || ids.contains_key(&fp) {
            continue;
        }
        let mut path = vec![init];
        let mut frames = Vec::new();
        let mut next = Some((fp, state));
        loop {
            if let Some((fp, state)) = next.take() {
                if nodes.len() % 1024 == 0 && stop(nodes.len()) {
                    return None;
                }
                let n = nodes.len();
                ids.insert(fp, n);
                let mut todo = Vec::new();
                if target_max_depth.is_none_or(|d| path.len() < d.get()) {
                    let mut ends = true;
                    model.actions(&state, &mut actions);
                    for (a, action) in actions.drain(..).enumerate() {
                        if let Some(t) = model.next_state(&state, action) {
                            if model.within_boundary(&t) {
                                ends = false;
                                if !condition(model, &t) {
                                    todo.push((a, t));
                                }
                            }
                        }
                    }
                    if ends {
                        return Some((path, None));
                    }
                    todo.reverse();
                }
                nodes.push(Node {
                    low: n,
                    on_stack: true,
                    edges: Vec::new(),
                    todo,
                });
                stack.push(n);
                frames.push(n);
            }
            let Some(&u) = frames.last() else {
                break;
            };
            if let Some((a, t)) = nodes[u].todo.pop() {
                let fp = fingerprint(&t);
                match ids.get(&fp) {
                    Some(&v) if nodes[v].on_stack => {
                        nodes[u].edges.push((a, v));
                        nodes[u].low = nodes[u].low.min(v);
                    }
                    Some(_) => {}
                    None => {
                        let v = nodes.len();
                        nodes[u].edges.push((a, v));
                        path.push(a);
                        next = Some((fp, t));
                    }
                }
                continue;
            }
            frames.pop();
            if nodes[u].low == u {
                // The nodes above `u` on the stack form its strongly connected component.
                if stack.last() != Some(&u) || nodes[u].edges.iter().any(|&(_, v)| v == u) {
                    let loop_start = path.len() - 1;
                    path.extend(cycle(&nodes, u));
                    return Some((path, Some(loop_start)));
                }
                stack.pop();
                nodes[u].on_stack = false;
                nodes[u].edges = Vec::new();
            }
            if let Some(&p) = frames.last() {
                nodes[p].low = nodes[p].low.min(nodes[u].low);
            }
            path.pop();
        }
    }
    None
}

/// The action indices of a shortest cycle from `root` within the strongly connected component it
/// roots, whose nodes are those still on the stack from `root` on.
fn cycle<State>(nodes: &[Node<State>], root: usize) -> Vec<usize> {
    let mut parent = HashMap::new();
    let mut queue = VecDeque::from([root]);
    while let Some(n) = queue.pop_front() {
        for &(a, v) in &nodes[n].edges {
            if v >= root && nodes[v].on_stack && !parent.contains_key(&v) {
                parent.insert(v, (n, a));
                queue.push_back(v);
            }
        }
        if parent.contains_key(&root) {
            break;
        }
    }
    let mut actions = Vec::new();
    let mut n = root;
    loop {
        let (from, a) = parent[&n];
        actions.push(a);
        n = from;
        if n == root {
            break;
        }
    }
    actions.reverse();
    actions
}

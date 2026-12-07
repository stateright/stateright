//! Private module for selective re-export.

use crate::checker::Discovery;
use crate::{Expectation, Fairness, Fingerprint, HasDiscoveries, Model, fingerprint};
use dashmap::DashMap;
use id_set::IdSet;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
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
            let fairness = model.fairness();
            let stop = |count: usize| {
                close_at.is_some_and(|t| SystemTime::now() >= t)
                    || target_state_count.is_some_and(|t| t.get() <= count)
                    || finish_when
                        .matches(&discoveries.iter().map(|r| *r.key()).collect(), &properties)
            };
            for property in &properties {
                let discovery = match property.expectation {
                    Expectation::Eventually => counterexample(
                        &*model,
                        property.trigger,
                        property.condition,
                        &fairness,
                        target_max_depth,
                        &stop,
                    ),
                    Expectation::Reachable => {
                        trap(&*model, property.condition, target_max_depth, &stop)
                    }
                    _ => continue,
                };
                if let Some(discovery) = discovery {
                    discoveries.insert(property.name, discovery);
                }
            }
        })
        .expect("Failed to spawn a thread");
    (handle, done)
}

/// Finds the action indices of a shortest path to a state from which no path reaches one satisfying
/// `condition`, searching breadth first, then back from the states that satisfy it. A state the
/// search stops at, past `target_max_depth`, counts as reaching it.
fn trap<M>(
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
    let mut nodes: Vec<Visit> = Vec::new();
    let mut pending = VecDeque::new();
    let mut actions = Vec::new();
    let add = |nodes: &mut Vec<Visit>,
               pending: &mut VecDeque<(M::State, usize, usize)>,
               state: M::State,
               parent: Option<usize>,
               index: usize,
               depth: usize| {
        let id = nodes.len();
        nodes.push(Visit {
            parent: parent.unwrap_or(id),
            index,
            previous: Vec::new(),
            reaches: condition(model, &state),
        });
        pending.push_back((state, id, depth));
        id
    };
    for (i, state) in model.init_states().into_iter().enumerate() {
        if model.within_boundary(&state) {
            if let Entry::Vacant(entry) = ids.entry(fingerprint(&state)) {
                entry.insert(add(&mut nodes, &mut pending, state, None, i, 1));
            }
        }
    }
    while let Some((state, id, depth)) = pending.pop_front() {
        if id % 1024 == 0 && stop(id) {
            return None;
        }
        if target_max_depth.is_some_and(|d| depth >= d.get()) {
            nodes[id].reaches = true;
            continue;
        }
        model.actions(&state, &mut actions);
        for (a, action) in actions.drain(..).enumerate() {
            if let Some(t) = model.next_state(&state, action) {
                if model.within_boundary(&t) {
                    let next = match ids.entry(fingerprint(&t)) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => {
                            *entry.insert(add(&mut nodes, &mut pending, t, Some(id), a, depth + 1))
                        }
                    };
                    nodes[next].previous.push(id);
                }
            }
        }
    }
    let mut back: Vec<usize> = (0..nodes.len()).filter(|&i| nodes[i].reaches).collect();
    while let Some(i) = back.pop() {
        for k in 0..nodes[i].previous.len() {
            let p = nodes[i].previous[k];
            if !nodes[p].reaches {
                nodes[p].reaches = true;
                back.push(p);
            }
        }
    }
    let mut i = nodes.iter().position(|n| !n.reaches)?;
    let mut path = vec![nodes[i].index];
    while nodes[i].parent != i {
        i = nodes[i].parent;
        path.push(nodes[i].index);
    }
    path.reverse();
    Some((path, None))
}

/// A state the reachability search visited.
struct Visit {
    /// The state it was first reached from, or itself for an init state
    parent: usize,
    /// The action index from its parent, or its init state index
    index: usize,
    previous: Vec<usize>,
    reaches: bool,
}

/// Marks liveness checking done even if the model panics, so the checker does not wait forever.
struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// An action index, the node it leads to and the fairness classes it is in.
type Edge = (usize, usize, IdSet);

struct Node<State> {
    low: usize,
    on_stack: bool,
    /// The fairness classes of the actions enabled in this node's state.
    enabled: IdSet,
    edges: Vec<Edge>,
    todo: Vec<(usize, State, IdSet)>,
}

/// Finds the action indices of a path through an init state, or a state satisfying `trigger` if
/// any, after which `condition` never holds, and that ends either in a state with no successors or
/// in a fair cycle, with the index of the state that cycle returns to. It searches from each such
/// state, found breadth first, with Tarjan's algorithm over the states where `condition` does not
/// hold. Node ids are assigned in visiting order, so a node's id is also its Tarjan index.
fn counterexample<M>(
    model: &M,
    trigger: Option<fn(&M, &M::State) -> bool>,
    condition: fn(&M, &M::State) -> bool,
    fairness: &[Fairness<M>],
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
    let mut count = 0;
    let mut seen = HashSet::new();
    let mut roots: VecDeque<_> = model
        .init_states()
        .into_iter()
        .enumerate()
        .filter(|(_, s)| model.within_boundary(s) && seen.insert(fingerprint(s)))
        .map(|(i, s)| (s, vec![i]))
        .collect();
    while let Some((state, mut path)) = roots.pop_front() {
        if let Some(trigger) = trigger {
            count += 1;
            if count % 1024 == 0 && stop(count) {
                return None;
            }
            if target_max_depth.is_none_or(|d| path.len() < d.get()) {
                model.actions(&state, &mut actions);
                for (a, action) in actions.drain(..).enumerate() {
                    if let Some(t) = model.next_state(&state, action) {
                        if model.within_boundary(&t) && seen.insert(fingerprint(&t)) {
                            roots.push_back((t, [&path[..], &[a]].concat()));
                        }
                    }
                }
            }
            if !trigger(model, &state) {
                continue;
            }
        }
        let fp = fingerprint(&state);
        if condition(model, &state) || ids.contains_key(&fp) {
            continue;
        }
        let mut frames = Vec::new();
        let mut next = Some((fp, state));
        loop {
            if let Some((fp, state)) = next.take() {
                count += 1;
                if count % 1024 == 0 && stop(count) {
                    return None;
                }
                let n = nodes.len();
                ids.insert(fp, n);
                let (mut enabled, mut todo) = (IdSet::new(), Vec::new());
                if target_max_depth.is_none_or(|d| path.len() < d.get()) {
                    let mut ends = true;
                    model.actions(&state, &mut actions);
                    for (a, action) in actions.drain(..).enumerate() {
                        let classes: IdSet = (0..fairness.len())
                            .filter(|&c| (fairness[c].0)(model, &action))
                            .collect();
                        if let Some(t) = model.next_state(&state, action) {
                            if model.within_boundary(&t) {
                                ends = false;
                                enabled.inplace_union(&classes);
                                if !condition(model, &t) {
                                    todo.push((a, t, classes));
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
                    enabled,
                    edges: Vec::new(),
                    todo,
                });
                stack.push(n);
                frames.push(n);
            }
            let Some(&u) = frames.last() else {
                break;
            };
            if let Some((a, t, classes)) = nodes[u].todo.pop() {
                let fp = fingerprint(&t);
                match ids.get(&fp) {
                    Some(&v) if nodes[v].on_stack => {
                        nodes[u].edges.push((a, v, classes));
                        nodes[u].low = nodes[u].low.min(v);
                    }
                    Some(_) => {}
                    None => {
                        let v = nodes.len();
                        nodes[u].edges.push((a, v, classes));
                        path.push(a);
                        next = Some((fp, t));
                    }
                }
                continue;
            }
            frames.pop();
            if nodes[u].low == u {
                // The nodes above `u` on the stack form its strongly connected component, which
                // has a fair cycle if no fairness class stays enabled in it without being taken.
                let component = stack.split_off(stack.iter().rposition(|&n| n == u).unwrap());
                let mut cyclic = false;
                let mut unfair = IdSet::new_filled(fairness.len());
                for &m in &component {
                    unfair.inplace_intersection(&nodes[m].enabled);
                    for (_, v, classes) in &nodes[m].edges {
                        if *v >= u && nodes[*v].on_stack {
                            cyclic = true;
                            unfair.inplace_difference(classes);
                        }
                    }
                }
                if cyclic && unfair.is_empty() {
                    let loop_start = path.len() - 1;
                    path.extend(cycle(&nodes, u, fairness.len()));
                    return Some((path, Some(loop_start)));
                }
                for m in component {
                    nodes[m].on_stack = false;
                    nodes[m].enabled = IdSet::new();
                    nodes[m].edges = Vec::new();
                }
            }
            if let Some(&p) = frames.last() {
                nodes[p].low = nodes[p].low.min(nodes[u].low);
            }
            path.pop();
        }
    }
    None
}

/// The action indices of a cycle from `root` within the strongly connected component it roots that,
/// for each fairness class, takes one of its actions or passes a state where none is enabled.
fn cycle<State>(nodes: &[Node<State>], root: usize, classes: usize) -> Vec<usize> {
    let mut at = root;
    let mut actions = Vec::new();
    for c in 0..classes {
        if nodes[at].enabled.contains(c) {
            for (a, v) in steps(nodes, root, at, |(_, v, taken)| {
                taken.contains(c) || !nodes[*v].enabled.contains(c)
            }) {
                actions.push(a);
                at = v;
            }
        }
    }
    if at != root || actions.is_empty() {
        actions.extend(
            steps(nodes, root, at, |(_, v, _)| *v == root)
                .iter()
                .map(|s| s.0),
        );
    }
    actions
}

/// The action indices and nodes of a shortest path from `from` within the strongly connected
/// component `root` roots, whose nodes are those still on the stack from `root` on, that ends with
/// an edge `done` accepts.
fn steps<State>(
    nodes: &[Node<State>],
    root: usize,
    from: usize,
    done: impl Fn(&Edge) -> bool,
) -> Vec<(usize, usize)> {
    let mut parents = HashMap::new();
    let mut queue = VecDeque::from([from]);
    while let Some(n) = queue.pop_front() {
        for edge in nodes[n].edges.iter() {
            let (a, v, _) = *edge;
            if v < root || !nodes[v].on_stack {
                continue;
            }
            if done(edge) {
                let mut steps = vec![(a, v)];
                let mut m = n;
                while m != from {
                    let (prev, a) = parents[&m];
                    steps.push((a, m));
                    m = prev;
                }
                steps.reverse();
                return steps;
            }
            if v != from {
                if let Entry::Vacant(entry) = parents.entry(v) {
                    entry.insert((n, a));
                    queue.push_back(v);
                }
            }
        }
    }
    unreachable!("a strongly connected component reaches each of its nodes")
}

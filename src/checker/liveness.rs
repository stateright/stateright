//! Private module for selective re-export.

use super::CheckContext;
use crate::checker::{Discovery, StopReason};
use crate::{Expectation, Fairness, Fingerprint, HasDiscoveries, Model, Predicate, fingerprint};
use dashmap::DashMap;
use id_set::IdSet;
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::Arc;

/// Search for temporal counterexamples sequentially on a dedicated worker.
pub(super) fn spawn<'s, M>(
    workers: &mut super::WorkerGroup<'_, 's>,
    context: &'s CheckContext<'_, '_, M>,
    discoveries: Arc<DashMap<&'static str, Discovery>>,
    finish_when: Arc<HasDiscoveries>,
    target_state_count: Option<NonZeroUsize>,
    target_max_depth: Option<NonZeroUsize>,
) where
    M: Model + Send + Sync + 's,
    M::State: Hash + 's,
{
    workers.spawn("liveness".to_owned(), move || {
        let model = context.model;
        let properties = context.spec.properties;
        let fairness = context.spec.assuming;
        for property in properties {
            // A bounded search can still find a counterexample, but it
            // cannot establish absence if it skipped an expansion.
            let outcome = Cell::new(Ok(()));
            let stop = |count: usize| {
                let why = if let Some(reason) = context.shutdown.interruption() {
                    reason
                } else if target_state_count.is_some_and(|t| t.get() <= count) {
                    StopReason::StateLimit
                } else if finish_when
                    .matches(&discoveries.iter().map(|r| *r.key()).collect(), properties)
                {
                    StopReason::FinishWhen
                } else {
                    return false;
                };
                outcome.set(Err(why));
                true
            };
            let cutoff = |depth: usize| {
                if target_max_depth.is_some_and(|limit| depth >= limit.get()) {
                    outcome.set(Err(StopReason::DepthLimit));
                    true
                } else {
                    false
                }
            };
            let discovery = match property.expectation {
                Expectation::Eventually => counterexample(
                    model,
                    property.trigger,
                    property.condition,
                    fairness,
                    &cutoff,
                    &stop,
                ),
                Expectation::Reachable => trap(model, property.condition, &cutoff, &stop),
                _ => continue,
            };
            if let Some(discovery) = discovery {
                discoveries.insert(property.name, discovery);
            } else {
                context.temporal.lock().insert(property.name, outcome.get());
            }
        }
    });
}

/// Finds a shortest path to a state from which `condition` can never be reached.
/// After searching breadth first, work backwards from states satisfying `condition`
/// and from states at the depth cutoff. An unexplored continuation might satisfy
/// `condition`, so we cannot declare any state that reaches the cutoff trapped.
fn trap<M>(
    model: &M,
    condition: Predicate<'_, M::State>,
    cutoff: &dyn Fn(usize) -> bool,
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
            reaches: condition(&state),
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
        if cutoff(depth) {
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
    trigger: Option<Predicate<'_, M::State>>,
    condition: Predicate<'_, M::State>,
    fairness: &[Fairness<'_, M::Action>],
    cutoff: &dyn Fn(usize) -> bool,
    stop: &dyn Fn(usize) -> bool,
) -> Option<Discovery>
where
    M: Model,
    M::State: Hash,
{
    let strong: IdSet = (0..fairness.len()).filter(|&c| fairness[c].1).collect();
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
            if !cutoff(path.len()) {
                model.actions(&state, &mut actions);
                for (a, action) in actions.drain(..).enumerate() {
                    if let Some(t) = model.next_state(&state, action) {
                        if model.within_boundary(&t) && seen.insert(fingerprint(&t)) {
                            roots.push_back((t, [&path[..], &[a]].concat()));
                        }
                    }
                }
            }
            if !trigger(&state) {
                continue;
            }
        }
        let fp = fingerprint(&state);
        if condition(&state) || ids.contains_key(&fp) {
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
                if !cutoff(path.len()) {
                    let mut ends = true;
                    model.actions(&state, &mut actions);
                    for (a, action) in actions.drain(..).enumerate() {
                        let classes: IdSet = (0..fairness.len())
                            .filter(|&c| (fairness[c].0)(&action))
                            .collect();
                        if let Some(t) = model.next_state(&state, action) {
                            if model.within_boundary(&t) {
                                ends = false;
                                enabled.inplace_union(&classes);
                                if !condition(&t) {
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
                // Extract the strongly connected component rooted at `u` and
                // search it for a cycle satisfying all fairness assumptions.
                let component = stack.split_off(stack.iter().rposition(|&n| n == u).unwrap());
                if let Some(part) = fair_part(&nodes, &component, &strong, fairness.len()) {
                    // Into the fair part of the component, then around it.
                    let mut start = u;
                    if !part.contains(&u) {
                        let into = steps(&nodes, &|v| v >= u && nodes[v].on_stack, u, |e| {
                            part.contains(&e.1)
                        });
                        for (a, v) in into {
                            path.push(a);
                            start = v;
                        }
                    }
                    let loop_start = path.len() - 1;
                    path.extend(cycle(&nodes, &part, start, &strong, fairness.len()));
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

/// Finds a strongly connected subset of `members` containing a fair cycle, if one exists.
///
/// If a strongly fair action class is enabled somewhere in the component
/// but no internal transition belongs to that class, a fair cycle must
/// avoid every state that enables it. Remove those states and search the
/// remaining components recursively.
fn fair_part<State>(
    nodes: &[Node<State>],
    members: &[usize],
    strong: &IdSet,
    classes: usize,
) -> Option<HashSet<usize>> {
    let part: HashSet<usize> = members.iter().copied().collect();
    let (mut everywhere, mut anywhere) = (IdSet::new_filled(classes), IdSet::new());
    let (mut taken, mut cyclic) = (IdSet::new(), false);
    for &m in members {
        everywhere.inplace_intersection(&nodes[m].enabled);
        anywhere.inplace_union(&nodes[m].enabled);
        for (_, v, edge) in &nodes[m].edges {
            if part.contains(v) {
                cyclic = true;
                taken.inplace_union(edge);
            }
        }
    }
    everywhere.inplace_difference(&taken);
    if !cyclic || !everywhere.is_empty() {
        return None;
    }
    anywhere.inplace_intersection(strong);
    anywhere.inplace_difference(&taken);
    if anywhere.is_empty() {
        return Some(part);
    }
    let rest: Vec<usize> = members
        .iter()
        .copied()
        .filter(|&m| nodes[m].enabled.is_disjoint(&anywhere))
        .collect();
    components(nodes, &rest)
        .into_iter()
        .find_map(|c| fair_part(nodes, &c, strong, classes))
}

/// The strongly connected components of `members`, through the edges between them: Tarjan's
/// algorithm again, over the edges recorded while their nodes were on the stack.
fn components<State>(nodes: &[Node<State>], members: &[usize]) -> Vec<Vec<usize>> {
    let part: HashSet<usize> = members.iter().copied().collect();
    let (mut index, mut low) = (HashMap::new(), HashMap::new());
    let (mut stack, mut on_stack, mut found) = (Vec::new(), HashSet::new(), Vec::new());
    for &root in members {
        if index.contains_key(&root) {
            continue;
        }
        let mut frames = vec![(root, 0)];
        while let Some(&(n, edge)) = frames.last() {
            if edge == 0 && !index.contains_key(&n) {
                index.insert(n, index.len());
                low.insert(n, index[&n]);
                stack.push(n);
                on_stack.insert(n);
            }
            match nodes[n].edges.get(edge).map(|e| e.1) {
                Some(v) => {
                    frames.last_mut().unwrap().1 += 1;
                    if !part.contains(&v) {
                        continue;
                    }
                    if !index.contains_key(&v) {
                        frames.push((v, 0));
                    } else if on_stack.contains(&v) {
                        low.insert(n, low[&n].min(index[&v]));
                    }
                }
                None => {
                    frames.pop();
                    if low[&n] == index[&n] {
                        let component =
                            stack.split_off(stack.iter().rposition(|&m| m == n).unwrap());
                        component.iter().for_each(|m| {
                            on_stack.remove(m);
                        });
                        found.push(component);
                    }
                    if let Some(&(p, _)) = frames.last() {
                        low.insert(p, low[&p].min(low[&n]));
                    }
                }
            }
        }
    }
    found
}

/// The action indices of a cycle from `start` within `part` that takes an action of each strong class
/// enabled in it, and for each weak class takes one of its actions or passes a state where none is
/// enabled.
fn cycle<State>(
    nodes: &[Node<State>],
    part: &HashSet<usize>,
    start: usize,
    strong: &IdSet,
    classes: usize,
) -> Vec<usize> {
    let inside = |v: usize| part.contains(&v);
    let mut needed = IdSet::new();
    part.iter()
        .for_each(|&m| needed.inplace_union(&nodes[m].enabled));
    needed.inplace_intersection(strong);
    let mut at = start;
    let mut actions = Vec::new();
    for c in 0..classes {
        let walk = if needed.contains(c) {
            steps(nodes, &inside, at, |e| e.2.contains(c))
        } else if !strong.contains(c) && nodes[at].enabled.contains(c) {
            steps(nodes, &inside, at, |e| {
                e.2.contains(c) || !nodes[e.1].enabled.contains(c)
            })
        } else {
            continue;
        };
        for (a, v) in walk {
            actions.push(a);
            at = v;
        }
    }
    if at != start || actions.is_empty() {
        actions.extend(
            steps(nodes, &inside, at, |e| e.1 == start)
                .iter()
                .map(|s| s.0),
        );
    }
    actions
}

/// The action indices and nodes of a shortest path from `from` through the nodes `inside` accepts,
/// which must be strongly connected, that ends with an edge `done` accepts.
fn steps<State>(
    nodes: &[Node<State>],
    inside: &dyn Fn(usize) -> bool,
    from: usize,
    done: impl Fn(&Edge) -> bool,
) -> Vec<(usize, usize)> {
    let mut parents = HashMap::new();
    let mut queue = VecDeque::from([from]);
    while let Some(n) = queue.pop_front() {
        for edge in nodes[n].edges.iter() {
            let (a, v, _) = *edge;
            if !inside(v) {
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
    unreachable!("a strongly connected part reaches each of its nodes")
}

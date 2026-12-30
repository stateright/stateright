//! Private module for selective re-export.

// This can be made more efficient by introducing a `Network` trait once
// https://github.com/rust-lang/rust/issues/44265 stabilizes, enabling a
// `Network::Iterator<'a>` type constructor.
//
// ```
// trait Network<Msg> {
//     type Iterator<'a> ...
//     ...
// }
// ```

use crate::actor::Id;
use crate::util::{HashableHashSet, hash_map_entries};
use crate::{Rewrite, RewritePlan};
use hashbrown::{HashMap, hash_map};
use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::collections::{btree_map, hash_set};
use std::fmt::{self, Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::str::FromStr;

/// Indicates the source and destination for a message.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize)]
pub struct Envelope<Msg> {
    pub src: Id,
    pub dst: Id,
    pub msg: Msg,
}

impl<Msg> Envelope<&Msg> {
    /// Converts an [`Envelope`] with a message reference to one that owns the message.
    pub fn to_cloned_msg(&self) -> Envelope<Msg>
    where
        Msg: Clone,
    {
        Envelope {
            src: self.src,
            dst: self.dst,
            msg: self.msg.clone(),
        }
    }
}

/// Counts the copies of each envelope in an unordered, nonduplicating network.
/// Construct one with [`Network::new_unordered_nonduplicating`].
#[derive(Clone, Eq, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub struct MessageMultiset<Msg: Eq + Hash>(HashMap<Envelope<Msg>, usize, ahash::RandomState>);

impl<Msg: Debug + Eq + Hash> Debug for MessageMultiset<Msg> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<Msg: Eq + Hash> Default for MessageMultiset<Msg> {
    fn default() -> Self {
        Self(HashMap::with_hasher(crate::stable::build_hasher()))
    }
}

impl<Msg: Eq + Hash> Hash for MessageMultiset<Msg> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_map_entries(self.0.len(), &self.0, state);
    }
}

impl<Msg: Ord + Hash> PartialOrd for MessageMultiset<Msg> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Msg: Ord + Hash> Ord for MessageMultiset<Msg> {
    fn cmp(&self, other: &Self) -> Ordering {
        let mut left: Vec<_> = self.0.iter().collect();
        let mut right: Vec<_> = other.0.iter().collect();
        left.sort_unstable();
        right.sort_unstable();
        left.cmp(&right)
    }
}

/// Represents a network of messages.
#[expect(
    clippy::derive_ord_xor_partial_ord,
    reason = "Deriving PartialOrd would omit the Msg: Ord bound needed to sort multiset entries"
)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, serde::Serialize)]
pub enum Network<Msg>
where
    Msg: Eq + Hash,
{
    /// Indicates that messages have no ordering (racing one another), and can be redelivered.
    UnorderedDuplicating(HashableHashSet<Envelope<Msg>>, Option<Envelope<Msg>>),

    /// Indicates that messages have no ordering (racing one another), and will not be redelivered.
    UnorderedNonDuplicating(MessageMultiset<Msg>),

    /// Indicates that directed message flows between pairs of actors are ordered. Does not
    /// indicate any ordering across different flows. Each direction for a pair of actors is a
    /// different flow.
    ///
    /// # See Also
    ///
    /// The [`ordered_reliable_link`] module partially implements this contract as long as actors do
    /// not restart. A later version of the module and checker will account for actor restarts.
    ///
    /// [`ordered_reliable_link`]: crate::actor::ordered_reliable_link
    Ordered(BTreeMap<(Id, Id), VecDeque<Msg>>),
}

impl<Msg: Ord + Hash> PartialOrd for Network<Msg> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Msg> Network<Msg>
where
    Msg: Eq + Hash,
{
    /// Indicates that directed message flows between pairs of actors are ordered. Does not
    /// indicate any ordering across different flows. Each direction for a pair of actors is a
    /// different flow.
    ///
    /// # See Also
    ///
    /// The [`ordered_reliable_link`] module partially implements this contract as long as actors do
    /// not restart. A later version of the module and checker will account for actor restarts.
    ///
    /// [`ordered_reliable_link`]: crate::actor::ordered_reliable_link
    pub fn new_ordered(envelopes: impl IntoIterator<Item = Envelope<Msg>>) -> Self {
        let mut this = Self::Ordered(BTreeMap::new());
        for env in envelopes {
            this.send(env);
        }
        this
    }

    /// Indicates that messages have no ordering (racing one another), and can be redelivered.
    /// It also sets the last message delivered.
    ///
    /// See also: [`Self::new_unordered_duplicating`]
    pub fn new_unordered_duplicating_with_last_msg(
        envelopes: impl IntoIterator<Item = Envelope<Msg>>,
        last_msg: Option<Envelope<Msg>>,
    ) -> Self {
        let mut this = Self::UnorderedDuplicating(
            HashableHashSet::with_hasher(crate::stable::build_hasher()),
            last_msg,
        );
        for env in envelopes {
            this.send(env);
        }
        this
    }

    /// Indicates that messages have no ordering (racing one another), and can be redelivered.
    ///
    /// See also: [`Self::new_unordered_nonduplicating`]
    pub fn new_unordered_duplicating(envelopes: impl IntoIterator<Item = Envelope<Msg>>) -> Self {
        let mut this = Self::UnorderedDuplicating(
            HashableHashSet::with_hasher(crate::stable::build_hasher()),
            None,
        );
        for env in envelopes {
            this.send(env);
        }
        this
    }

    /// Indicates that messages have no ordering (racing one another), and will not be redelivered.
    ///
    /// See also: [`Self::new_unordered_duplicating`]
    pub fn new_unordered_nonduplicating(
        envelopes: impl IntoIterator<Item = Envelope<Msg>>,
    ) -> Self {
        let mut this = Self::UnorderedNonDuplicating(MessageMultiset::default());
        for env in envelopes {
            this.send(env);
        }
        this
    }

    /// Returns a vector of names that can be parsed using [`FromStr`].
    pub fn names() -> Vec<&'static str> {
        struct IterStr<Msg: Eq + Hash>(Option<Network<Msg>>);
        impl<Msg: Eq + Hash> Iterator for IterStr<Msg> {
            type Item = &'static str;
            fn next(&mut self) -> Option<Self::Item> {
                if let Some(network) = &self.0 {
                    match network {
                        Network::Ordered(_) => {
                            self.0 = Some(Network::UnorderedDuplicating(Default::default(), None));
                            Some("ordered")
                        }
                        Network::UnorderedDuplicating(_, _) => {
                            self.0 = Some(Network::UnorderedNonDuplicating(Default::default()));
                            Some("unordered_duplicating")
                        }
                        Network::UnorderedNonDuplicating(_) => {
                            self.0 = None;
                            Some("unordered_nonduplicating")
                        }
                    }
                } else {
                    None
                }
            }
        }
        IterStr::<Msg>(Some(Network::Ordered(Default::default()))).collect()
    }

    /// Returns an iterator over all envelopes in the network.
    pub fn iter_all(&self) -> NetworkIter<'_, Msg> {
        match self {
            Network::UnorderedDuplicating(set, _) => NetworkIter::UnorderedDuplicating(set.iter()),
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => {
                NetworkIter::UnorderedNonDuplicating(None, multiset.iter())
            }
            Network::Ordered(map) => NetworkIter::Ordered(None, map.iter()),
        }
    }

    /// Returns an iterator over all distinct deliverable envelopes in the network.
    pub fn iter_deliverable(&self) -> NetworkDeliverableIter<'_, Msg> {
        match self {
            Network::UnorderedDuplicating(set, _) => {
                NetworkDeliverableIter::UnorderedDuplicating(set.iter())
            }
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => {
                NetworkDeliverableIter::UnorderedNonDuplicating(multiset.keys())
            }
            Network::Ordered(map) => NetworkDeliverableIter::Ordered(map.iter()),
        }
    }

    /// Returns the number of messages in the network.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        match self {
            Network::UnorderedDuplicating(set, _) => set.len(),
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => multiset.values().sum(),
            Network::Ordered(map) => map.values().map(VecDeque::len).sum(),
        }
    }

    /// Sends a message.
    pub(crate) fn send(&mut self, envelope: Envelope<Msg>) {
        match self {
            Network::UnorderedDuplicating(set, _) => {
                set.insert(envelope);
            }
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => {
                *multiset.entry(envelope).or_insert(0) += 1;
            }
            Network::Ordered(map) => {
                map.entry((envelope.src, envelope.dst))
                    .or_insert_with(|| VecDeque::with_capacity(1))
                    .push_back(envelope.msg);
            }
        }
    }

    pub(crate) fn clone_after_delivery(&self, envelope: &Envelope<Msg>) -> Self
    where
        Msg: Clone,
    {
        if let Self::UnorderedDuplicating(set, _) = self {
            // Avoid cloning the previous delivery just to overwrite it.
            Self::UnorderedDuplicating(set.clone(), Some(envelope.clone()))
        } else {
            let mut next = self.clone();
            next.remove(envelope);
            next
        }
    }

    pub(crate) fn remove(&mut self, envelope: &Envelope<Msg>) {
        match self {
            Network::UnorderedDuplicating(set, _) => {
                set.remove(envelope);
            }
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => {
                let hash_map::EntryRef::Occupied(mut entry) = multiset.entry_ref(envelope) else {
                    panic!("envelope not found");
                };
                assert!(*entry.get() > 0);
                if *entry.get() == 1 {
                    entry.remove();
                } else {
                    *entry.get_mut() -= 1;
                }
            }
            Network::Ordered(map) => {
                let flow = match map.entry((envelope.src, envelope.dst)) {
                    Entry::Vacant(_) => panic!(
                        "flow not found. src={:?}, dst={:?}",
                        envelope.src, envelope.dst
                    ),
                    Entry::Occupied(flow) => flow,
                };
                let i = flow
                    .get()
                    .iter()
                    .position(|x| x == &envelope.msg)
                    .expect("message not found");
                // Removing the last message must restore the network to its state
                // before the first send, including the absence of this flow.
                if flow.get().len() == 1 {
                    flow.remove();
                } else {
                    flow.into_mut().remove(i);
                }
            }
        }
    }
}

impl<Msg> FromStr for Network<Msg>
where
    Msg: Eq + Hash,
{
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ordered" => Ok(Self::new_ordered([])),
            "unordered_duplicating" => Ok(Self::new_unordered_duplicating([])),
            "unordered_nonduplicating" => Ok(Self::new_unordered_nonduplicating([])),
            _ => Err(format!("unable to parse network name: {s}")),
        }
    }
}

impl<Msg> Rewrite<Id> for Network<Msg>
where
    Msg: Eq + Hash + Rewrite<Id>,
{
    fn rewrite<S>(&self, plan: &RewritePlan<Id, S>) -> Self {
        match self {
            Network::UnorderedDuplicating(set, last_msg) => {
                Network::UnorderedDuplicating(set.rewrite(plan), last_msg.rewrite(plan))
            }
            Network::UnorderedNonDuplicating(MessageMultiset(multiset)) => {
                let mut rewritten = MessageMultiset::default();
                rewritten.0.extend(
                    multiset
                        .iter()
                        .map(|(env, count)| (env.rewrite(plan), *count)),
                );
                Network::UnorderedNonDuplicating(rewritten)
            }
            Network::Ordered(map) => Network::Ordered(map.rewrite(plan)),
        }
    }
}

pub enum NetworkIter<'a, Msg> {
    UnorderedDuplicating(hash_set::Iter<'a, Envelope<Msg>>),
    UnorderedNonDuplicating(
        // Envelope and number of copies left to return.
        Option<(Envelope<&'a Msg>, usize)>,
        hash_map::Iter<'a, Envelope<Msg>, usize>,
    ),
    Ordered(
        // Channel and index of the next message to return.
        Option<(Id, Id, &'a VecDeque<Msg>, usize)>,
        btree_map::Iter<'a, (Id, Id), VecDeque<Msg>>,
    ),
}

impl<'a, Msg> Iterator for NetworkIter<'a, Msg> {
    type Item = Envelope<&'a Msg>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            NetworkIter::UnorderedDuplicating(it) => it.next().map(|env| Envelope {
                src: env.src,
                dst: env.dst,
                msg: &env.msg,
            }),
            NetworkIter::UnorderedNonDuplicating(active, it) => {
                let (env, remaining) = match active.take() {
                    Some(entry) => entry,
                    None => {
                        let (&Envelope { src, dst, ref msg }, &count) = it.next()?;
                        (Envelope { src, dst, msg }, count)
                    }
                };
                if remaining > 1 {
                    *active = Some((env, remaining - 1));
                }
                Some(env)
            }
            NetworkIter::Ordered(active, it) => {
                let (src, dst, messages, index) = match active.take() {
                    Some(channel) => channel,
                    None => {
                        let (&(src, dst), messages) = it.next()?;
                        (src, dst, messages, 0)
                    }
                };
                if index + 1 < messages.len() {
                    *active = Some((src, dst, messages, index + 1));
                }
                Some(Envelope {
                    src,
                    dst,
                    msg: &messages[index],
                })
            }
        }
    }
}

pub enum NetworkDeliverableIter<'a, Msg> {
    UnorderedDuplicating(hash_set::Iter<'a, Envelope<Msg>>),
    UnorderedNonDuplicating(hash_map::Keys<'a, Envelope<Msg>, usize>),
    Ordered(btree_map::Iter<'a, (Id, Id), VecDeque<Msg>>),
}

impl<'a, Msg> Iterator for NetworkDeliverableIter<'a, Msg> {
    type Item = Envelope<&'a Msg>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            NetworkDeliverableIter::UnorderedDuplicating(it) => it.next().map(|env| Envelope {
                src: env.src,
                dst: env.dst,
                msg: &env.msg,
            }),
            NetworkDeliverableIter::UnorderedNonDuplicating(it) => it.next().map(|env| Envelope {
                src: env.src,
                dst: env.dst,
                msg: &env.msg,
            }),
            NetworkDeliverableIter::Ordered(it) => it.next().map(|(&(src, dst), messages)| {
                let msg = messages.front().expect("empty channel");
                Envelope { src, dst, msg }
            }),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn multiset_ordering_distinguishes_messages_with_the_same_hash() {
        #[derive(Eq, PartialEq, Ord, PartialOrd)]
        struct Message(u8);
        impl Hash for Message {
            fn hash<H: Hasher>(&self, _: &mut H) {}
        }

        let network = |value| {
            Network::new_unordered_nonduplicating([Envelope {
                src: Id::from(0),
                dst: Id::from(1),
                msg: Message(value),
            }])
        };
        assert_eq!(BTreeSet::from([network(1), network(2)]).len(), 2);
    }

    #[test]
    fn iter_all_returns_each_queued_copy_once() {
        let packet = |src, dst, msg| Envelope {
            src: Id::from(src),
            dst: Id::from(dst),
            msg,
        };
        let entries = [
            packet(0, 1, 'b'),
            packet(0, 1, 'a'),
            packet(0, 1, 'b'),
            packet(1, 2, 'c'),
        ];
        let messages = |n: Network<char>| {
            // Stop after one extra copy in case the iterator repeats forever.
            n.iter_all()
                .take(entries.len() + 1)
                .map(|e| e.to_cloned_msg())
                .collect::<Vec<_>>()
        };
        assert_eq!(messages(Network::new_ordered(entries)), entries);
        let mut unordered = messages(Network::new_unordered_nonduplicating(entries));
        let mut expected = entries;
        expected.sort_unstable();
        unordered.sort_unstable();
        assert_eq!(unordered, expected);
    }

    #[test]
    fn delivery_and_loss_each_remove_one_copy() {
        let envelope = Envelope {
            src: Id::from(0),
            dst: Id::from(1),
            msg: "ping",
        };
        let original = Network::new_unordered_nonduplicating([envelope, envelope]);
        let mut network = original.clone_after_delivery(&envelope);
        assert_eq!(network.len(), 1);
        network.remove(&envelope);
        assert_eq!(network, Network::new_unordered_nonduplicating([]));
    }

    #[test]
    fn can_enumerate_and_parse_names() {
        assert_eq!(
            Network::<()>::names()
                .into_iter()
                .map(Network::<()>::from_str)
                .map(Result::unwrap)
                .collect::<BTreeSet<_>>(),
            vec![
                Network::new_ordered([]),
                Network::new_unordered_duplicating([]),
                Network::new_unordered_nonduplicating([]),
            ]
            .into_iter()
            .collect()
        );
    }
}

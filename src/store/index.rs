//! The index of a tree's pages: an ordered map from a page's first key to the page, which
//! is cheap to clone, so that each read takes a version of it.
//!
//! Glossary:
//!   node     up to `WIDTH` entries in key order: a leaf's hold the values, and an inner
//!            node's each a child and the first key below it
//!   path     the nodes from the root to a leaf
//!   version  a clone, which shares every node with the index it was made from. A
//!            change copies the nodes of its path that a version holds, and no others,
//!            e.g. 3 of the 208 nodes of an index of 6,400 pages

use std::sync::Arc;

/// The most entries of a node. A wider node makes the index shallower and each copy of a
/// path longer.
const WIDTH: usize = 32;

pub type Key = Arc<[u8]>;

#[derive(Clone)]
pub struct Index<V> {
    root: Arc<Node<V>>,
    len: usize,
}

/// Only the root of an empty index has no entries.
#[derive(Clone)]
enum Node<V> {
    Leaf(Vec<(Key, V)>),
    /// NOTE: each key is the first of the child's, exactly, as `Index::floor()` goes down
    /// one path and does not go back.
    Inner(Vec<(Key, Arc<Node<V>>)>),
}

impl<V> Default for Index<V> {
    fn default() -> Self {
        Index {
            root: Arc::new(Node::Leaf(Vec::new())),
            len: 0,
        }
    }
}

impl<V: Clone> FromIterator<(Key, V)> for Index<V> {
    fn from_iter<I: IntoIterator<Item = (Key, V)>>(entries: I) -> Self {
        let mut index = Index::default();
        for (key, value) in entries {
            index.insert(key, value);
        }
        index
    }
}

impl<V> Index<V> {
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether it and `other` are the same version, so that they hold the same.
    pub fn same(&self, other: &Index<V>) -> bool {
        Arc::ptr_eq(&self.root, &other.root)
    }

    /// The entry with the greatest key at or before `key`.
    pub fn floor(&self, key: &[u8]) -> Option<(&Key, &V)> {
        let mut node = &*self.root;
        loop {
            match node {
                Node::Leaf(entries) => {
                    let at = upto(entries, key).checked_sub(1)?;
                    return Some((&entries[at].0, &entries[at].1));
                }
                Node::Inner(children) => node = &children[upto(children, key).checked_sub(1)?].1,
            }
        }
    }

    pub fn first(&self) -> Option<(&Key, &V)> {
        self.iter().next()
    }

    pub fn last(&self) -> Option<(&Key, &V)> {
        let mut node = &*self.root;
        loop {
            match node {
                Node::Leaf(entries) => return entries.last().map(|(key, value)| (key, value)),
                Node::Inner(children) => node = &children.last()?.1,
            }
        }
    }

    /// The entry with the least key past `key`.
    pub fn after(&self, key: &[u8]) -> Option<(&Key, &V)> {
        self.from(key).find(|(found, _)| ***found > *key)
    }

    /// Every entry, in key order.
    pub fn iter(&self) -> Iter<'_, V> {
        Iter {
            path: vec![(&self.root, 0)],
        }
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    /// The entries in key order from the one `floor()` gives, or from the first.
    pub fn from(&self, key: &[u8]) -> Iter<'_, V> {
        let mut path = Vec::new();
        let mut node = &*self.root;
        loop {
            match node {
                Node::Leaf(entries) => {
                    path.push((node, upto(entries, key).saturating_sub(1)));
                    return Iter { path };
                }
                Node::Inner(children) => {
                    let at = upto(children, key).saturating_sub(1);
                    path.push((node, at + 1));
                    node = &children[at].1;
                }
            }
        }
    }
}

impl<V: Clone> Index<V> {
    /// Puts `value` at `key`, in place of the one there, if there is one.
    pub fn insert(&mut self, key: Key, value: V) {
        let root = Arc::make_mut(&mut self.root);
        let (added, second) = root.insert(key, value);
        self.len += usize::from(added);
        if let Some(second) = second {
            let first = std::mem::replace(root, Node::Inner(Vec::with_capacity(2)));
            let Node::Inner(children) = root else { unreachable!() };
            children.extend([first, second].map(|node| (node.first().clone(), Arc::new(node))));
        }
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<V> {
        let removed = Arc::make_mut(&mut self.root).remove(key)?;
        self.len -= 1;
        loop {
            let root = match &*self.root {
                Node::Inner(children) if children.is_empty() => Arc::new(Node::Leaf(Vec::new())),
                Node::Inner(children) if children.len() == 1 => children[0].1.clone(),
                _ => return Some(removed),
            };
            self.root = root;
        }
    }

    /// Copies the nodes of the path to `key` that a version holds. The value at `key` then
    /// has an owner here and one in each leaf of a version that it was copied from, so
    /// that a count of its owners tells whether a version holds it.
    pub fn own(&mut self, key: &[u8]) {
        let mut node = Arc::make_mut(&mut self.root);
        while let Node::Inner(children) = node {
            let at = upto(children, key).saturating_sub(1);
            node = Arc::make_mut(&mut children[at].1);
        }
    }
}

/// How many of `entries` have keys at or before `key`.
fn upto<T>(entries: &[(Key, T)], key: &[u8]) -> usize {
    match entries.last() {
        Some((last, _)) if **last <= *key => entries.len(),
        _ => entries.partition_point(|(first, _)| **first <= *key),
    }
}

/// The entries that `entries`, which has just taken one at `at`, holds past `WIDTH`. Half of
/// them go, or after one at the end that one alone, so that appends leave full nodes.
fn split<T>(entries: &mut Vec<T>, at: usize) -> Option<Vec<T>> {
    if entries.len() <= WIDTH {
        return None;
    }
    let cut = if at + 1 == entries.len() { at } else { entries.len() / 2 };
    Some(entries.split_off(cut))
}

impl<V> Node<V> {
    fn len(&self) -> usize {
        match self {
            Node::Leaf(entries) => entries.len(),
            Node::Inner(children) => children.len(),
        }
    }

    fn first(&self) -> &Key {
        match self {
            Node::Leaf(entries) => &entries[0].0,
            Node::Inner(children) => &children[0].0,
        }
    }
}

impl<V: Clone> Node<V> {
    /// Whether `key` is new, and the node to place after this one if it had to split.
    fn insert(&mut self, key: Key, value: V) -> (bool, Option<Node<V>>) {
        match self {
            Node::Leaf(entries) => {
                let at = upto(entries, &key);
                if at > 0 && entries[at - 1].0 == key {
                    entries[at - 1].1 = value;
                    return (false, None);
                }
                entries.insert(at, (key, value));
                (true, split(entries, at).map(Node::Leaf))
            }
            Node::Inner(children) => {
                let at = upto(children, &key).saturating_sub(1);
                let (first, child) = &mut children[at];
                let child = Arc::make_mut(child);
                let (added, second) = child.insert(key, value);
                if child.first() != first {
                    *first = child.first().clone();
                }
                let second = second.and_then(|second| {
                    children.insert(at + 1, (second.first().clone(), Arc::new(second)));
                    split(children, at + 1).map(Node::Inner)
                });
                (added, second)
            }
        }
    }

    fn remove(&mut self, key: &[u8]) -> Option<V> {
        match self {
            Node::Leaf(entries) => {
                let at = upto(entries, key).checked_sub(1)?;
                (*entries[at].0 == *key).then(|| entries.remove(at).1)
            }
            Node::Inner(children) => {
                let at = upto(children, key).checked_sub(1)?;
                let (first, child) = &mut children[at];
                let child = Arc::make_mut(child);
                let removed = child.remove(key)?;
                if child.len() == 0 {
                    children.remove(at);
                    return Some(removed);
                }
                if child.first() != first {
                    *first = child.first().clone();
                }
                if child.len() < WIDTH / 4 {
                    Self::merge(children, at);
                }
                Some(removed)
            }
        }
    }

    /// Joins the child at `at` with the one after it, or before it if it is the last, if
    /// the two leave room in one node.
    fn merge(children: &mut Vec<(Key, Arc<Node<V>>)>, at: usize) {
        let left = if at + 1 < children.len() {
            at
        } else {
            at.saturating_sub(1)
        };
        let Some((_, right)) = children.get(left + 1) else {
            return;
        };
        if children[left].1.len() + right.len() > WIDTH * 3 / 4 {
            return;
        }
        let (_, right) = children.remove(left + 1);
        match (Arc::make_mut(&mut children[left].1), Arc::unwrap_or_clone(right)) {
            (Node::Leaf(entries), Node::Leaf(more)) => entries.extend(more),
            (Node::Inner(entries), Node::Inner(more)) => entries.extend(more),
            _ => unreachable!("the leaves of an index are all as deep"),
        }
    }
}

pub struct Iter<'a, V> {
    /// The nodes down to the next entry, each with the place of the next entry to take.
    path: Vec<(&'a Node<V>, usize)>,
}

impl<'a, V> Iterator for Iter<'a, V> {
    type Item = (&'a Key, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (node, at) = self.path.last_mut()?;
            let next = *at;
            *at += 1;
            match *node {
                Node::Leaf(entries) => {
                    if let Some((key, value)) = entries.get(next) {
                        return Some((key, value));
                    }
                    self.path.pop();
                }
                Node::Inner(children) => match children.get(next) {
                    Some((_, child)) => self.path.push((child, 0)),
                    None => {
                        self.path.pop();
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::ops::Bound;

    use super::*;

    type Model = BTreeMap<Vec<u8>, Arc<u64>>;

    fn key(number: u64) -> Key {
        number.to_be_bytes().into()
    }

    /// Fails unless the nodes are as their doc comments say. Gives the depth.
    fn check(node: &Node<Arc<u64>>, root: bool) -> usize {
        assert!(node.len() <= WIDTH && (root || node.len() > 0));
        let Node::Inner(children) = node else { return 1 };
        let depths: HashSet<_> = children
            .iter()
            .map(|(first, child)| {
                assert_eq!(first, child.first());
                check(child, false)
            })
            .collect();
        assert_eq!(depths.len(), 1);
        depths.into_iter().next().unwrap() + 1
    }

    fn same(index: &Index<Arc<u64>>, model: &Model) {
        check(&index.root, true);
        assert_eq!(index.len(), model.len());
        assert!(index
            .iter()
            .map(|(key, value)| (&**key, value))
            .eq(model.iter().map(|(key, value)| (&**key, value))));
    }

    fn nodes(node: &Arc<Node<Arc<u64>>>, found: &mut HashSet<*const Node<Arc<u64>>>) {
        found.insert(Arc::as_ptr(node));
        if let Node::Inner(children) = &**node {
            children.iter().for_each(|(_, child)| nodes(child, found));
        }
    }

    #[test]
    fn index_is_an_ordered_map_whose_versions_do_not_change() {
        let mut seed = 7u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let (mut index, mut model) = (Index::default(), Model::new());
        let mut versions: Vec<(Index<Arc<u64>>, Model)> = Vec::new();
        for step in 0..60_000u64 {
            // It grows, then shrinks to nothing, and grows again.
            let shrinks = (step / 20_000) == 1;
            let at = key(random(6000));
            if random(10) < if shrinks { 9 } else { 2 } {
                let found = model.range(at.to_vec()..).next().map(|(key, _)| key.clone());
                let at = found.unwrap_or(at.to_vec());
                assert_eq!(index.remove(&at), model.remove(&at));
            } else {
                let value = Arc::new(step);
                index.insert(at.clone(), value.clone());
                model.insert(at.to_vec(), value);
            }
            let at = key(random(6000));
            let floor = model.range::<[u8], _>((Bound::Unbounded, Bound::Included(&*at)));
            let floor = floor.map(|(key, value)| (&**key, value)).next_back();
            assert_eq!(index.floor(&at).map(|(key, value)| (&**key, value)), floor);
            let after = model.range::<[u8], _>((Bound::Excluded(&*at), Bound::Unbounded)).next();
            let found = index.after(&at).map(|(key, value)| (&**key, value));
            assert_eq!(found, after.map(|(key, value)| (&**key, value)));
            if step % 500 == 0 {
                same(&index, &model);
                assert_eq!(index.first().map(|(_, value)| value), model.values().next());
                assert_eq!(index.last().map(|(_, value)| value), model.values().next_back());
                let start = floor.map_or(Bound::Unbounded, |(key, _)| Bound::Included(key));
                let rest = model.range::<[u8], _>((start, Bound::Unbounded));
                assert!(index.from(&at).map(|(_, value)| value).eq(rest.map(|(_, value)| value)));
                if versions.len() == 5 {
                    let (index, model) = versions.remove(random(5) as usize);
                    same(&index, &model);
                }
                versions.push((index.clone(), model.clone()));
            }
        }
        versions.iter().for_each(|(index, model)| same(index, model));
    }

    #[test]
    fn a_change_copies_only_its_path() {
        let mut index: Index<Arc<u64>> = (0..6400).map(|at| (key(at * 2), Arc::new(at))).collect();
        let version = index.clone();
        index.own(&key(5000));
        // The value is now held by both, and one in another leaf by the leaf they share.
        assert_eq!(Arc::strong_count(index.floor(&key(5000)).unwrap().1), 2);
        assert_eq!(Arc::strong_count(index.floor(&key(9000)).unwrap().1), 1);
        let mut before = HashSet::new();
        nodes(&version.root, &mut before);
        assert_eq!(before.len(), 208);
        let copied = |index: &Index<Arc<u64>>| {
            let mut after = HashSet::new();
            nodes(&index.root, &mut after);
            after.difference(&before).count()
        };
        assert_eq!(copied(&index), 3);
        index.insert(key(5000), Arc::new(0));
        assert_eq!(copied(&index), 3);
        // The leaf and the node above it are full, so each splits.
        index.insert(key(5001), Arc::new(0));
        assert_eq!(copied(&index), 5);
        drop(version);
        index.own(&key(5000));
        assert_eq!(Arc::strong_count(index.floor(&key(5000)).unwrap().1), 1);
    }
}

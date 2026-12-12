//! Select the same descendants from a live index or recovered delegations.
//! Only the roots depend on the originating run. A grandchild is included
//! even when it was spawned by a different run of the child.
use crate::runtime_services::Delegation;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Tree<'a> {
    children: BTreeMap<&'a str, Vec<&'a str>>,
    by_run: BTreeMap<&'a str, BTreeSet<String>>,
}

impl<'a> Tree<'a> {
    pub(super) fn new(children: &'a [Delegation]) -> Self {
        Self::from_edges(children.iter().map(|child| {
            (
                child.parent_session.as_str(),
                child.session_id.as_str(),
                child.parent_run.as_deref(),
            )
        }))
    }

    fn from_edges(edges: impl Iterator<Item = (&'a str, &'a str, Option<&'a str>)>) -> Self {
        let mut tree = Self {
            children: BTreeMap::new(),
            by_run: BTreeMap::new(),
        };
        for (parent, child, run) in edges {
            tree.children.entry(parent).or_default().push(child);
            if let Some(run) = run {
                tree.by_run.entry(run).or_default().insert(child.to_owned());
            }
        }
        tree
    }

    pub(super) fn spawned_by(&self, run: &str) -> BTreeSet<String> {
        self.by_run.get(run).cloned().unwrap_or_default()
    }

    pub(super) fn expand(&self, mut roots: BTreeSet<String>) -> BTreeSet<String> {
        let mut work: Vec<_> = roots.iter().cloned().collect();
        while let Some(parent) = work.pop() {
            if let Some(children) = self.children.get(parent.as_str()) {
                for &child in children {
                    if roots.insert(child.to_owned()) {
                        work.push(child.to_owned())
                    }
                }
            }
        }
        roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_three_node_graphs_agree_with_fixed_point() {
        let ids = ["a", "b", "c"];
        for mask in 0..512 {
            let edges: Vec<_> = (0..9)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| (ids[i / 3], ids[i % 3], None))
                .collect();
            let tree = Tree::from_edges(edges.iter().rev().chain(&edges).copied());
            for roots in 0..8 {
                let seeds: BTreeSet<_> = (0..3)
                    .filter(|i| roots & (1 << i) != 0)
                    .map(|i| ids[i].to_owned())
                    .collect();
                let mut expected = seeds.clone();
                for _ in 0..3 {
                    for &(p, c, _) in &edges {
                        if expected.contains(p) {
                            expected.insert(c.to_owned());
                        }
                    }
                }
                assert_eq!(tree.expand(seeds), expected);
            }
        }
    }

    #[test]
    fn only_direct_children_are_selected_by_run() {
        let t = Tree::from_edges(
            [
                ("p", "a", Some("first")),
                ("p", "b", Some("second")),
                ("a", "c", None),
            ]
            .into_iter(),
        );
        assert_eq!(
            t.expand(t.spawned_by("first")),
            BTreeSet::from(["a".into(), "c".into()])
        );
        assert!(t.spawned_by("missing").is_empty());
    }
}

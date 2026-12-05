//! The tree every connection walks: one node per directory and file,
//! actors at the root under their names and aliases, host mounts a private
//! connection cannot reach, and the reads a node answers on its own.

use std::collections::BTreeSet;

use rs9p::{Dir, QId, Stat, Time};

use super::*;

pub(super) struct Node {
    pub(super) parent: usize,
    pub(super) actor: Option<usize>,
    pub(super) qid_path: u64,
    pub(super) attached: bool,
    pub(super) refs: usize,
    pub(super) content: Content,
}

pub(crate) struct Tree {
    pub(super) nodes: Vec<Option<Node>>,
    free: Vec<usize>,
    next_qid_path: u64,
    /// Root entries the host mounts for trusted clients; a private
    /// connection cannot walk to them, and cannot list the root at all.
    pub(super) host_mounts: BTreeSet<usize>,
    /// Other names actors go by at the root: a lease's token, for instance,
    /// which is a client's credential the way the actor's own name is.
    aliases: BTreeSet<String>,
}

/// The longest line a control file accepts.
pub(super) const MAX_LINE: usize = 8 << 20;

impl Tree {
    pub(crate) fn new() -> Self {
        Self {
            nodes: vec![Some(Node {
                parent: 0,
                actor: None,
                qid_path: 1,
                attached: true,
                refs: 0,
                content: Content::Directory(BTreeMap::new()),
            })],
            free: Vec::new(),
            next_qid_path: 2,
            host_mounts: BTreeSet::new(),
            aliases: BTreeSet::new(),
        }
    }

    #[inline]
    pub(super) fn node(&self, id: usize) -> &Node {
        self.nodes[id].as_ref().expect("referenced 9P node is live")
    }

    #[inline]
    pub(super) fn node_mut(&mut self, id: usize) -> &mut Node {
        self.nodes[id].as_mut().expect("referenced 9P node is live")
    }

    pub(super) fn retain(&mut self, id: usize) {
        self.node_mut(id).refs += 1;
    }

    pub(super) fn release(&mut self, mut id: usize) {
        let Some(node) = self.nodes.get_mut(id).and_then(Option::as_mut) else {
            return;
        };
        debug_assert!(node.refs > 0);
        node.refs -= 1;
        if node.refs > 0 {
            return;
        }
        // When the last handle on a dynamic directory closes, prune any
        // unreferenced entries left behind by prior readdir calls.
        if matches!(
            node.content,
            Content::Listing { .. } | Content::MutableListing { .. }
        ) {
            self.prune_unreferenced_children(id);
        }
        loop {
            if id == 0 {
                break;
            }
            let Some(node) = self.nodes.get(id).and_then(Option::as_ref) else {
                break;
            };
            if node.refs > 0 {
                break;
            }
            if !node.attached {
                if has_children(&node.content) {
                    let children = take_children(&mut self.node_mut(id).content);
                    for child in children {
                        self.detach_subtree(child);
                    }
                }
                self.reclaim_slot(id);
                break;
            }
            if has_children(&node.content) {
                break;
            }
            let parent = node.parent;
            let parent_is_dynamic = matches!(
                self.nodes
                    .get(parent)
                    .and_then(Option::as_ref)
                    .map(|n| &n.content),
                Some(Content::Listing { .. } | Content::MutableListing { .. })
            );
            if !parent_is_dynamic {
                break;
            }
            if let Some(parent_node) = self.nodes.get_mut(parent).and_then(Option::as_mut) {
                match &mut parent_node.content {
                    Content::Listing { children, .. }
                    | Content::MutableListing { children, .. } => {
                        children.retain(|_name, child| *child != id);
                    }
                    _ => {}
                }
            }
            self.reclaim_slot(id);
            id = parent;
        }
    }

    fn prune_unreferenced_children(&mut self, dir_id: usize) {
        let child_ids: Vec<(String, usize)> = match &self.node(dir_id).content {
            Content::Listing { children, .. } | Content::MutableListing { children, .. } => {
                children
                    .iter()
                    .map(|(name, child)| (name.clone(), *child))
                    .collect()
            }
            _ => return,
        };
        let mut removed = Vec::new();
        for (name, child) in child_ids {
            let is_dynamic_dir = matches!(
                self.nodes
                    .get(child)
                    .and_then(Option::as_ref)
                    .map(|n| &n.content),
                Some(Content::Listing { .. } | Content::MutableListing { .. })
            );
            if is_dynamic_dir {
                self.prune_unreferenced_children(child);
            }
            let reclaimable = self
                .nodes
                .get(child)
                .and_then(Option::as_ref)
                .is_some_and(|node| node.refs == 0 && !has_children(&node.content));
            if reclaimable {
                removed.push((name, child));
            }
        }
        if removed.is_empty() {
            return;
        }
        if let Some(parent_node) = self.nodes.get_mut(dir_id).and_then(Option::as_mut) {
            match &mut parent_node.content {
                Content::Listing { children, .. } | Content::MutableListing { children, .. } => {
                    for (name, child) in &removed {
                        if children.get(name) == Some(child) {
                            children.remove(name);
                        }
                    }
                }
                _ => {}
            }
        }
        for (_name, child) in removed {
            self.reclaim_slot(child);
        }
    }

    fn alloc_node(&mut self, parent: usize, actor: Option<usize>, content: Content) -> usize {
        let qid_path = self.next_qid_path;
        self.next_qid_path = self
            .next_qid_path
            .checked_add(1)
            .expect("9P qid path exhausted");
        let node = Node {
            parent,
            actor,
            qid_path,
            attached: true,
            refs: 0,
            content,
        };
        if let Some(slot) = self.free.pop() {
            debug_assert!(self.nodes[slot].is_none());
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        }
    }

    fn reclaim_slot(&mut self, id: usize) {
        debug_assert_ne!(id, 0);
        self.host_mounts.remove(&id);
        self.nodes[id] = None;
        self.free.push(id);
    }

    pub(super) fn detach_subtree(&mut self, id: usize) {
        if id == 0 {
            return;
        }
        let Some(node) = self.nodes.get_mut(id).and_then(Option::as_mut) else {
            return;
        };
        node.attached = false;
        // Self-parent detached nodes so live descendants never hold a dangling
        // slot index into a reclaimed (or cross-actor reused) parent slot.
        node.parent = id;
        let child_ids = take_children(&mut node.content);
        let refs = node.refs;
        self.host_mounts.remove(&id);
        for child in child_ids {
            self.detach_subtree(child);
        }
        if refs == 0 {
            self.reclaim_slot(id);
        }
    }

    #[cfg(test)]
    pub(super) fn live_node_count(&self) -> usize {
        self.nodes.iter().filter(|slot| slot.is_some()).count()
    }

    #[cfg(test)]
    pub(super) fn slot_capacity(&self) -> usize {
        self.nodes.len()
    }

    /// Gives `actor` a second name at the root.
    pub(crate) fn link_actor(&mut self, alias: &str, actor: &str) -> io::Result<()> {
        valid_actor_name(alias)?;
        let node = self
            .walk(0, actor)
            .map_err(|_absent| io::Error::new(io::ErrorKind::NotFound, "no such actor"))?;
        let Content::Directory(children) = &mut self.node_mut(0).content else {
            unreachable!()
        };
        if children.contains_key(alias) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        children.insert(alias.to_owned(), node);
        self.aliases.insert(alias.to_owned());
        Ok(())
    }

    /// Takes an actor's second name away; its own name stays.
    pub(crate) fn unlink_actor(&mut self, alias: &str) {
        if !self.aliases.remove(alias) {
            return;
        }
        if let Content::Directory(children) = &mut self.node_mut(0).content {
            children.remove(alias);
        }
    }

    /// Mounts an entry at the root, replacing one of the same name, for
    /// clients attached through a named socket.
    pub(crate) fn mount_root(&mut self, name: &str, entry: Entry) -> io::Result<()> {
        valid_mount_name(name)?;
        let node = match self.walk(0, name) {
            Ok(node) if self.host_mounts.contains(&node) => {
                self.refresh(node, content_of(entry));
                node
            }
            Ok(_actor) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(_absent) => self.insert(0, name, content_of(entry)),
        };
        self.host_mounts.insert(node);
        Ok(())
    }

    pub(crate) fn add_actor(&mut self, actor: &str, help: &str) -> io::Result<()> {
        valid_actor_name(actor)?;
        let Content::Directory(children) = &self.node(0).content else {
            unreachable!()
        };
        if children.contains_key(actor) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let actor_node = self.insert(0, actor, Content::Directory(BTreeMap::new()));
        self.node_mut(actor_node).actor = Some(actor_node);
        self.insert(
            actor_node,
            "help",
            Content::File(Arc::from(help.as_bytes())),
        );
        self.insert(
            actor_node,
            "self",
            Content::File(Arc::from(format!("{actor}\n").into_bytes())),
        );
        let skills = self.insert(actor_node, "skills", Content::Directory(BTreeMap::new()));
        self.insert(
            skills,
            "help",
            Content::File(Arc::from(
                b"No skills are mounted in this initial backend.\n".as_slice(),
            )),
        );
        let tools = self.insert(actor_node, "tools", Content::Directory(BTreeMap::new()));
        self.insert(
            tools,
            "help",
            Content::File(Arc::from(
                b"No tool services are mounted in this initial backend. Use Bash to work with /workspace.\n"
                    .as_slice(),
            )),
        );
        Ok(())
    }

    pub(crate) fn mount(&mut self, actor: &str, name: &str, entry: Entry) -> io::Result<()> {
        valid_mount_name(name)?;
        let actor = self
            .walk(0, actor)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if self.walk(actor, name).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.insert(actor, name, content_of(entry));
        Ok(())
    }

    /// Mounts an entry at `/ACTOR/NAME`, replacing any existing entry of the
    /// same name while keeping its node identity inside the actor.
    pub(crate) fn mount_replace(
        &mut self,
        actor: &str,
        name: &str,
        entry: Entry,
    ) -> io::Result<()> {
        valid_mount_name(name)?;
        let actor = self
            .walk(0, actor)
            .map_err(|error| io::Error::other(error.to_string()))?;
        match self.walk(actor, name) {
            Ok(existing) => {
                self.refresh(existing, content_of(entry));
            }
            Err(_absent) => {
                self.insert(actor, name, content_of(entry));
            }
        }
        Ok(())
    }

    /// Removes a top-level mounted entry at `/ACTOR/NAME` if present.
    pub(crate) fn unmount(&mut self, actor: &str, name: &str) -> io::Result<bool> {
        valid_mount_name(name)?;
        let actor = self
            .walk(0, actor)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let removed = match &mut self.node_mut(actor).content {
            Content::Directory(children) => children.remove(name),
            _ => return Ok(false),
        };
        if let Some(child) = removed {
            self.detach_subtree(child);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(super) fn insert(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let actor = self.node(parent).actor;
        let id = self.alloc_node(parent, actor, content);
        let replaced = match &mut self.node_mut(parent).content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => children.insert(name.to_owned(), id),
            _not_a_directory => unreachable!(),
        };
        if let Some(old) = replaced {
            self.detach_subtree(old);
        }
        id
    }

    pub(super) fn upsert_child(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let existing = match &self.node(parent).content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => children.get(name).copied(),
            _not_a_directory => None,
        };
        match existing {
            Some(child) => {
                self.refresh(child, content);
                child
            }
            None => self.insert(parent, name, content),
        }
    }

    pub(super) fn upsert_mutable_child(
        &mut self,
        parent: usize,
        name: &str,
        content: Content,
    ) -> rs9p::Result<usize> {
        let node = self.node(parent);
        if !node.attached {
            return Err(Error::No(rs9p::errno::ENOENT));
        }
        if !matches!(node.content, Content::MutableListing { .. }) {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        }
        Ok(self.upsert_child(parent, name, content))
    }

    pub(super) fn remove_child(&mut self, parent: usize, name: &str) {
        if !self.node(parent).attached {
            return;
        }
        let removed = match &mut self.node_mut(parent).content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => children.remove(name),
            _ => None,
        };
        if let Some(child) = removed {
            self.detach_subtree(child);
        }
    }

    /// Applies one dynamic `lookup(name)` result that ran outside the tree lock.
    pub(super) fn apply_lookup(
        &mut self,
        node: usize,
        name: &str,
        entry: Option<Entry>,
    ) -> rs9p::Result<usize> {
        let dir_node = self.node(node);
        if !dir_node.attached {
            return Err(Error::No(rs9p::errno::ENOENT));
        }
        let known = match &dir_node.content {
            Content::Listing { children, .. } | Content::MutableListing { children, .. } => {
                children.get(name).copied()
            }
            _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
        };
        match (entry, known) {
            (Some(entry), Some(child)) => {
                self.refresh(child, content_of(entry));
                Ok(child)
            }
            (Some(entry), None) => Ok(self.insert(node, name, content_of(entry))),
            (None, Some(_child)) => {
                self.remove_child(node, name);
                Err(Error::No(rs9p::errno::ENOENT))
            }
            (None, None) => Err(Error::No(rs9p::errno::ENOENT)),
        }
    }

    /// Replaces a materialized child's content with what the listing names
    /// now, keeping the node and its identity, and a listing's known children.
    fn refresh(&mut self, node: usize, content: Content) {
        let mut stale_children = Vec::new();
        let next = match (content, &mut self.node_mut(node).content) {
            (
                Content::Listing { listing, .. },
                Content::Listing {
                    children: known, ..
                },
            ) => Content::Listing {
                listing,
                children: std::mem::take(known),
            },
            (
                Content::MutableListing { dir, .. },
                Content::MutableListing {
                    children: known, ..
                },
            ) => Content::MutableListing {
                dir,
                children: std::mem::take(known),
            },
            (content, previous) => {
                stale_children = take_children(previous);
                content
            }
        };
        self.node_mut(node).content = next;
        for child in stale_children {
            self.detach_subtree(child);
        }
    }

    /// Applies fresh dynamic `entries()` results that ran outside the tree lock,
    /// upserting present entries and detaching entries that disappeared.
    pub(super) fn apply_listing_entries(
        &mut self,
        node: usize,
        entries: Vec<(String, Entry)>,
    ) -> rs9p::Result<Vec<(String, usize)>> {
        let dir_node = self.node(node);
        if !dir_node.attached {
            return Err(Error::No(rs9p::errno::ENOENT));
        }
        if !matches!(
            dir_node.content,
            Content::Listing { .. } | Content::MutableListing { .. }
        ) {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        }
        let present: BTreeSet<String> = entries.iter().map(|(name, _)| name.clone()).collect();
        let stale: Vec<String> = match &self.node(node).content {
            Content::Listing { children, .. } | Content::MutableListing { children, .. } => {
                children
                    .keys()
                    .filter(|name| !present.contains(*name))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        };
        for name in stale {
            self.remove_child(node, &name);
        }
        let mut result = Vec::with_capacity(entries.len());
        for (name, entry) in entries {
            let child = self.upsert_child(node, &name, content_of(entry));
            result.push((name, child));
        }
        Ok(result)
    }

    pub(super) fn walk(&self, node: usize, name: &str) -> rs9p::Result<usize> {
        let Node {
            parent,
            actor,
            attached,
            content,
            ..
        } = self.node(node);
        let children = match content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => children,
            _not_a_directory => return Err(Error::No(rs9p::errno::ENOTDIR)),
        };
        if name == "." {
            return Ok(node);
        }
        if name == ".." {
            if !*attached {
                return Err(Error::No(rs9p::errno::ENOENT));
            }
            return Ok(if *actor == Some(node) { node } else { *parent });
        }
        if !*attached {
            return Err(Error::No(rs9p::errno::ENOENT));
        }
        children
            .get(name)
            .copied()
            .ok_or(Error::No(rs9p::errno::ENOENT))
    }

    /// The name `node` has in its parent; the root is `/`.
    pub(super) fn name_of(&self, node: usize) -> String {
        if node == 0 {
            return "/".to_owned();
        }
        let parent = self.node(node).parent;
        let Some(parent_node) = self.nodes.get(parent).and_then(Option::as_ref) else {
            return String::new();
        };
        match &parent_node.content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => children
                .iter()
                .find(|(_name, child)| **child == node)
                .map(|(name, _child)| name.clone())
                .unwrap_or_default(),
            _not_a_directory => String::new(),
        }
    }

    pub(super) fn qid(&self, id: usize) -> QId {
        let node = self.node(id);
        let typ = match &node.content {
            Content::Directory(_) | Content::Listing { .. } | Content::MutableListing { .. } => {
                QIdType::DIR
            }
            Content::File(_)
            | Content::View(_)
            | Content::MutableFile(_)
            | Content::Executable(_)
            | Content::Stream(_)
            | Content::Writable(_) => QIdType::FILE,
        };
        QId {
            typ,
            version: 0,
            path: node.qid_path,
        }
    }

    /// Returns an in-memory [`Stat`] immediately, or returns the [`MutableFile`]
    /// handle so the caller can read its mode and size outside the tree lock.
    pub(super) fn stat_plan(&self, id: usize) -> StatPlan {
        match &self.node(id).content {
            Content::Directory(_) | Content::Listing { .. } => {
                StatPlan::Ready(make_stat(0o040555, 2, 0))
            }
            Content::MutableListing { .. } => StatPlan::Ready(make_stat(0o040755, 2, 0)),
            Content::File(bytes) => StatPlan::Ready(make_stat(0o100444, 1, bytes.len() as u64)),
            Content::Executable(bytes) => {
                StatPlan::Ready(make_stat(0o100555, 1, bytes.len() as u64))
            }
            Content::MutableFile(file) => StatPlan::Mutable(Arc::clone(file)),
            Content::Writable(_) => StatPlan::Ready(make_stat(0o100666, 1, 0)),
            Content::View(_) | Content::Stream(_) => StatPlan::Ready(make_stat(0o100444, 1, 0)),
        }
    }

    #[cfg(test)]
    pub(super) fn stat(&self, id: usize) -> Stat {
        match self.stat_plan(id) {
            StatPlan::Ready(stat) => stat,
            StatPlan::Mutable(file) => mutable_stat(&*file),
        }
    }

    #[cfg(test)]
    pub(super) fn read(&self, id: usize, offset: u64, count: u32) -> rs9p::Result<Data> {
        let Content::File(bytes) = &self.node(id).content else {
            return Err(Error::No(rs9p::errno::EISDIR));
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let end = start.saturating_add(count as usize).min(bytes.len());
        Ok(Data(bytes[start..end].to_vec()))
    }
}

pub(super) enum StatPlan {
    Ready(Stat),
    Mutable(Arc<dyn MutableFile>),
}

pub(super) fn mutable_stat(file: &dyn MutableFile) -> Stat {
    make_stat(
        0o100000 | (file.mode() & 0o777),
        1,
        file.read().map(|bytes| bytes.len() as u64).unwrap_or(0),
    )
}

pub(super) fn make_stat(mode: u32, nlink: u64, size: u64) -> Stat {
    let epoch = Time { sec: 0, nsec: 0 };
    Stat {
        mode,
        uid: 0,
        gid: 0,
        nlink,
        rdev: 0,
        size,
        blksize: 4096,
        blocks: size.div_ceil(512),
        atime: epoch,
        mtime: epoch,
        ctime: epoch,
    }
}

/// Builds a plain 9P2000 [`Dir`] stat record from a precomputed [`QId`] and [`Stat`].
pub(super) fn make_dir(qid: QId, stat: &Stat, name: String) -> Dir {
    let mut mode = stat.mode & 0o777;
    if qid.typ == QIdType::DIR {
        mode |= Dir::DMDIR;
    }
    Dir {
        typ: 0,
        dev: 0,
        qid,
        mode,
        atime: 0,
        mtime: 0,
        length: stat.size,
        name,
        uid: "ansi".to_owned(),
        gid: "ansi".to_owned(),
        muid: "ansi".to_owned(),
    }
}

fn has_children(content: &Content) -> bool {
    match content {
        Content::Directory(c)
        | Content::Listing { children: c, .. }
        | Content::MutableListing { children: c, .. } => !c.is_empty(),
        _ => false,
    }
}

fn take_children(content: &mut Content) -> Vec<usize> {
    match content {
        Content::Directory(c)
        | Content::Listing { children: c, .. }
        | Content::MutableListing { children: c, .. } => std::mem::take(c).into_values().collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests;

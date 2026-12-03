//! The tree every connection walks: one node per directory and file,
//! actors at the root under their names and aliases, host mounts a private
//! connection cannot reach, and the reads a node answers on its own.

use std::collections::BTreeSet;

use rs9p::{Dir, QId, Stat, Time};

use super::*;

pub(super) struct Node {
    pub(super) parent: usize,
    pub(super) actor: Option<usize>,
    pub(super) content: Content,
}

pub(crate) struct Tree {
    pub(super) nodes: Vec<Node>,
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
            nodes: vec![Node {
                parent: 0,
                actor: None,
                content: Content::Directory(BTreeMap::new()),
            }],
            host_mounts: BTreeSet::new(),
            aliases: BTreeSet::new(),
        }
    }

    /// Gives `actor` a second name at the root.
    pub(crate) fn link_actor(&mut self, alias: &str, actor: &str) -> io::Result<()> {
        valid_actor_name(alias)?;
        let node = self
            .walk(0, actor)
            .map_err(|_absent| io::Error::new(io::ErrorKind::NotFound, "no such actor"))?;
        let Content::Directory(children) = &mut self.nodes[0].content else {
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
        if let Content::Directory(children) = &mut self.nodes[0].content {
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
        let Content::Directory(children) = &self.nodes[0].content else {
            unreachable!()
        };
        if children.contains_key(actor) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let actor_node = self.insert(0, actor, Content::Directory(BTreeMap::new()));
        self.nodes[actor_node].actor = Some(actor_node);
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

    pub(crate) fn add_service(
        &mut self,
        actor: &str,
        server: &str,
        tool: &str,
        service: Arc<dyn Service>,
    ) -> io::Result<()> {
        for name in [server, tool] {
            if name.is_empty()
                || name.len() > 128
                || name == "."
                || name == ".."
                || !name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid service name",
                ));
            }
        }
        let actor = self
            .walk(0, actor)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let tools = self
            .walk(actor, "tools")
            .map_err(|error| io::Error::other(error.to_string()))?;
        let group = match self.walk(tools, server) {
            Ok(group) => group,
            Err(_) => self.insert(tools, server, Content::Directory(BTreeMap::new())),
        };
        if self.walk(group, tool).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let node = self.insert(group, tool, Content::Directory(BTreeMap::new()));
        self.insert(node, "help", Content::Help(Arc::clone(&service)));
        self.insert(
            node,
            "input.schema.json",
            Content::Schema(Arc::clone(&service)),
        );
        self.insert(
            node,
            "call",
            Content::Call {
                service,
                parent: node,
                path: format!("/tools/{server}/{tool}"),
            },
        );
        let help = self
            .walk(tools, "help")
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.nodes[help].content = Content::File(Arc::from(
            b"Read each /tools/SERVER/TOOL/help to discover mounted services.\n".as_slice(),
        ));
        Ok(())
    }

    pub(super) fn add_invocation(
        &mut self,
        parent: usize,
        invocation: Arc<Invocation>,
    ) -> rs9p::Result<()> {
        let id = invocation.id();
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(Error::No(rs9p::errno::EINVAL));
        }
        if self.walk(parent, id).is_ok() {
            return Ok(());
        }
        let node = self.insert(parent, id, Content::Directory(BTreeMap::new()));
        self.insert(node, "input", Content::Input(Arc::clone(&invocation)));
        self.insert(node, "status", Content::Status(Arc::clone(&invocation)));
        self.insert(node, "result", Content::Result(Arc::clone(&invocation)));
        self.insert(node, "ctl", Content::Control(invocation));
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
        let Content::Directory(children) = &mut self.nodes[actor].content else {
            return Ok(false);
        };
        Ok(children.remove(name).is_some())
    }
    pub(super) fn insert(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            parent,
            actor: self.nodes[parent].actor,
            content,
        });
        match &mut self.nodes[parent].content {
            Content::Directory(children)
            | Content::Listing { children, .. }
            | Content::MutableListing { children, .. } => {
                children.insert(name.to_owned(), id);
            }
            _not_a_directory => unreachable!(),
        }
        id
    }

    pub(super) fn upsert_child(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let existing = match &self.nodes[parent].content {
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

    pub(super) fn remove_child(&mut self, parent: usize, name: &str) {
        if let Content::Directory(children)
        | Content::Listing { children, .. }
        | Content::MutableListing { children, .. } = &mut self.nodes[parent].content
        {
            children.remove(name);
        }
    }

    /// Walks one name, materializing a listing's child on the way.
    pub(super) fn walk_mut(&mut self, node: usize, name: &str) -> rs9p::Result<usize> {
        if name == "." || name == ".." {
            return self.walk(node, name);
        }
        let (entry, known) = match &self.nodes[node].content {
            Content::Listing { listing, children } => {
                let listing = Arc::clone(listing);
                let known = children.get(name).copied();
                let entry = listing
                    .lookup(name)
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?;
                (entry, known)
            }
            Content::MutableListing { dir, children } => {
                let dir = Arc::clone(dir);
                let known = children.get(name).copied();
                let entry = dir
                    .lookup(name)
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?;
                (entry, known)
            }
            _ => return self.walk(node, name),
        };
        match (entry, known) {
            (Some(entry), Some(child)) => {
                self.refresh(child, content_of(entry));
                Ok(child)
            }
            (Some(entry), None) => Ok(self.insert(node, name, content_of(entry))),
            (None, Some(child)) => {
                self.remove_child(node, name);
                let _stale = child;
                Err(Error::No(rs9p::errno::ENOENT))
            }
            (None, None) => Err(Error::No(rs9p::errno::ENOENT)),
        }
    }
    /// Replaces a materialized child's content with what the listing names
    /// now, keeping the node and its identity, and a listing's known children.
    fn refresh(&mut self, node: usize, content: Content) {
        let content = match (content, &self.nodes[node].content) {
            (
                Content::Listing { listing, .. },
                Content::Listing {
                    children: known, ..
                },
            ) => Content::Listing {
                listing,
                children: known.clone(),
            },
            (
                Content::MutableListing { dir, .. },
                Content::MutableListing {
                    children: known, ..
                },
            ) => Content::MutableListing {
                dir,
                children: known.clone(),
            },
            (content, _previous) => content,
        };
        self.nodes[node].content = content;
    }
    /// Every child of a listing, materialized, in listing order.
    pub(super) fn list(&mut self, node: usize) -> rs9p::Result<Vec<(String, usize)>> {
        let entries = match &self.nodes[node].content {
            Content::Listing { listing, .. } => {
                let listing = Arc::clone(listing);
                listing
                    .entries()
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?
            }
            Content::MutableListing { dir, .. } => {
                let dir = Arc::clone(dir);
                dir.entries()
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?
            }
            _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
        };
        let mut result = Vec::new();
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
            content,
        } = &self.nodes[node];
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
            return Ok(if *actor == Some(node) { node } else { *parent });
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
        let parent = self.nodes[node].parent;
        match &self.nodes[parent].content {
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

    /// The plain dialect's stat record for `node`, called `name`.
    pub(super) fn dir(&self, node: usize, name: String) -> Dir {
        let qid = self.qid(node);
        let stat = self.stat(node);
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

    pub(super) fn qid(&self, id: usize) -> QId {
        let typ = match &self.nodes[id].content {
            Content::Directory(_) | Content::Listing { .. } | Content::MutableListing { .. } => {
                QIdType::DIR
            }
            Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Call { .. }
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::Control(_)
            | Content::View(_)
            | Content::MutableFile(_)
            | Content::Executable(_)
            | Content::Stream(_)
            | Content::Writable(_) => QIdType::FILE,
        };
        QId {
            typ,
            version: 0,
            path: id as u64 + 1,
        }
    }

    pub(super) fn stat(&self, id: usize) -> Stat {
        let (mode, nlink, size) = match &self.nodes[id].content {
            Content::Directory(_) | Content::Listing { .. } => (0o040555, 2, 0),
            Content::MutableListing { .. } => (0o040755, 2, 0),
            Content::File(bytes) => (0o100444, 1, bytes.len() as u64),
            Content::Executable(bytes) => (0o100555, 1, bytes.len() as u64),
            Content::MutableFile(file) => (
                0o100000 | (file.mode() & 0o777),
                1,
                file.read().map(|bytes| bytes.len() as u64).unwrap_or(0),
            ),
            Content::Call { .. } | Content::Control(_) | Content::Writable(_) => (0o100666, 1, 0),
            Content::Input(call) => (0o100444, 1, call.input().len() as u64),
            Content::Help(_)
            | Content::Schema(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::Stream(_) => (0o100444, 1, 0),
        };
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

    #[cfg(test)]
    pub(super) fn read(&self, id: usize, offset: u64, count: u32) -> rs9p::Result<Data> {
        let Content::File(bytes) = &self.nodes[id].content else {
            return Err(Error::No(rs9p::errno::EISDIR));
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let end = start.saturating_add(count as usize).min(bytes.len());
        Ok(Data(bytes[start..end].to_vec()))
    }
}

#[cfg(test)]
mod tests;

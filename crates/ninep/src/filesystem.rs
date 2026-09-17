use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use crate::{Control, Entry, Invocation, Listing, Reader, Service, Stream, View};
use rs9p::{
    Data, Dir, DirEntry, DirEntryData, Error, FCall, GetAttrMask, QId, QIdType, Stat, Time,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Default)]
pub(crate) struct Handle {
    state: Mutex<HandleState>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct HandleState {
    node: usize,
    opened: Option<u32>,
    input: Vec<u8>,
    reply: Option<Vec<u8>>,
    read_base: Option<u64>,
    snapshot: Option<Arc<Vec<u8>>>,
    reader: Option<Arc<Mutex<Box<dyn Reader>>>>,
}

#[derive(Clone)]
pub(crate) struct ActorFilesystem {
    pub(crate) tree: Arc<Mutex<Tree>>,
    pub(crate) admissions: Arc<tokio::sync::Semaphore>,
    /// Set on a named socket's connections: what an attach name means.
    pub(crate) resolver: Option<crate::Resolver>,
}

#[derive(Clone)]
enum Content {
    Directory(BTreeMap<String, usize>),
    File(Vec<u8>),
    Help(Arc<dyn Service>),
    Schema(Arc<dyn Service>),
    Call {
        service: Arc<dyn Service>,
        parent: usize,
        path: String,
    },
    Input(Arc<Invocation>),
    Status(Arc<Invocation>),
    Result(Arc<Invocation>),
    Control(Arc<Invocation>),
    Listing {
        listing: Arc<dyn Listing>,
        children: BTreeMap<String, usize>,
    },
    View(Arc<dyn View>),
    Stream(Arc<dyn Stream>),
    Writable(Arc<dyn Control>),
}

fn content_of(entry: Entry) -> Content {
    match entry {
        Entry::Directory(listing) => Content::Listing {
            listing,
            children: BTreeMap::new(),
        },
        Entry::View(view) => Content::View(view),
        Entry::Stream(stream) => Content::Stream(stream),
        Entry::Control(control) => Content::Writable(control),
    }
}

struct Node {
    parent: usize,
    actor: Option<usize>,
    content: Content,
}

pub(crate) struct Tree {
    nodes: Vec<Node>,
    /// Root entries the host mounts for trusted clients; a private
    /// connection cannot walk to them, and cannot list the root at all.
    host_mounts: BTreeSet<usize>,
    /// Other names actors go by at the root: a lease's token, for instance,
    /// which is a client's credential the way the actor's own name is.
    aliases: BTreeSet<String>,
}

/// The longest line a control file accepts.
const MAX_LINE: usize = 8 << 20;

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
        self.insert(actor_node, "help", Content::File(help.as_bytes().to_vec()));
        self.insert(
            actor_node,
            "self",
            Content::File(format!("{actor}\n").into_bytes()),
        );
        let skills = self.insert(actor_node, "skills", Content::Directory(BTreeMap::new()));
        self.insert(
            skills,
            "help",
            Content::File(b"No skills are mounted in this initial backend.\n".to_vec()),
        );
        let tools = self.insert(actor_node, "tools", Content::Directory(BTreeMap::new()));
        self.insert(tools, "help", Content::File(b"No tool services are mounted in this initial backend. Use Bash to work with /workspace.\n".to_vec()));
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
        self.nodes[help].content = Content::File(
            b"Read each /tools/SERVER/TOOL/help to discover mounted services.\n".to_vec(),
        );
        Ok(())
    }

    fn add_invocation(&mut self, parent: usize, invocation: Arc<Invocation>) -> rs9p::Result<()> {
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
    fn insert(&mut self, parent: usize, name: &str, content: Content) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            parent,
            actor: self.nodes[parent].actor,
            content,
        });
        match &mut self.nodes[parent].content {
            Content::Directory(children) | Content::Listing { children, .. } => {
                children.insert(name.to_owned(), id);
            }
            _not_a_directory => unreachable!(),
        }
        id
    }
    /// Walks one name, materializing a listing's child on the way.
    fn walk_mut(&mut self, node: usize, name: &str) -> rs9p::Result<usize> {
        if name == "." || name == ".." {
            return self.walk(node, name);
        }
        let Content::Listing { listing, children } = &self.nodes[node].content else {
            return self.walk(node, name);
        };
        let listing = Arc::clone(listing);
        let known = children.get(name).copied();
        let entry = listing
            .lookup(name)
            .map_err(|_error| Error::No(rs9p::errno::EIO))?;
        match (entry, known) {
            (Some(entry), Some(child)) => {
                self.refresh(child, content_of(entry));
                Ok(child)
            }
            (Some(entry), None) => Ok(self.insert(node, name, content_of(entry))),
            (None, Some(child)) => {
                if let Content::Listing { children, .. } = &mut self.nodes[node].content {
                    children.remove(name);
                }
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
            (content, _previous) => content,
        };
        self.nodes[node].content = content;
    }
    /// Every child of a listing, materialized, in listing order.
    fn list(&mut self, node: usize) -> rs9p::Result<Vec<(String, usize)>> {
        let Content::Listing { listing, .. } = &self.nodes[node].content else {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        };
        let listing = Arc::clone(listing);
        let entries = listing
            .entries()
            .map_err(|_error| Error::No(rs9p::errno::EIO))?;
        let mut result = Vec::new();
        for (name, entry) in entries {
            let known = match &self.nodes[node].content {
                Content::Listing { children, .. } => children.get(&name).copied(),
                _not_a_listing => None,
            };
            let child = match known {
                Some(child) => {
                    self.refresh(child, content_of(entry));
                    child
                }
                None => self.insert(node, &name, content_of(entry)),
            };
            result.push((name, child));
        }
        Ok(result)
    }

    fn walk(&self, node: usize, name: &str) -> rs9p::Result<usize> {
        let Node {
            parent,
            actor,
            content,
        } = &self.nodes[node];
        let children = match content {
            Content::Directory(children) | Content::Listing { children, .. } => children,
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
    fn name_of(&self, node: usize) -> String {
        if node == 0 {
            return "/".to_owned();
        }
        let parent = self.nodes[node].parent;
        match &self.nodes[parent].content {
            Content::Directory(children) | Content::Listing { children, .. } => children
                .iter()
                .find(|(_name, child)| **child == node)
                .map(|(name, _child)| name.clone())
                .unwrap_or_default(),
            _not_a_directory => String::new(),
        }
    }

    /// The plain dialect's stat record for `node`, called `name`.
    fn dir(&self, node: usize, name: String) -> Dir {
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

    fn qid(&self, id: usize) -> QId {
        let typ = match &self.nodes[id].content {
            Content::Directory(_) | Content::Listing { .. } => QIdType::DIR,
            Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Call { .. }
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::Control(_)
            | Content::View(_)
            | Content::Stream(_)
            | Content::Writable(_) => QIdType::FILE,
        };
        QId {
            typ,
            version: 0,
            path: id as u64 + 1,
        }
    }

    fn stat(&self, id: usize) -> Stat {
        let (mode, nlink, size) = match &self.nodes[id].content {
            Content::Directory(_) | Content::Listing { .. } => (0o040555, 2, 0),
            Content::File(bytes) => (0o100444, 1, bytes.len() as u64),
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
    fn read(&self, id: usize, offset: u64, count: u32) -> rs9p::Result<Data> {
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

impl Handle {
    fn node(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node
    }
    fn set(&self, node: usize) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node = node;
    }
}

impl ActorFilesystem {
    pub(crate) async fn rattach(
        &self,
        fid: &Handle,
        _afid: Option<&Handle>,
        _uname: &str,
        aname: &str,
        _n_uname: u32,
    ) -> rs9p::Result<FCall> {
        if aname.is_empty() {
            fid.set(0);
            return Ok(FCall::RAttach {
                qid: self
                    .tree
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .qid(0),
            });
        }
        let Some(resolver) = &self.resolver else {
            return Err(Error::No(rs9p::errno::EACCES));
        };
        // The resolver may add the actor, which takes the tree lock, so it
        // runs before the lock is held here.
        let actor = resolver(aname).map_err(service_error)?;
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = tree.walk(0, &actor)?;
        fid.set(node);
        Ok(FCall::RAttach {
            qid: tree.qid(node),
        })
    }

    pub(crate) async fn rwalk(
        &self,
        fid: &Handle,
        newfid: &Handle,
        names: &[String],
    ) -> rs9p::Result<FCall> {
        let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let mut node = fid.node();
        let mut wqids = Vec::new();
        for name in names {
            let step = tree.walk_mut(node, name).and_then(|next| {
                // The host's root mounts are for trusted clients only.
                if self.resolver.is_none() && tree.host_mounts.contains(&next) {
                    return Err(Error::No(rs9p::errno::ENOENT));
                }
                Ok(next)
            });
            match step {
                Ok(next) => {
                    node = next;
                    wqids.push(tree.qid(node));
                }
                Err(error) if wqids.is_empty() => return Err(error),
                Err(_error) => break,
            }
        }
        newfid.set(node);
        Ok(FCall::RWalk { wqids })
    }

    pub(crate) async fn rlopen(&self, fid: &Handle, flags: u32) -> rs9p::Result<FCall> {
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes[fid.node()]
        .content
        .clone();
        let writable = match content {
            Content::Call { .. } | Content::Control(_) | Content::Writable(_) => true,
            Content::Directory(_)
            | Content::Listing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::Stream(_) => false,
        };
        if flags & 3 == 3 || flags & 0o2000 != 0 {
            return Err(Error::No(rs9p::errno::EINVAL));
        }
        if !writable && flags & (3 | 0o100 | 0o1000) != 0 {
            return Err(Error::No(rs9p::errno::EROFS));
        }
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.opened.is_some() {
            return Err(Error::No(rs9p::errno::EBADF));
        }
        if let Content::Stream(stream) = &content {
            let reader = stream.open().map_err(service_error)?;
            state.reader = Some(Arc::new(Mutex::new(reader)));
        }
        state.opened = Some(flags & 3);
        drop(state);
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.node();
        if flags & 0o200000 != 0 && tree.qid(node).typ != QIdType::DIR {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        }
        Ok(FCall::RlOpen {
            qid: tree.qid(node),
            iounit: 0,
        })
    }

    pub(crate) async fn rread(&self, fid: &Handle, offset: u64, count: u32) -> rs9p::Result<FCall> {
        if count == 0 {
            return Ok(FCall::RRead {
                data: Data(Vec::new()),
            });
        }
        let _operation = fid.operation.lock().await;
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes[fid.node()]
        .content
        .clone();
        let (opened, snapshot) = {
            let state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.opened, state.snapshot.clone())
        };
        if opened.is_none() || opened == Some(1) {
            return Err(Error::No(rs9p::errno::EBADF));
        }
        let bytes = match content {
            Content::Directory(_) | Content::Listing { .. } => {
                return Err(Error::No(rs9p::errno::EISDIR));
            }
            Content::File(bytes) => Arc::new(bytes),
            Content::View(view) => match snapshot {
                Some(bytes) => bytes,
                // The host computes the document, and may read a database
                // to do it; that never holds the protocol thread.
                None => Arc::new(
                    tokio::task::spawn_blocking(move || view.read())
                        .await
                        .map_err(|_error| Error::No(rs9p::errno::EIO))?
                        .map_err(service_error)?,
                ),
            },
            Content::Stream(_) => {
                let reader = fid
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .reader
                    .clone()
                    .ok_or(Error::No(rs9p::errno::EBADF))?;
                return follow(&reader, offset, count).await;
            }
            Content::Writable(_) => {
                let state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(reply) = &state.reply else {
                    return Ok(FCall::RRead {
                        data: Data(Vec::new()),
                    });
                };
                return Ok(FCall::RRead {
                    data: slice(reply, offset, count),
                });
            }
            Content::Help(service) => {
                snapshot.unwrap_or_else(|| Arc::new(service.help().into_bytes()))
            }
            Content::Schema(service) => {
                snapshot.unwrap_or_else(|| Arc::new(format!("{}\n", service.schema()).into_bytes()))
            }
            Content::Input(call) => Arc::new(call.input()),
            Content::Status(call) => snapshot.unwrap_or_else(|| Arc::new(call.status())),
            Content::Result(call) => match snapshot {
                Some(bytes) => bytes,
                None => call
                    .result()
                    .await
                    .map_err(|_| Error::No(rs9p::errno::EIO))?,
            },
            Content::Control(_) => Arc::new(b"cancel\n".to_vec()),
            Content::Call { service, .. } => {
                if opened == Some(0) {
                    return Ok(FCall::RRead {
                        data: slice(service.help().as_bytes(), offset, count),
                    });
                }
                let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.reply.is_none() {
                    return Err(Error::No(rs9p::errno::EAGAIN));
                }
                let base = *state.read_base.get_or_insert(offset);
                let Some(reply) = &state.reply else {
                    return Err(Error::No(rs9p::errno::EAGAIN));
                };
                return Ok(FCall::RRead {
                    data: slice(reply, offset.saturating_sub(base), count),
                });
            }
        };
        fid.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot = Some(Arc::clone(&bytes));
        Ok(FCall::RRead {
            data: slice(&bytes, offset, count),
        })
    }

    pub(crate) async fn rsetattr(
        &self,
        fid: &Handle,
        valid: rs9p::SetAttrMask,
        stat: rs9p::SetAttr,
    ) -> rs9p::Result<FCall> {
        let allowed = rs9p::SetAttrMask::SIZE | rs9p::SetAttrMask::MTIME | rs9p::SetAttrMask::CTIME;
        if !valid.contains(rs9p::SetAttrMask::SIZE)
            || !(valid - allowed).is_empty()
            || stat.size != 0
        {
            return Err(Error::No(rs9p::errno::EROFS));
        }
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        match &tree.nodes[fid.node()].content {
            Content::Call { .. } | Content::Control(_) | Content::Writable(_) => {
                Ok(FCall::RSetAttr)
            }
            Content::Directory(_)
            | Content::Listing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::Stream(_) => Err(Error::No(rs9p::errno::EROFS)),
        }
    }

    pub(crate) async fn rwrite(&self, fid: Arc<Handle>, data: Data) -> rs9p::Result<FCall> {
        let operation = Arc::clone(&fid.operation).lock_owned().await;
        let permit = Arc::clone(&self.admissions)
            .acquire_owned()
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?;
        let filesystem = self.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            let _permit = permit;
            filesystem.write(&fid, &data)
        })
        .await
        .map_err(|_error| Error::No(rs9p::errno::EIO))?
    }

    fn write(&self, fid: &Handle, data: &Data) -> rs9p::Result<FCall> {
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes[fid.node()]
        .content
        .clone();
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.opened != Some(1) && state.opened != Some(2) {
            return Err(Error::No(rs9p::errno::EBADF));
        }
        if state.reply.is_some() {
            return Err(Error::No(rs9p::errno::EBUSY));
        }
        if state.input.len().saturating_add(data.0.len()) > MAX_LINE {
            return Err(Error::No(rs9p::errno::EFBIG));
        }
        state.input.extend_from_slice(&data.0);
        let Some(end) = state.input.iter().position(|byte| *byte == b'\n') else {
            return Ok(FCall::RWrite {
                count: data.0.len() as u32,
            });
        };
        if end + 1 != state.input.len() {
            state.input.clear();
            return Err(Error::No(rs9p::errno::EINVAL));
        }
        match content {
            Content::Call {
                service,
                parent,
                path,
            } => {
                let request: CallRequest = match serde_json::from_slice(&state.input) {
                    Ok(request) => request,
                    Err(_) => {
                        state.input.clear();
                        return Err(Error::No(rs9p::errno::EINVAL));
                    }
                };
                if request.id.is_empty() || request.id.len() > 128 {
                    state.input.clear();
                    return Err(Error::No(rs9p::errno::EINVAL));
                }
                state.input.clear();
                let invocation = service
                    .call(&request.id, request.input)
                    .map_err(service_error)?;
                let reply = format!("{path}/{}\n", invocation.id());
                self.tree
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .add_invocation(parent, invocation)?;
                state.reply = Some(reply.into_bytes());
            }
            Content::Control(invocation) => {
                if state.input != b"cancel\n" {
                    state.input.clear();
                    return Err(Error::No(rs9p::errno::EINVAL));
                }
                invocation.cancel();
                state.reply = Some(Vec::new());
            }
            Content::Writable(control) => {
                let line = std::mem::take(&mut state.input);
                match control.write(&line) {
                    Ok(reply) => state.reply = Some(reply),
                    Err(error) => {
                        // The wire carries only an errno; the reason is left
                        // where the client reads next.
                        state.reply = Some(format!("{error}\n").into_bytes());
                        return Err(service_error(error));
                    }
                }
            }
            Content::Directory(_)
            | Content::Listing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::Stream(_) => return Err(Error::No(rs9p::errno::EROFS)),
        }
        Ok(FCall::RWrite {
            count: data.0.len() as u32,
        })
    }

    pub(crate) async fn rgetattr(
        &self,
        fid: &Handle,
        requested: GetAttrMask,
    ) -> rs9p::Result<FCall> {
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.node();
        Ok(FCall::RGetAttr {
            valid: requested & GetAttrMask::BASIC,
            qid: tree.qid(node),
            stat: tree.stat(node),
        })
    }

    pub(crate) async fn rreaddir(
        &self,
        fid: &Handle,
        offset: u64,
        count: u32,
    ) -> rs9p::Result<FCall> {
        let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.node();
        // A private connection knows its own actor's name and nothing of
        // the others; listing the root would tell it.
        if node == 0 && self.resolver.is_none() {
            return Err(Error::No(rs9p::errno::EACCES));
        }
        let listed: Vec<(String, usize)> = match &tree.nodes[node].content {
            Content::Directory(children) => children
                .iter()
                .map(|(name, child)| (name.clone(), *child))
                .collect(),
            Content::Listing { .. } => tree.list(node)?,
            _not_a_directory => return Err(Error::No(rs9p::errno::ENOTDIR)),
        };
        let mut entries = vec![
            (".".to_owned(), node),
            ("..".to_owned(), tree.nodes[node].parent),
        ];
        entries.extend(listed);
        let mut data = DirEntryData::new();
        for (position, (name, child)) in entries.into_iter().enumerate() {
            let cursor = position as u64 + 1;
            if cursor <= offset {
                continue;
            }
            let typ = match &tree.nodes[child].content {
                Content::Directory(_) | Content::Listing { .. } => 4,
                Content::File(_)
                | Content::Help(_)
                | Content::Schema(_)
                | Content::Call { .. }
                | Content::Input(_)
                | Content::Status(_)
                | Content::Result(_)
                | Content::Control(_)
                | Content::View(_)
                | Content::Stream(_)
                | Content::Writable(_) => 8,
            };
            let entry = DirEntry {
                qid: tree.qid(child),
                offset: cursor,
                typ,
                name,
            };
            if data.size() + entry.size() > count {
                break;
            }
            data.push(entry);
        }
        Ok(FCall::RReadDir { data })
    }

    pub(crate) async fn rclunk(&self, _fid: &Handle) -> rs9p::Result<FCall> {
        Ok(FCall::RClunk)
    }

    /// Whether the fid is a directory, which a plain-dialect read of it
    /// must answer with stat records.
    pub(crate) fn is_directory(&self, fid: &Handle) -> bool {
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        tree.qid(fid.node()).typ == QIdType::DIR
    }

    /// The plain dialect's `Tstat`.
    pub(crate) async fn rstat(&self, fid: &Handle) -> rs9p::Result<FCall> {
        let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.node();
        Ok(FCall::RStat {
            stat: tree.dir(node, tree.name_of(node)),
        })
    }

    /// The plain dialect's read of a directory: whole stat records from the
    /// byte `offset`, which is either zero or where a previous read stopped.
    pub(crate) async fn rread_plain_directory(
        &self,
        fid: &Handle,
        offset: u64,
        count: u32,
    ) -> rs9p::Result<FCall> {
        let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = fid.node();
        if node == 0 && self.resolver.is_none() {
            return Err(Error::No(rs9p::errno::EACCES));
        }
        let listed: Vec<(String, usize)> = match &tree.nodes[node].content {
            Content::Directory(children) => children
                .iter()
                .map(|(name, child)| (name.clone(), *child))
                .collect(),
            Content::Listing { .. } => tree.list(node)?,
            _not_a_directory => return Err(Error::No(rs9p::errno::ENOTDIR)),
        };
        let mut position = 0_u64;
        let mut data = Vec::new();
        for (name, child) in listed {
            let mut record = Vec::new();
            rs9p::serialize::Encodable::encode(&tree.dir(child, name), &mut record)?;
            let end = position + record.len() as u64;
            if end <= offset {
                position = end;
                continue;
            }
            if data.is_empty() && position != offset {
                return Err(Error::No(rs9p::errno::EINVAL));
            }
            if data.len() + record.len() > count as usize {
                break;
            }
            data.extend(record);
            position = end;
        }
        Ok(FCall::RRead { data: Data(data) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actors_have_distinct_identity_and_stable_partial_reads() {
        let mut tree = Tree::new();
        tree.add_actor("a", "first\n").unwrap();
        tree.add_actor("b", "second\n").unwrap();
        let a = tree.walk(0, "a").unwrap();
        let b = tree.walk(0, "b").unwrap();
        let help = tree.walk(a, "help").unwrap();
        assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
        assert_eq!(tree.read(help, 2, 2).unwrap().0, b"rs");
        assert!(tree.read(help, u64::MAX, 10).unwrap().0.is_empty());
        assert_eq!(
            tree.read(tree.walk(b, "self").unwrap(), 0, 10).unwrap().0,
            b"b\n"
        );
        assert!(tree.add_actor("a", "replacement").is_err());
        assert!(tree.add_actor("../escape", "bad").is_err());
        assert!(tree.walk(help, "..").is_err());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallRequest {
    id: String,
    input: Value,
}

/// Reads a stream at `offset`, parking until its reader has something
/// there. The wake is armed before each attempt, so a byte appended between
/// the attempt and the wait is not missed; a flushed request drops the
/// future and the reader stays open for the next read on the same fid.
async fn follow(
    reader: &Arc<Mutex<Box<dyn Reader>>>,
    offset: u64,
    count: u32,
) -> rs9p::Result<FCall> {
    loop {
        let wake = reader.lock().unwrap_or_else(PoisonError::into_inner).wake();
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // The reader may consult a database; that never holds the protocol thread.
        let attempt = Arc::clone(reader);
        let bytes = tokio::task::spawn_blocking(move || {
            attempt
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .read(offset, count)
        })
        .await
        .map_err(|_error| Error::No(rs9p::errno::EIO))?
        .map_err(service_error)?;
        if let Some(bytes) = bytes {
            return Ok(FCall::RRead { data: Data(bytes) });
        }
        notified.await;
    }
}

fn valid_actor_name(actor: &str) -> io::Result<()> {
    if actor.is_empty()
        || actor.len() > 64
        || !actor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid actor name",
        ));
    }
    Ok(())
}

fn valid_mount_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid mount name",
        ));
    }
    Ok(())
}

fn slice(bytes: &[u8], offset: u64, count: u32) -> Data {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let end = start.saturating_add(count as usize).min(bytes.len());
    Data(bytes[start..end].to_vec())
}

fn service_error(error: io::Error) -> Error {
    let kind = error.kind();
    let code = if kind == io::ErrorKind::PermissionDenied {
        rs9p::errno::EACCES
    } else if kind == io::ErrorKind::InvalidInput {
        rs9p::errno::EINVAL
    } else if kind == io::ErrorKind::AlreadyExists {
        rs9p::errno::EEXIST
    } else if kind == io::ErrorKind::NotFound {
        rs9p::errno::ENOENT
    } else {
        rs9p::errno::EIO
    };
    Error::No(code)
}

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use crate::{Control, Entry, Listing, MutableDirectory, MutableFile, Reader, Stream, View};
use rs9p::{Data, DirEntry, DirEntryData, Error, FCall, GetAttrMask, QIdType};

mod tree;
pub(crate) use tree::Tree;
use tree::{MAX_LINE, StatPlan, make_dir, mutable_stat};
#[cfg(test)]
mod tests;

pub(crate) struct Handle {
    tree: Arc<Mutex<Tree>>,
    state: Mutex<HandleState>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct HandleState {
    node: Option<usize>,
    opened: Option<u32>,
    append: bool,
    input: Vec<u8>,
    reply: Option<Vec<u8>>,
    read_base: Option<u64>,
    snapshot: Option<Arc<Vec<u8>>>,
    reader: Option<Arc<Mutex<Box<dyn Reader>>>>,
    file_buffer: Option<Vec<u8>>,
    file_dirty: bool,
}

/// Temporarily pins a [`Tree`] node slot across an `.await` point so the slot
/// cannot be reclaimed while blocking I/O runs with the tree lock dropped.
struct NodePin {
    tree: Arc<Mutex<Tree>>,
    node: usize,
}

impl NodePin {
    fn acquire(tree: &Arc<Mutex<Tree>>, locked: &mut Tree, node: usize) -> Self {
        locked.retain(node);
        Self {
            tree: Arc::clone(tree),
            node,
        }
    }
}

impl Drop for NodePin {
    fn drop(&mut self) {
        self.tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release(self.node);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let node = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node
            .take();
        if let Some(node) = node {
            self.tree
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .release(node);
        }
    }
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
    File(Arc<[u8]>),
    Listing {
        listing: Arc<dyn Listing>,
        children: BTreeMap<String, usize>,
    },
    MutableListing {
        dir: Arc<dyn MutableDirectory>,
        children: BTreeMap<String, usize>,
    },
    View(Arc<dyn View>),
    MutableFile(Arc<dyn MutableFile>),
    Executable(Arc<[u8]>),
    Stream(Arc<dyn Stream>),
    Writable(Arc<dyn Control>),
}

fn content_of(entry: Entry) -> Content {
    match entry {
        Entry::Directory(listing) => Content::Listing {
            listing,
            children: BTreeMap::new(),
        },
        Entry::MutableDirectory(dir) => Content::MutableListing {
            dir,
            children: BTreeMap::new(),
        },
        Entry::File(bytes) => Content::File(bytes),
        Entry::View(view) => Content::View(view),
        Entry::MutableFile(file) => Content::MutableFile(file),
        Entry::Executable(bytes) => Content::Executable(bytes),
        Entry::Stream(stream) => Content::Stream(stream),
        Entry::Control(control) => Content::Writable(control),
    }
}

impl Handle {
    pub(crate) fn new(tree: Arc<Mutex<Tree>>) -> Self {
        Self {
            tree,
            state: Mutex::new(HandleState::default()),
            operation: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn node(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node
            .expect("9P handle is bound to a node")
    }

    fn set_with_tree(&self, tree: &mut Tree, node: usize) {
        tree.retain(node);
        let previous = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node
            .replace(node);
        if let Some(previous) = previous {
            tree.release(previous);
        }
    }
}

enum DynamicLookup {
    Listing(Arc<dyn Listing>),
    Mutable(Arc<dyn MutableDirectory>),
}

impl ActorFilesystem {
    pub(crate) fn new_handle(&self) -> Arc<Handle> {
        Arc::new(Handle::new(Arc::clone(&self.tree)))
    }

    pub(crate) async fn rattach(
        &self,
        fid: &Handle,
        _afid: Option<&Handle>,
        _uname: &str,
        aname: &str,
        _n_uname: u32,
    ) -> rs9p::Result<FCall> {
        if aname.is_empty() {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            fid.set_with_tree(&mut tree, 0);
            return Ok(FCall::RAttach { qid: tree.qid(0) });
        }
        let Some(resolver) = &self.resolver else {
            return Err(Error::No(rs9p::errno::EACCES));
        };
        // The resolver may add the actor or consult SQLite; run it off the
        // protocol thread and outside the tree lock.
        let resolver = Arc::clone(resolver);
        let name = aname.to_owned();
        let actor = tokio::task::spawn_blocking(move || resolver(&name))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)?;
        let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
        let node = tree.walk(0, &actor)?;
        fid.set_with_tree(&mut tree, node);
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
        let mut pin = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            NodePin::acquire(&self.tree, &mut tree, fid.node())
        };
        let mut wqids = Vec::new();
        for name in names {
            enum Step {
                Resolved(NodePin, rs9p::QId),
                Lookup(DynamicLookup),
                Error(Error),
            }
            let step = {
                let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
                if name == "." || name == ".." {
                    match tree.walk(pin.node, name) {
                        Ok(next) if self.resolver.is_none() && tree.host_mounts.contains(&next) => {
                            Step::Error(Error::No(rs9p::errno::ENOENT))
                        }
                        Ok(next) => {
                            let qid = tree.qid(next);
                            let next_pin = NodePin::acquire(&self.tree, &mut tree, next);
                            Step::Resolved(next_pin, qid)
                        }
                        Err(error) => Step::Error(error),
                    }
                } else if !tree.node(pin.node).attached {
                    Step::Error(Error::No(rs9p::errno::ENOENT))
                } else {
                    match &tree.node(pin.node).content {
                        Content::Listing { listing, .. } => {
                            Step::Lookup(DynamicLookup::Listing(Arc::clone(listing)))
                        }
                        Content::MutableListing { dir, .. } => {
                            Step::Lookup(DynamicLookup::Mutable(Arc::clone(dir)))
                        }
                        _ => match tree.walk(pin.node, name) {
                            Ok(next)
                                if self.resolver.is_none() && tree.host_mounts.contains(&next) =>
                            {
                                Step::Error(Error::No(rs9p::errno::ENOENT))
                            }
                            Ok(next) => {
                                let qid = tree.qid(next);
                                let next_pin = NodePin::acquire(&self.tree, &mut tree, next);
                                Step::Resolved(next_pin, qid)
                            }
                            Err(error) => Step::Error(error),
                        },
                    }
                }
            };
            let resolved = match step {
                Step::Resolved(next_pin, qid) => Ok((next_pin, qid)),
                Step::Error(error) => Err(error),
                Step::Lookup(source) => {
                    let lookup_name = name.clone();
                    let entry = tokio::task::spawn_blocking(move || match source {
                        DynamicLookup::Listing(listing) => listing.lookup(&lookup_name),
                        DynamicLookup::Mutable(dir) => dir.lookup(&lookup_name),
                    })
                    .await
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?
                    .map_err(service_error);
                    match entry {
                        Ok(entry) => {
                            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
                            tree.apply_lookup(pin.node, name, entry).and_then(|next| {
                                if self.resolver.is_none() && tree.host_mounts.contains(&next) {
                                    return Err(Error::No(rs9p::errno::ENOENT));
                                }
                                let qid = tree.qid(next);
                                let next_pin = NodePin::acquire(&self.tree, &mut tree, next);
                                Ok((next_pin, qid))
                            })
                        }
                        Err(error) => Err(error),
                    }
                }
            };
            match resolved {
                Ok((next_pin, qid)) => {
                    pin = next_pin;
                    wqids.push(qid);
                }
                Err(error) if wqids.is_empty() => return Err(error),
                Err(_error) => break,
            }
        }
        {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            newfid.set_with_tree(&mut tree, pin.node);
        }
        Ok(FCall::RWalk { wqids })
    }

    pub(crate) async fn rlopen(&self, fid: &Handle, flags: u32) -> rs9p::Result<FCall> {
        let (content, qid) = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let node = fid.node();
            (tree.node(node).content.clone(), tree.qid(node))
        };
        if flags & 0o200000 != 0 && qid.typ != QIdType::DIR {
            return Err(Error::No(rs9p::errno::ENOTDIR));
        }
        let is_mutable_file = matches!(content, Content::MutableFile(_));
        let writable = matches!(content, Content::Writable(_) | Content::MutableFile(_));
        if flags & 3 == 3 || (!is_mutable_file && flags & 0o2000 != 0) {
            return Err(Error::No(rs9p::errno::EINVAL));
        }
        if !writable && flags & (3 | 0o100 | 0o1000) != 0 {
            return Err(Error::No(rs9p::errno::EROFS));
        }
        {
            let state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.opened.is_some() {
                return Err(Error::No(rs9p::errno::EBADF));
            }
        }
        let opened_reader = if let Content::Stream(stream) = &content {
            let stream = Arc::clone(stream);
            let trusted = self.resolver.is_some();
            let reader = tokio::task::spawn_blocking(move || stream.open_with_trust(trusted))
                .await
                .map_err(|_error| Error::No(rs9p::errno::EIO))?
                .map_err(service_error)?;
            Some(Arc::new(Mutex::new(reader)))
        } else {
            None
        };
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.opened.is_some() {
            return Err(Error::No(rs9p::errno::EBADF));
        }
        if let Some(reader) = opened_reader {
            state.reader = Some(reader);
        }
        if is_mutable_file {
            state.append = flags & 0o2000 != 0;
            if flags & 0o1000 != 0 {
                state.file_buffer = Some(Vec::new());
                state.file_dirty = true;
            }
        }
        state.opened = Some(flags & 3);
        drop(state);
        Ok(FCall::RlOpen { qid, iounit: 0 })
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
            .node(fid.node())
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
            Content::Directory(_) | Content::Listing { .. } | Content::MutableListing { .. } => {
                return Err(Error::No(rs9p::errno::EISDIR));
            }
            Content::File(bytes) | Content::Executable(bytes) => Arc::new(bytes.to_vec()),
            Content::MutableFile(file) => {
                let buffered = fid
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .file_buffer
                    .clone();
                if let Some(buf) = buffered {
                    return Ok(FCall::RRead {
                        data: slice(&buf, offset, count),
                    });
                }
                match snapshot {
                    Some(bytes) => bytes,
                    None => Arc::new(
                        tokio::task::spawn_blocking(move || file.read())
                            .await
                            .map_err(|_error| Error::No(rs9p::errno::EIO))?
                            .map_err(service_error)?,
                    ),
                }
            }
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
                let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.reply.is_none() {
                    return Ok(FCall::RRead {
                        data: Data(Vec::new()),
                    });
                }
                // Linux v9fs advances the open handle's file offset by the
                // written request length before reading the reply on `exec 3<>`.
                // Anchor reply reads to the first read offset.
                let base = *state.read_base.get_or_insert(offset);
                let Some(reply) = &state.reply else {
                    return Ok(FCall::RRead {
                        data: Data(Vec::new()),
                    });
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
        fid: Arc<Handle>,
        valid: rs9p::SetAttrMask,
        stat: rs9p::SetAttr,
    ) -> rs9p::Result<FCall> {
        let _operation = fid.operation.lock().await;
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node(fid.node())
            .content
            .clone();
        if let Content::MutableFile(file) = content {
            let allowed = rs9p::SetAttrMask::SIZE
                | rs9p::SetAttrMask::MODE
                | rs9p::SetAttrMask::ATIME
                | rs9p::SetAttrMask::ATIME_SET
                | rs9p::SetAttrMask::MTIME
                | rs9p::SetAttrMask::MTIME_SET
                | rs9p::SetAttrMask::CTIME;
            if !(valid - allowed).is_empty() {
                return Err(Error::No(rs9p::errno::EINVAL));
            }
            if valid.contains(rs9p::SetAttrMask::MODE) {
                let mode = stat.mode & 0o777;
                let file = Arc::clone(&file);
                tokio::task::spawn_blocking(move || file.set_mode(mode))
                    .await
                    .map_err(|_error| Error::No(rs9p::errno::EIO))?
                    .map_err(service_error)?;
            }
            if valid.contains(rs9p::SetAttrMask::SIZE) {
                let target_size = usize::try_from(stat.size)
                    .map_err(|_overflow| Error::No(rs9p::errno::EFBIG))?;
                if target_size > MAX_LINE {
                    return Err(Error::No(rs9p::errno::EFBIG));
                }
                let (opened_for_write, existing) = {
                    let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                    let opened_for_write = state.opened == Some(1) || state.opened == Some(2);
                    let existing = if target_size == 0 {
                        Some(Vec::new())
                    } else {
                        state.file_buffer.take()
                    };
                    (opened_for_write, existing)
                };
                let mut buf = match existing {
                    Some(buf) => buf,
                    None => {
                        let f = Arc::clone(&file);
                        tokio::task::spawn_blocking(move || f.read())
                            .await
                            .map_err(|_error| Error::No(rs9p::errno::EIO))?
                            .map_err(service_error)?
                    }
                };
                buf.resize(target_size, 0);
                if opened_for_write {
                    let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.file_buffer = Some(buf);
                    state.file_dirty = true;
                } else {
                    tokio::task::spawn_blocking(move || file.write_all(&buf))
                        .await
                        .map_err(|_error| Error::No(rs9p::errno::EIO))?
                        .map_err(service_error)?;
                }
            }
            return Ok(FCall::RSetAttr);
        }
        let allowed = rs9p::SetAttrMask::SIZE | rs9p::SetAttrMask::MTIME | rs9p::SetAttrMask::CTIME;
        if !valid.contains(rs9p::SetAttrMask::SIZE)
            || !(valid - allowed).is_empty()
            || stat.size != 0
        {
            return Err(Error::No(rs9p::errno::EROFS));
        }
        if matches!(content, Content::Writable(_)) {
            Ok(FCall::RSetAttr)
        } else {
            Err(Error::No(rs9p::errno::EROFS))
        }
    }

    pub(crate) async fn rwrite(
        &self,
        fid: Arc<Handle>,
        offset: u64,
        data: Data,
    ) -> rs9p::Result<FCall> {
        let operation = Arc::clone(&fid.operation).lock_owned().await;
        let permit = Arc::clone(&self.admissions)
            .acquire_owned()
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?;
        let filesystem = self.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            let _permit = permit;
            filesystem.write(&fid, offset, &data)
        })
        .await
        .map_err(|_error| Error::No(rs9p::errno::EIO))?
    }

    fn write(&self, fid: &Handle, offset: u64, data: &Data) -> rs9p::Result<FCall> {
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node(fid.node())
            .content
            .clone();
        if let Content::MutableFile(file) = content {
            let needs_read = {
                let state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.opened != Some(1) && state.opened != Some(2) {
                    return Err(Error::No(rs9p::errno::EBADF));
                }
                state.file_buffer.is_none()
            };
            let loaded = if needs_read {
                Some(file.read().map_err(service_error)?)
            } else {
                None
            };
            let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(bytes) = loaded {
                state.file_buffer = Some(bytes);
            }
            let append = state.append;
            let buf = state.file_buffer.as_mut().expect("initialized above");
            let start = if append {
                buf.len()
            } else {
                usize::try_from(offset).map_err(|_overflow| Error::No(rs9p::errno::EFBIG))?
            };
            let end = start
                .checked_add(data.0.len())
                .ok_or(Error::No(rs9p::errno::EFBIG))?;
            if end > MAX_LINE {
                return Err(Error::No(rs9p::errno::EFBIG));
            }
            if end > buf.len() {
                buf.resize(end, 0);
            }
            buf[start..end].copy_from_slice(&data.0);
            state.file_dirty = true;
            return Ok(FCall::RWrite {
                count: data.0.len() as u32,
            });
        }
        let line = {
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
            std::mem::take(&mut state.input)
        };
        let Content::Writable(control) = content else {
            return Err(Error::No(rs9p::errno::EROFS));
        };
        match control.write_with_trust(&line, self.resolver.is_some()) {
            Ok(reply) => {
                let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.reply = Some(reply);
            }
            Err(error) => {
                // The wire carries only an errno; the reason is left
                // where the client reads next.
                let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.reply = Some(format!("{error}\n").into_bytes());
                return Err(service_error(error));
            }
        }
        Ok(FCall::RWrite {
            count: data.0.len() as u32,
        })
    }

    async fn flush_mutable_file(&self, fid: &Handle) -> rs9p::Result<()> {
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .node(fid.node())
            .content
            .clone();
        let Content::MutableFile(file) = content else {
            return Ok(());
        };
        let payload = {
            let state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.file_dirty {
                return Ok(());
            }
            state.file_buffer.clone().unwrap_or_default()
        };
        tokio::task::spawn_blocking(move || file.write_all(&payload))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)?;
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.file_dirty = false;
        Ok(())
    }

    pub(crate) async fn rfsync(&self, fid: Arc<Handle>) -> rs9p::Result<FCall> {
        let _operation = fid.operation.lock().await;
        self.flush_mutable_file(&fid).await?;
        Ok(FCall::RFSync)
    }

    pub(crate) async fn rlcreate(
        &self,
        fid: Arc<Handle>,
        name: String,
        flags: u32,
        mode: u32,
    ) -> rs9p::Result<FCall> {
        let _operation = fid.operation.lock().await;
        let parent_node = fid.node();
        let (dir, _pin) = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let dir = match &tree.node(parent_node).content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            };
            let pin = NodePin::acquire(&self.tree, &mut tree, parent_node);
            (dir, pin)
        };
        let created_name = name.clone();
        let file =
            tokio::task::spawn_blocking(move || dir.create_file(&created_name, mode & 0o777))
                .await
                .map_err(|_error| Error::No(rs9p::errno::EIO))?
                .map_err(service_error)?;
        let qid = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let child =
                tree.upsert_mutable_child(parent_node, &name, Content::MutableFile(file))?;
            let qid = tree.qid(child);
            fid.set_with_tree(&mut tree, child);
            qid
        };
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.opened = Some(flags & 3);
        state.append = flags & 0o2000 != 0;
        state.file_buffer = Some(Vec::new());
        state.file_dirty = true;
        Ok(FCall::RlCreate { qid, iounit: 0 })
    }

    pub(crate) async fn rmkdir(&self, dfid: Arc<Handle>, name: String) -> rs9p::Result<FCall> {
        let _operation = dfid.operation.lock().await;
        let parent_node = dfid.node();
        let (dir, _pin) = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let dir = match &tree.node(parent_node).content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            };
            let pin = NodePin::acquire(&self.tree, &mut tree, parent_node);
            (dir, pin)
        };
        let created_name = name.clone();
        let sub = tokio::task::spawn_blocking(move || dir.create_dir(&created_name))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)?;
        let qid = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let child = tree.upsert_mutable_child(
                parent_node,
                &name,
                Content::MutableListing {
                    dir: sub,
                    children: BTreeMap::new(),
                },
            )?;
            tree.qid(child)
        };
        Ok(FCall::RMkDir { qid })
    }

    pub(crate) async fn runlinkat(
        &self,
        dirfd: Arc<Handle>,
        name: String,
        flags: u32,
    ) -> rs9p::Result<FCall> {
        let _operation = dirfd.operation.lock().await;
        let parent_node = dirfd.node();
        let (dir, _pin) = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let dir = match &tree.node(parent_node).content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            };
            let pin = NodePin::acquire(&self.tree, &mut tree, parent_node);
            (dir, pin)
        };
        let is_dir = (flags & 0x200) != 0;
        let removed_name = name.clone();
        tokio::task::spawn_blocking(move || dir.unlink(&removed_name, is_dir))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)?;
        self.tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove_child(parent_node, &name);
        Ok(FCall::RUnlinkAt)
    }

    pub(crate) async fn rgetattr(
        &self,
        fid: &Handle,
        requested: GetAttrMask,
    ) -> rs9p::Result<FCall> {
        let (qid, plan) = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let node = fid.node();
            (tree.qid(node), tree.stat_plan(node))
        };
        let stat = resolve_stat(plan).await?;
        Ok(FCall::RGetAttr {
            valid: requested & GetAttrMask::BASIC,
            qid,
            stat,
        })
    }

    async fn snapshot_directory<T>(
        &self,
        node: usize,
        extract: impl FnOnce(&Tree, usize, Vec<(String, usize)>) -> T,
    ) -> rs9p::Result<T> {
        enum DirSource<T> {
            Ready(T),
            Dynamic(DynamicLookup, NodePin),
        }
        let mut extract = Some(extract);
        let source = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            if node == 0 && self.resolver.is_none() {
                return Err(Error::No(rs9p::errno::EACCES));
            }
            if !tree.node(node).attached {
                return Err(Error::No(rs9p::errno::ENOENT));
            }
            let parent = tree.node(node).parent;
            match &tree.node(node).content {
                Content::Directory(children) => {
                    let listed: Vec<(String, usize)> = children
                        .iter()
                        .map(|(name, child)| (name.clone(), *child))
                        .collect();
                    let snapshot = (extract.take().expect("once"))(&tree, parent, listed);
                    DirSource::Ready(snapshot)
                }
                Content::Listing { listing, .. } => {
                    let listing = Arc::clone(listing);
                    let pin = NodePin::acquire(&self.tree, &mut tree, node);
                    DirSource::Dynamic(DynamicLookup::Listing(listing), pin)
                }
                Content::MutableListing { dir, .. } => {
                    let dir = Arc::clone(dir);
                    let pin = NodePin::acquire(&self.tree, &mut tree, node);
                    DirSource::Dynamic(DynamicLookup::Mutable(dir), pin)
                }
                _not_a_directory => return Err(Error::No(rs9p::errno::ENOTDIR)),
            }
        };
        match source {
            DirSource::Ready(snapshot) => Ok(snapshot),
            DirSource::Dynamic(lookup, _pin) => {
                let entries = tokio::task::spawn_blocking(move || match lookup {
                    DynamicLookup::Listing(listing) => listing.entries(),
                    DynamicLookup::Mutable(dir) => dir.entries(),
                })
                .await
                .map_err(|_error| Error::No(rs9p::errno::EIO))?
                .map_err(service_error)?;
                let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
                let listed = tree.apply_listing_entries(node, entries)?;
                let parent = tree.node(node).parent;
                Ok((extract.take().expect("once"))(&tree, parent, listed))
            }
        }
    }

    pub(crate) async fn rreaddir(
        &self,
        fid: &Handle,
        offset: u64,
        count: u32,
    ) -> rs9p::Result<FCall> {
        let node = fid.node();
        let entries: Vec<(String, rs9p::QId, u8)> = self
            .snapshot_directory(node, |tree, parent, listed| {
                let mut raw = vec![(".".to_owned(), node), ("..".to_owned(), parent)];
                raw.extend(listed);
                raw.into_iter()
                    .filter_map(|(name, child)| {
                        let child_node = tree.nodes.get(child).and_then(Option::as_ref)?;
                        let typ = match &child_node.content {
                            Content::Directory(_)
                            | Content::Listing { .. }
                            | Content::MutableListing { .. } => 4,
                            Content::File(_)
                            | Content::View(_)
                            | Content::MutableFile(_)
                            | Content::Executable(_)
                            | Content::Stream(_)
                            | Content::Writable(_) => 8,
                        };
                        Some((name, tree.qid(child), typ))
                    })
                    .collect()
            })
            .await?;
        let mut data = DirEntryData::new();
        for (position, (name, qid, typ)) in entries.into_iter().enumerate() {
            let cursor = position as u64 + 1;
            if cursor <= offset {
                continue;
            }
            let entry = DirEntry {
                qid,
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

    pub(crate) async fn rclunk(&self, fid: Arc<Handle>) -> rs9p::Result<FCall> {
        let _operation = fid.operation.lock().await;
        self.flush_mutable_file(&fid).await?;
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
        let (qid, name, plan) = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let node = fid.node();
            (tree.qid(node), tree.name_of(node), tree.stat_plan(node))
        };
        let stat = resolve_stat(plan).await?;
        Ok(FCall::RStat {
            stat: make_dir(qid, &stat, name),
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
        let node = fid.node();
        let plans: Vec<(String, rs9p::QId, StatPlan)> = self
            .snapshot_directory(node, |tree, _parent, listed| {
                listed
                    .into_iter()
                    .filter_map(|(name, child)| {
                        tree.nodes.get(child).and_then(Option::as_ref)?;
                        Some((name, tree.qid(child), tree.stat_plan(child)))
                    })
                    .collect()
            })
            .await?;
        let mut position = 0_u64;
        let mut data = Vec::new();
        for (name, qid, plan) in plans {
            let stat = resolve_stat(plan).await?;
            let mut record = Vec::new();
            rs9p::serialize::Encodable::encode(&make_dir(qid, &stat, name), &mut record)?;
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

async fn resolve_stat(plan: StatPlan) -> rs9p::Result<rs9p::Stat> {
    match plan {
        StatPlan::Ready(stat) => Ok(stat),
        StatPlan::Mutable(file) => tokio::task::spawn_blocking(move || mutable_stat(&*file))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO)),
    }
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
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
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
    } else if kind == io::ErrorKind::DirectoryNotEmpty {
        rs9p::errno::ENOTEMPTY
    } else if kind == io::ErrorKind::IsADirectory {
        rs9p::errno::EISDIR
    } else if kind == io::ErrorKind::NotADirectory {
        rs9p::errno::ENOTDIR
    } else if kind == io::ErrorKind::Deadlock {
        // A read that could never be served: the reader holds what the
        // thing it waits for needs.
        rs9p::errno::EDEADLK
    } else {
        rs9p::errno::EIO
    };
    Error::No(code)
}

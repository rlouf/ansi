use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use crate::{
    Control, Entry, Invocation, Listing, MutableDirectory, MutableFile, Reader, Service, Stream,
    View,
};
use rs9p::{Data, DirEntry, DirEntryData, Error, FCall, GetAttrMask, QIdType};
use serde::Deserialize;
use serde_json::Value;

mod tree;
use tree::MAX_LINE;
pub(crate) use tree::Tree;
#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct Handle {
    state: Mutex<HandleState>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct HandleState {
    node: usize,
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
        let is_mutable_file = matches!(content, Content::MutableFile(_));
        let writable = match content {
            Content::Call { .. }
            | Content::Control(_)
            | Content::Writable(_)
            | Content::MutableFile(_) => true,
            Content::Directory(_)
            | Content::Listing { .. }
            | Content::MutableListing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::Executable(_)
            | Content::Stream(_) => false,
        };
        if flags & 3 == 3 || (!is_mutable_file && flags & 0o2000 != 0) {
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
        if is_mutable_file {
            state.append = flags & 0o2000 != 0;
            if flags & 0o1000 != 0 {
                state.file_buffer = Some(Vec::new());
                state.file_dirty = true;
            }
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
                // Anchor reply reads to the first read offset, matching `Call`.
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
        fid: Arc<Handle>,
        valid: rs9p::SetAttrMask,
        stat: rs9p::SetAttr,
    ) -> rs9p::Result<FCall> {
        let content = self
            .tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes[fid.node()]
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
        match content {
            Content::Call { .. } | Content::Control(_) | Content::Writable(_) => {
                Ok(FCall::RSetAttr)
            }
            Content::Directory(_)
            | Content::Listing { .. }
            | Content::MutableListing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::MutableFile(_)
            | Content::Executable(_)
            | Content::Stream(_) => Err(Error::No(rs9p::errno::EROFS)),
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
            .nodes[fid.node()]
        .content
        .clone();
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.opened != Some(1) && state.opened != Some(2) {
            return Err(Error::No(rs9p::errno::EBADF));
        }
        if let Content::MutableFile(file) = content {
            if state.file_buffer.is_none() {
                state.file_buffer = Some(file.read().map_err(service_error)?);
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
            | Content::MutableListing { .. }
            | Content::File(_)
            | Content::Help(_)
            | Content::Schema(_)
            | Content::Input(_)
            | Content::Status(_)
            | Content::Result(_)
            | Content::View(_)
            | Content::MutableFile(_)
            | Content::Executable(_)
            | Content::Stream(_) => return Err(Error::No(rs9p::errno::EROFS)),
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
            .nodes[fid.node()]
        .content
        .clone();
        let Content::MutableFile(file) = content else {
            return Ok(());
        };
        let payload = {
            let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.file_dirty {
                return Ok(());
            }
            state.file_dirty = false;
            state.file_buffer.clone().unwrap_or_default()
        };
        tokio::task::spawn_blocking(move || file.write_all(&payload))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)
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
        let dir = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            match &tree.nodes[parent_node].content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            }
        };
        let created_name = name.clone();
        let file =
            tokio::task::spawn_blocking(move || dir.create_file(&created_name, mode & 0o777))
                .await
                .map_err(|_error| Error::No(rs9p::errno::EIO))?
                .map_err(service_error)?;
        let (child_node, qid) = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let child = tree.upsert_child(parent_node, &name, Content::MutableFile(file));
            (child, tree.qid(child))
        };
        let mut state = fid.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.node = child_node;
        state.opened = Some(flags & 3);
        state.append = flags & 0o2000 != 0;
        state.file_buffer = Some(Vec::new());
        state.file_dirty = true;
        Ok(FCall::RlCreate { qid, iounit: 0 })
    }

    pub(crate) async fn rmkdir(&self, dfid: Arc<Handle>, name: String) -> rs9p::Result<FCall> {
        let _operation = dfid.operation.lock().await;
        let parent_node = dfid.node();
        let dir = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            match &tree.nodes[parent_node].content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            }
        };
        let created_name = name.clone();
        let sub = tokio::task::spawn_blocking(move || dir.create_dir(&created_name))
            .await
            .map_err(|_error| Error::No(rs9p::errno::EIO))?
            .map_err(service_error)?;
        let qid = {
            let mut tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            let child = tree.upsert_child(
                parent_node,
                &name,
                Content::MutableListing {
                    dir: sub,
                    children: BTreeMap::new(),
                },
            );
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
        let dir = {
            let tree = self.tree.lock().unwrap_or_else(PoisonError::into_inner);
            match &tree.nodes[parent_node].content {
                Content::MutableListing { dir, .. } => Arc::clone(dir),
                Content::Directory(_) | Content::Listing { .. } => {
                    return Err(Error::No(rs9p::errno::EROFS));
                }
                _ => return Err(Error::No(rs9p::errno::ENOTDIR)),
            }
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
            Content::Listing { .. } | Content::MutableListing { .. } => tree.list(node)?,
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
                Content::Directory(_)
                | Content::Listing { .. }
                | Content::MutableListing { .. } => 4,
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
            Content::Listing { .. } | Content::MutableListing { .. } => tree.list(node)?,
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
    } else {
        rs9p::errno::EIO
    };
    Error::No(code)
}

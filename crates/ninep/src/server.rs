//! Multiplexes the rs9p wire codec without holding a connection behind a read.
//!
//! A connection negotiates one of two dialects. 9P2000.L is what the Linux
//! guest mounts and what the host's own client speaks. Plain 9P2000 is what
//! most other clients speak, and it differs in a handful of messages: its
//! attach carries no numeric user, it opens with a mode byte rather than
//! flags, it stats with a Plan 9 record, it reads a directory as a run of
//! those records, and its errors are text. The tree answers both; the
//! translation lives here and nowhere else.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rs9p::{FCall, Msg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Mutex, mpsc};
use tokio::task::{AbortHandle, JoinSet};

use crate::filesystem::{ActorFilesystem, Handle};

const MAX_FRAME: u32 = 1024 * 1024;
const MAX_REQUESTS: usize = 128;
type Handles = Arc<Mutex<BTreeMap<u32, Arc<Handle>>>>;

/// The 9P dialect a connection negotiated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// 9P2000.L, the Linux dialect.
    Linux,
    /// Plain 9P2000.
    Plain,
}

/// The message types whose plain-dialect shape lacks the trailing `n_uname`
/// the 9P2000.u and .L decoders expect.
const TAUTH: u8 = 102;
const TATTACH: u8 = 104;

pub(crate) async fn serve(filesystem: ActorFilesystem, path: &Path) -> io::Result<()> {
    let listener = UnixListener::bind(path)?;
    struct Socket<'a>(&'a Path);
    impl Drop for Socket<'_> {
        fn drop(&mut self) {
            let _removed = std::fs::remove_file(self.0);
        }
    }
    let _socket = Socket(path);
    serve_listener(filesystem, listener).await
}

/// Serves every connection `listener` accepts with its own copy of the
/// filesystem, so a named listener's resolver applies only to its clients.
pub(crate) async fn serve_listener(
    filesystem: ActorFilesystem,
    listener: UnixListener,
) -> io::Result<()> {
    loop {
        let (stream, _address) = listener.accept().await?;
        let filesystem = filesystem.clone();
        tokio::spawn(async move {
            let _result = connection(filesystem, stream).await;
        });
    }
}

pub(crate) async fn serve_tcp(
    filesystem: ActorFilesystem,
    listener: TcpListener,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < 128 => {
                let (stream, _) = accepted?;
                let filesystem = filesystem.clone();
                connections.spawn(async move {
                    let _result = connection(filesystem, stream).await;
                });
            }
            _finished = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn connection<S>(filesystem: ActorFilesystem, stream: S) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut input, mut output) = tokio::io::split(stream);
    let (sender, mut receiver) = mpsc::channel::<io::Result<Vec<u8>>>(32);
    let mut reader = JoinSet::new();
    reader.spawn(async move {
        loop {
            let result = async {
                let size = input.read_u32_le().await?;
                if !(7..=MAX_FRAME).contains(&size) {
                    return Err(io::Error::other("invalid 9P frame size"));
                }
                let mut bytes = vec![0; size as usize - 4];
                input.read_exact(&mut bytes).await?;
                Ok(bytes)
            }
            .await;
            let failed = result.is_err();
            if sender.send(result).await.is_err() || failed {
                break;
            }
        }
    });
    let handles: Handles = Arc::default();
    let mut tasks = JoinSet::new();
    let mut pending: BTreeMap<u16, (u64, AbortHandle)> = BTreeMap::new();
    let mut generation = 0_u64;
    let mut msize = MAX_FRAME;
    let mut dialect: Option<Dialect> = None;
    loop {
        tokio::select! {
            incoming = receiver.recv() => {
                let Some(incoming) = incoming else { return Ok(()); };
                let mut bytes = incoming?;
                // A plain attach or auth ends at aname; the decoder reads the
                // .u/.L n_uname after it, so the plain shape is padded.
                if dialect == Some(Dialect::Plain) && matches!(bytes.first(), Some(&TATTACH) | Some(&TAUTH)) {
                    bytes.extend_from_slice(&[0, 0, 0, 0]);
                }
                let Msg { tag, body } = rs9p::serialize::read_msg(&mut bytes.as_slice()).map_err(io::Error::other)?;
                if pending.contains_key(&tag) { return Err(io::Error::other("duplicate outstanding 9P tag")); }
                if let FCall::TVersion { msize: requested, version } = body {
                    tasks.abort_all();
                    pending.clear();
                    handles.lock().await.clear();
                    msize = requested.min(MAX_FRAME);
                    if msize < 256 { return Err(io::Error::other("9P msize is too small")); }
                    dialect = match version.as_str() {
                        "9P2000.L" => Some(Dialect::Linux),
                        "9P2000" => Some(Dialect::Plain),
                        _other => None,
                    };
                    let agreed = match dialect { Some(Dialect::Linux) => "9P2000.L", Some(Dialect::Plain) => "9P2000", None => "unknown" };
                    send(&mut output, tag, FCall::RVersion { msize, version: agreed.into() }, Dialect::Linux).await?;
                    continue;
                }
                let Some(speaking) = dialect else { return Err(io::Error::other("9P version has not been negotiated")); };
                if let FCall::TFlush { oldtag } = body {
                    if let Some((_generation, task)) = pending.remove(&oldtag) { task.abort(); }
                    send(&mut output, tag, FCall::RFlush, speaking).await?;
                    continue;
                }
                if pending.len() >= MAX_REQUESTS {
                    send(&mut output, tag, refusal(&rs9p::Error::No(rs9p::errno::EBUSY), speaking), speaking).await?;
                    continue;
                }
                generation += 1;
                let generation = generation;
                let filesystem = filesystem.clone();
                let handles = Arc::clone(&handles);
                let task = tasks.spawn(async move {
                    let body = match dispatch(filesystem, handles, body, msize, speaking).await {
                        Ok(body) => body,
                        Err(error) => refusal(&error, speaking),
                    };
                    (tag, generation, body)
                });
                pending.insert(tag, (generation, task));
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                let Some(completed) = completed else { continue; };
                let (tag, generation, body) = match completed {
                    Ok(completed) => completed,
                    Err(error) if error.is_cancelled() => continue,
                    Err(error) => return Err(io::Error::other(error)),
                };
                let Some((current, _task)) = pending.get(&tag) else { continue; };
                if *current != generation { continue; }
                pending.remove(&tag);
                send(&mut output, tag, body, dialect.unwrap_or(Dialect::Linux)).await?;
            }
        }
    }
}

/// Sends one reply in the connection's dialect: a plain client hears an
/// open as `Ropen`, since the tree answers every open in .L terms.
async fn send(
    output: &mut (impl AsyncWrite + Unpin),
    tag: u16,
    body: FCall,
    dialect: Dialect,
) -> io::Result<()> {
    let body = match (dialect, body) {
        (Dialect::Plain, FCall::RlOpen { qid, iounit }) => FCall::ROpen { qid, iounit },
        (_dialect, body) => body,
    };
    let mut bytes = Vec::new();
    rs9p::serialize::write_msg(&mut bytes, &Msg { tag, body }).map_err(io::Error::other)?;
    output.write_u32_le(bytes.len() as u32 + 4).await?;
    output.write_all(&bytes).await
}

/// An error as the dialect carries it: a Linux errno, or its text.
fn refusal(error: &rs9p::Error, dialect: Dialect) -> FCall {
    match dialect {
        Dialect::Linux => FCall::RlError {
            ecode: linux_errno(error),
        },
        Dialect::Plain => FCall::RError {
            ename: error.errno().desc().to_owned(),
        },
    }
}

/// The .L open flags a plain mode byte means: read, write, or both, with
/// execute read as read and the truncate and remove-on-close bits ignored.
fn plain_flags(mode: u8) -> u32 {
    match mode & 3 {
        1 => 1,
        2 => 2,
        _read_or_exec => 0,
    }
}

async fn get(handles: &Handles, id: u32) -> rs9p::Result<Arc<Handle>> {
    handles
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or(rs9p::Error::No(rs9p::errno::EBADF))
}

async fn dispatch(
    fs: ActorFilesystem,
    handles: Handles,
    body: FCall,
    msize: u32,
    dialect: Dialect,
) -> rs9p::Result<FCall> {
    if let FCall::TAttach {
        fid,
        afid,
        uname,
        aname,
        n_uname,
    } = body
    {
        if afid != u32::MAX {
            return Err(rs9p::Error::No(rs9p::errno::EACCES));
        }
        {
            let map = handles.lock().await;
            if map.contains_key(&fid) || map.len() >= 8192 {
                return Err(rs9p::Error::No(rs9p::errno::EBUSY));
            }
        }
        let handle = fs.new_handle();
        let response = fs.rattach(&handle, None, &uname, &aname, n_uname).await?;
        let mut map = handles.lock().await;
        if map.contains_key(&fid) || map.len() >= 8192 {
            return Err(rs9p::Error::No(rs9p::errno::EBUSY));
        }
        map.insert(fid, handle);
        return Ok(response);
    }
    if let FCall::TWalk {
        fid,
        newfid,
        wnames,
    } = body
    {
        let handle = {
            let map = handles.lock().await;
            if (fid != newfid && map.contains_key(&newfid)) || map.len() >= 8192 {
                return Err(rs9p::Error::No(rs9p::errno::EBUSY));
            }
            map.get(&fid)
                .cloned()
                .ok_or(rs9p::Error::No(rs9p::errno::EBADF))?
        };
        let new = fs.new_handle();
        let response = fs.rwalk(&handle, &new, &wnames).await?;
        let mut map = handles.lock().await;
        if fid == newfid {
            if !map
                .get(&fid)
                .is_some_and(|current| Arc::ptr_eq(current, &handle))
            {
                return Err(rs9p::Error::No(rs9p::errno::EBADF));
            }
        } else if map.contains_key(&newfid) || map.len() >= 8192 {
            return Err(rs9p::Error::No(rs9p::errno::EBUSY));
        }
        map.insert(newfid, new);
        return Ok(response);
    }
    if let FCall::TlOpen { fid, flags } = body {
        return fs.rlopen(get(&handles, fid).await?.as_ref(), flags).await;
    }
    if let FCall::TOpen { fid, mode } = body {
        return fs
            .rlopen(get(&handles, fid).await?.as_ref(), plain_flags(mode))
            .await;
    }
    if let FCall::TStat { fid } = body {
        return fs.rstat(get(&handles, fid).await?.as_ref()).await;
    }
    if let FCall::TCreate { .. } | FCall::TWStat { .. } = body {
        return Err(rs9p::Error::No(rs9p::errno::EROFS));
    }
    if let FCall::TRead { fid, offset, count } = body {
        let handle = get(&handles, fid).await?;
        if dialect == Dialect::Plain && fs.is_directory(&handle) {
            return fs
                .rread_plain_directory(&handle, offset, count.min(msize - 24))
                .await;
        }
        return fs.rread(&handle, offset, count.min(msize - 24)).await;
    }
    if let FCall::TlCreate {
        fid,
        name,
        flags,
        mode,
        gid: _gid,
    } = body
    {
        return fs
            .rlcreate(get(&handles, fid).await?, name, flags, mode)
            .await;
    }
    if let FCall::TMkDir {
        dfid,
        name,
        mode: _mode,
        gid: _gid,
    } = body
    {
        return fs.rmkdir(get(&handles, dfid).await?, name).await;
    }
    if let FCall::TUnlinkAt { dirfd, name, flags } = body {
        return fs.runlinkat(get(&handles, dirfd).await?, name, flags).await;
    }
    if let FCall::TWrite { fid, offset, data } = body {
        return fs.rwrite(get(&handles, fid).await?, offset, data).await;
    }
    if let FCall::TSetAttr { fid, valid, stat } = body {
        return fs.rsetattr(get(&handles, fid).await?, valid, stat).await;
    }
    if let FCall::TGetAttr { fid, req_mask } = body {
        return fs
            .rgetattr(get(&handles, fid).await?.as_ref(), req_mask)
            .await;
    }
    if let FCall::TReadDir { fid, offset, count } = body {
        return fs
            .rreaddir(
                get(&handles, fid).await?.as_ref(),
                offset,
                count.min(msize - 24),
            )
            .await;
    }
    if let FCall::TClunk { fid } = body {
        let handle = handles
            .lock()
            .await
            .remove(&fid)
            .ok_or(rs9p::Error::No(rs9p::errno::EBADF))?;
        return fs.rclunk(handle).await;
    }
    if let FCall::TFSync { fid } = body {
        return fs.rfsync(get(&handles, fid).await?).await;
    }
    Err(rs9p::Error::No(rs9p::errno::EOPNOTSUPP))
}

fn linux_errno(error: &rs9p::Error) -> u32 {
    let errno = error.errno();
    if errno == rs9p::errno::EAGAIN {
        return 11;
    }
    if errno == rs9p::errno::ENOTEMPTY {
        return 39;
    }
    if errno == rs9p::errno::EOPNOTSUPP {
        return 95;
    }
    let errno = errno as u32;
    if (1..=34).contains(&errno) { errno } else { 5 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn errors_use_linux_wire_numbers_on_every_host() {
        assert_eq!(
            super::linux_errno(&rs9p::Error::No(rs9p::errno::EAGAIN)),
            11
        );
        assert_eq!(
            super::linux_errno(&rs9p::Error::No(rs9p::errno::EOPNOTSUPP)),
            95
        );
        assert_eq!(super::linux_errno(&rs9p::Error::No(rs9p::errno::EROFS)), 30);
    }
}

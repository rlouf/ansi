//! Multiplexes the rs9p wire codec without holding a connection behind a read.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rs9p::{FCall, Msg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc};
use tokio::task::{AbortHandle, JoinSet};

use crate::filesystem::{ActorFilesystem, Handle};

const MAX_FRAME: u32 = 1024 * 1024;
const MAX_REQUESTS: usize = 128;
type Handles = Arc<Mutex<BTreeMap<u32, Arc<Handle>>>>;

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

async fn connection(filesystem: ActorFilesystem, stream: UnixStream) -> io::Result<()> {
    let (mut input, mut output) = stream.into_split();
    let (sender, mut receiver) = mpsc::channel(32);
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
                rs9p::serialize::read_msg(&mut bytes.as_slice()).map_err(io::Error::other)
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
    let mut versioned = false;
    loop {
        tokio::select! {
            incoming = receiver.recv() => {
                let Some(incoming) = incoming else { return Ok(()); };
                let Msg { tag, body } = incoming?;
                if pending.contains_key(&tag) { return Err(io::Error::other("duplicate outstanding 9P tag")); }
                if let FCall::TVersion { msize: requested, version } = body {
                    tasks.abort_all();
                    pending.clear();
                    handles.lock().await.clear();
                    msize = requested.min(MAX_FRAME);
                    if msize < 256 { return Err(io::Error::other("9P msize is too small")); }
                    versioned = version == "9P2000.L";
                    send(&mut output, tag, FCall::RVersion { msize, version: if versioned { "9P2000.L" } else { "unknown" }.into() }).await?;
                    continue;
                }
                if !versioned { return Err(io::Error::other("9P version has not been negotiated")); }
                if let FCall::TFlush { oldtag } = body {
                    if let Some((_generation, task)) = pending.remove(&oldtag) { task.abort(); }
                    send(&mut output, tag, FCall::RFlush).await?;
                    continue;
                }
                if pending.len() >= MAX_REQUESTS {
                    send(&mut output, tag, FCall::RlError { ecode: rs9p::errno::EBUSY as u32 }).await?;
                    continue;
                }
                generation += 1;
                let generation = generation;
                let filesystem = filesystem.clone();
                let handles = Arc::clone(&handles);
                let task = tasks.spawn(async move {
                    let body = match dispatch(filesystem, handles, body, msize).await {
                        Ok(body) => body,
                        Err(error) => FCall::RlError { ecode: linux_errno(&error) },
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
                send(&mut output, tag, body).await?;
            }
        }
    }
}

async fn send(
    output: &mut tokio::net::unix::OwnedWriteHalf,
    tag: u16,
    body: FCall,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    rs9p::serialize::write_msg(&mut bytes, &Msg { tag, body }).map_err(io::Error::other)?;
    output.write_u32_le(bytes.len() as u32 + 4).await?;
    output.write_all(&bytes).await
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
        let mut handles = handles.lock().await;
        if handles.contains_key(&fid) || handles.len() >= 8192 {
            return Err(rs9p::Error::No(rs9p::errno::EBUSY));
        }
        let handle = Arc::new(Handle::default());
        let response = fs.rattach(&handle, None, &uname, &aname, n_uname).await?;
        handles.insert(fid, handle);
        return Ok(response);
    }
    if let FCall::TWalk {
        fid,
        newfid,
        wnames,
    } = body
    {
        let mut handles = handles.lock().await;
        if (fid != newfid && handles.contains_key(&newfid)) || handles.len() >= 8192 {
            return Err(rs9p::Error::No(rs9p::errno::EBUSY));
        }
        let handle = handles
            .get(&fid)
            .cloned()
            .ok_or(rs9p::Error::No(rs9p::errno::EBADF))?;
        let new = Arc::new(Handle::default());
        let response = fs.rwalk(&handle, &new, &wnames).await?;
        handles.insert(newfid, new);
        return Ok(response);
    }
    if let FCall::TlOpen { fid, flags } = body {
        return fs.rlopen(get(&handles, fid).await?.as_ref(), flags).await;
    }
    if let FCall::TRead { fid, offset, count } = body {
        return fs
            .rread(
                get(&handles, fid).await?.as_ref(),
                offset,
                count.min(msize - 24),
            )
            .await;
    }
    if let FCall::TWrite {
        fid,
        offset: _offset,
        data,
    } = body
    {
        return fs.rwrite(get(&handles, fid).await?, data).await;
    }
    if let FCall::TSetAttr { fid, valid, stat } = body {
        return fs
            .rsetattr(get(&handles, fid).await?.as_ref(), valid, stat)
            .await;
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
        return fs.rclunk(&handle).await;
    }
    if let FCall::TFSync { fid } = body {
        get(&handles, fid).await?;
        return Ok(FCall::RFSync);
    }
    Err(rs9p::Error::No(rs9p::errno::EOPNOTSUPP))
}

fn linux_errno(error: &rs9p::Error) -> u32 {
    let errno = error.errno();
    if errno == rs9p::errno::EAGAIN {
        return 11;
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

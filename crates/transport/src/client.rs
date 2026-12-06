//! A synchronous client for host-side access to the same mounted files.

use rs9p::{Data, FCall, GetAttrMask, Msg};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Address of a native 9P listener.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// Local Unix domain socket.
    Unix(PathBuf),
    /// Remote TCP listener.
    Tcp(SocketAddr),
}

enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

macro_rules! stream_method {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match $self {
            Stream::Unix(stream) => stream.$method($($arg),*),
            Stream::Tcp(stream) => stream.$method($($arg),*),
        }
    };
}

impl Stream {
    fn connect(endpoint: &Endpoint) -> io::Result<Self> {
        match endpoint {
            Endpoint::Unix(path) => UnixStream::connect(path).map(Self::Unix),
            Endpoint::Tcp(address) => TcpStream::connect(address).map(Self::Tcp),
        }
    }

    fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        stream_method!(self, set_read_timeout, timeout)
    }

    fn set_write_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        stream_method!(self, set_write_timeout, timeout)
    }

    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Unix(stream) => stream.try_clone().map(Self::Unix),
            Self::Tcp(stream) => stream.try_clone().map(Self::Tcp),
        }
    }

    fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        stream_method!(self, shutdown, how)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        stream_method!(self, read, buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stream_method!(self, write, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        stream_method!(self, flush)
    }
}

/// Reads and submits service files beneath a host-selected actor root.
pub struct Client {
    stream: Stream,
    next: u32,
}

/// Ends a client's connection from another thread, so a read parked at the
/// end of a stream returns with an error instead of waiting forever.
pub struct Interrupter(Stream);

/// A file held open on the connection, for reads that must share one open:
/// a growing file whose reader remembers where it is.
pub struct Fid(u32);

impl Interrupter {
    /// Closes the connection; every pending and future call on the client fails.
    pub fn interrupt(&self) {
        let _closed = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl Client {
    /// Bounds how long any one reply is waited for; none waits forever.
    ///
    /// # Errors
    /// Returns an error when the socket refuses the setting.
    pub fn set_reply_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// A handle that can end this connection from another thread.
    ///
    /// # Errors
    /// Returns an error when the socket cannot be duplicated.
    pub fn interrupter(&self) -> io::Result<Interrupter> {
        Ok(Interrupter(self.stream.try_clone()?))
    }
    /// Connects to a private server and selects the actor subtree.
    ///
    /// # Errors
    /// Returns socket or protocol errors.
    pub fn connect(socket: &Path, actor: &str) -> io::Result<Self> {
        let mut client = Self::version(socket)?;
        client.attach_as("")?;
        client.walk(0, 1, &[actor])?;
        client.next = 2;
        Ok(client)
    }
    /// Connects to a named socket and attaches at the actor `name` resolves
    /// to on the server.
    ///
    /// # Errors
    /// Returns socket or protocol errors, and the server's refusal when the
    /// name resolves to nothing.
    pub fn attach(socket: &Path, name: &str) -> io::Result<Self> {
        Self::attach_endpoint(&Endpoint::Unix(socket.to_path_buf()), name)
    }

    /// Connects to a named socket and attaches at the actor `name` resolves
    /// to on the server, bounding every socket read and write (including the
    /// initial `TVersion`, `TAttach`, and `TWalk` handshake) by `timeout`.
    ///
    /// # Errors
    /// Returns socket, timeout, or protocol errors, and the server's refusal
    /// when the name resolves to nothing.
    pub fn attach_with_timeout(
        socket: &Path,
        name: &str,
        timeout: std::time::Duration,
    ) -> io::Result<Self> {
        Self::attach_endpoint_with_timeout(
            &Endpoint::Unix(socket.to_path_buf()),
            name,
            Some(timeout),
        )
    }

    /// Attaches using the same codec over either transport.
    pub fn attach_endpoint(endpoint: &Endpoint, name: &str) -> io::Result<Self> {
        Self::attach_endpoint_with_timeout(endpoint, name, None)
    }

    /// Attaches with an optional per-reply timeout.
    pub fn attach_endpoint_with_timeout(
        endpoint: &Endpoint,
        name: &str,
        timeout: Option<std::time::Duration>,
    ) -> io::Result<Self> {
        let mut client = Self::version_with_timeout(endpoint, timeout)?;
        client.attach_as(name)?;
        client.walk(0, 1, &[])?;
        client.next = 2;
        Ok(client)
    }

    fn version(socket: &Path) -> io::Result<Self> {
        Self::version_with_timeout(&Endpoint::Unix(socket.to_path_buf()), None)
    }

    fn version_with_timeout(
        endpoint: &Endpoint,
        timeout: Option<std::time::Duration>,
    ) -> io::Result<Self> {
        let stream = Stream::connect(endpoint)?;
        if let Some(timeout) = timeout {
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
        }
        let mut client = Self { stream, next: 1 };
        client.exchange(FCall::TVersion {
            msize: 65536,
            version: "9P2000.L".into(),
        })?;
        Ok(client)
    }
    fn attach_as(&mut self, aname: &str) -> io::Result<()> {
        self.exchange(FCall::TAttach {
            fid: 0,
            afid: u32::MAX,
            uname: "host".into(),
            aname: aname.into(),
            n_uname: 0,
        })?;
        Ok(())
    }
    fn exchange(&mut self, body: FCall) -> io::Result<FCall> {
        let mut bytes = Vec::new();
        rs9p::serialize::write_msg(&mut bytes, &Msg { tag: 1, body }).map_err(io::Error::other)?;
        self.stream
            .write_all(&(bytes.len() as u32 + 4).to_le_bytes())?;
        self.stream.write_all(&bytes)?;
        let mut size = [0; 4];
        self.stream.read_exact(&mut size)?;
        let size = u32::from_le_bytes(size) as usize;
        if !(7..=65536).contains(&size) {
            return Err(io::Error::other("invalid 9P response length"));
        }
        let mut bytes = vec![0; size - 4];
        self.stream.read_exact(&mut bytes)?;
        let message = rs9p::serialize::read_msg(&mut bytes.as_slice()).map_err(io::Error::other)?;
        if let FCall::RlError { ecode } = message.body {
            return Err(decode_linux_errno(ecode));
        }
        Ok(message.body)
    }
    fn walk(&mut self, fid: u32, newfid: u32, names: &[&str]) -> io::Result<()> {
        let mut wnames = Vec::new();
        for name in names {
            wnames.push((*name).to_owned());
        }
        let reply = self.exchange(FCall::TWalk {
            fid,
            newfid,
            wnames,
        })?;
        let FCall::RWalk { wqids } = reply else {
            return Err(io::Error::other("expected 9P walk reply"));
        };
        if wqids.len() != names.len() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
    fn open(&mut self, path: &str, flags: u32) -> io::Result<u32> {
        let mut names = Vec::new();
        let path = path.trim_start_matches('/');
        // An empty path names the attach point itself.
        for name in path.split('/').filter(|_| !path.is_empty()) {
            if name.is_empty() || name == "." || name == ".." {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            names.push(name);
        }
        let fid = self.next;
        self.next += 1;
        self.walk(1, fid, &names)?;
        self.exchange(FCall::TlOpen { fid, flags })?;
        Ok(fid)
    }
    fn clunk(&mut self, fid: u32) {
        let _closed = self.exchange(FCall::TClunk { fid });
    }
    /// Opens `path` for reading and keeps it open until [`Client::close`].
    ///
    /// # Errors
    /// Returns path, transport, or open errors.
    pub fn open_for_reading(&mut self, path: &str) -> io::Result<Fid> {
        Ok(Fid(self.open(path, 0)?))
    }
    /// One read of an open file at `offset`, blocking when the file's
    /// reader has nothing there yet; empty at the end of the file.
    ///
    /// # Errors
    /// Returns transport or service errors.
    pub fn read_fid_at(&mut self, fid: &Fid, offset: u64) -> io::Result<Vec<u8>> {
        let reply = self.exchange(FCall::TRead {
            fid: fid.0,
            offset,
            count: 60000,
        })?;
        let FCall::RRead { data } = reply else {
            return Err(io::Error::other("expected 9P read reply"));
        };
        Ok(data.0)
    }
    /// Closes an open file.
    ///
    /// # Errors
    /// Returns transport errors.
    pub fn close(&mut self, fid: Fid) -> io::Result<()> {
        self.exchange(FCall::TClunk { fid: fid.0 })?;
        Ok(())
    }
    fn read_fid(&mut self, fid: u32) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        loop {
            let reply = self.exchange(FCall::TRead {
                fid,
                offset: bytes.len() as u64,
                count: 60000,
            })?;
            let FCall::RRead { data } = reply else {
                return Err(io::Error::other("expected 9P read reply"));
            };
            if data.0.is_empty() {
                break;
            }
            bytes.extend(data.0);
        }
        Ok(bytes)
    }
    fn write_fid(&mut self, fid: u32, bytes: &[u8]) -> io::Result<()> {
        let mut offset = 0;
        for chunk in bytes.chunks(60000) {
            let reply = self.exchange(FCall::TWrite {
                fid,
                offset,
                data: Data(chunk.to_vec()),
            })?;
            let FCall::RWrite { count } = reply else {
                return Err(io::Error::other("expected 9P write reply"));
            };
            if count as usize != chunk.len() {
                return Err(io::ErrorKind::WriteZero.into());
            }
            offset += u64::from(count);
        }
        Ok(())
    }
    /// Reads a bounded chunk without buffering the entire result.
    ///
    /// # Errors
    /// Returns path, transport, or service errors.
    pub fn read_at(&mut self, path: &str, offset: u64) -> io::Result<Vec<u8>> {
        let fid = self.open(path, 0)?;
        let reply = self.exchange(FCall::TRead {
            fid,
            offset,
            count: 60000,
        });
        self.clunk(fid);
        let FCall::RRead { data } = reply? else {
            return Err(io::Error::other("expected 9P read reply"));
        };
        Ok(data.0)
    }

    /// Reads a file through EOF, blocking when the service requires it.
    ///
    /// # Errors
    /// Returns path, transport, or service errors.
    pub fn read(&mut self, path: &str) -> io::Result<Vec<u8>> {
        let fid = self.open(path, 0)?;
        let bytes = self.read_fid(fid);
        self.clunk(fid);
        bytes
    }
    /// Writes a file, including invocation control files and mutable files.
    ///
    /// Opens with `O_WRONLY | O_TRUNC` so overwriting a mutable file replaces
    /// its full contents and surfaces any validation error raised on clunk.
    ///
    /// # Errors
    /// Returns path, transport, validation, or service errors.
    pub fn write(&mut self, path: &str, bytes: &[u8]) -> io::Result<()> {
        let fid = self.open(path, 1 | 0o1000)?;
        let written = self.write_fid(fid, bytes);
        let closed = self.exchange(FCall::TClunk { fid }).map(|_| ());
        written.and(closed)
    }
    /// Writes one complete line to a control file and returns its reply.
    ///
    /// # Errors
    /// Returns path, transport, or control errors; a refused line's error
    /// carries the text the control file gave for refusing it.
    pub fn call(&mut self, path: &str, line: &[u8]) -> io::Result<Vec<u8>> {
        let fid = self.open(path, 2)?;
        let reply = match self.write_fid(fid, line) {
            Ok(()) => self.read_fid(fid),
            Err(error) => Err(match self.read_fid(fid) {
                Ok(text) if !text.is_empty() => io::Error::new(
                    error.kind(),
                    String::from_utf8_lossy(&text).trim_end().to_owned(),
                ),
                _no_text => error,
            }),
        };
        self.clunk(fid);
        reply
    }
    /// Returns the permission and type bits of `path`: a directory, a file
    /// only to read, or a file that also takes writes.
    ///
    /// # Errors
    /// Returns path or transport errors.
    pub fn mode(&mut self, path: &str) -> io::Result<u32> {
        Ok(self.getattr(path, GetAttrMask::MODE)?.mode)
    }

    /// Returns the reported byte size of `path`.
    ///
    /// # Errors
    /// Returns path or transport errors.
    pub fn size(&mut self, path: &str) -> io::Result<u64> {
        Ok(self.getattr(path, GetAttrMask::SIZE)?.size)
    }

    /// Returns the mode bits and reported byte size of `path` in one RPC.
    ///
    /// # Errors
    /// Returns path or transport errors.
    pub fn mode_and_size(&mut self, path: &str) -> io::Result<(u32, u64)> {
        let stat = self.getattr(path, GetAttrMask::MODE | GetAttrMask::SIZE)?;
        Ok((stat.mode, stat.size))
    }

    fn getattr(&mut self, path: &str, req_mask: GetAttrMask) -> io::Result<rs9p::Stat> {
        let mut names = Vec::new();
        for name in path.trim_start_matches('/').split('/') {
            if name == "." || name == ".." {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if !name.is_empty() {
                names.push(name);
            }
        }
        let fid = self.next;
        self.next += 1;
        self.walk(1, fid, &names)?;
        let reply = self.exchange(FCall::TGetAttr { fid, req_mask });
        self.clunk(fid);
        let FCall::RGetAttr { stat, .. } = reply? else {
            return Err(io::Error::other("expected 9P getattr reply"));
        };
        Ok(stat)
    }
    /// Lists a directory's entry names in listing order.
    ///
    /// # Errors
    /// Returns path or transport errors.
    pub fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        let fid = self.open(path, 0o200000)?;
        let names = self.list_fid(fid);
        self.clunk(fid);
        names
    }
    fn list_fid(&mut self, fid: u32) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut offset = 0;
        loop {
            let reply = self.exchange(FCall::TReadDir {
                fid,
                offset,
                count: 60000,
            })?;
            let FCall::RReadDir { data } = reply else {
                return Err(io::Error::other("expected 9P readdir reply"));
            };
            if data.data().is_empty() {
                return Ok(names);
            }
            for entry in data.data() {
                offset = entry.offset;
                if entry.name != "." && entry.name != ".." {
                    names.push(entry.name.clone());
                }
            }
        }
    }
    /// Reads a typed action's live [`crate::ActionSpec`] from
    /// `<protocol_path>/action.json`.
    ///
    /// # Errors
    /// Returns path, transport, or JSON decode errors.
    pub fn describe_action(&mut self, protocol_path: &str) -> io::Result<crate::ActionSpec> {
        let path = format!("{}/action.json", protocol_path.trim_end_matches('/'));
        let bytes = self.read(&path)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    /// Submits a typed [`crate::ActionRequest`] to `<protocol_path>/call`
    /// and returns the structured [`crate::ActionReply`].
    ///
    /// # Errors
    /// Returns path, transport, or JSON framing errors. Semantic refusals are
    /// returned inside [`crate::ActionReply::Refused`].
    pub fn invoke_action(
        &mut self,
        protocol_path: &str,
        request: &crate::ActionRequest,
    ) -> io::Result<crate::ActionReply> {
        let mut frame = serde_json::to_vec(request).map_err(io::Error::other)?;
        frame.push(b'\n');
        let path = format!("{}/call", protocol_path.trim_end_matches('/'));
        let bytes = self.call(&path, &frame)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    /// Lists canonical [`crate::ActionId`]s mounted under `/.actions`.
    ///
    /// # Errors
    /// Returns path or transport errors.
    pub fn list_actions(&mut self) -> io::Result<Vec<crate::ActionId>> {
        let mut ids = Vec::new();
        let groups = match self.list(".actions") {
            Ok(groups) => groups,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ids),
            Err(error) => return Err(error),
        };
        for group in groups {
            if group == "help" {
                continue;
            }
            let names = match self.list(&format!(".actions/{group}")) {
                Ok(names) => names,
                Err(_) => continue,
            };
            for name in names {
                if name == "help" {
                    continue;
                }
                if let Ok(id) = crate::ActionId::new(&group, &name) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }
}

/// Translates a Linux wire errno from `RlError` back into the host OS's
/// `io::Error` (avoiding macOS errno collisions for values > 10 such as
/// `EAGAIN(11)`, `ENOTEMPTY(39)`, and `EOPNOTSUPP(95)`).
fn decode_linux_errno(ecode: u32) -> io::Error {
    let host_errno = match ecode {
        11 => rs9p::errno::EAGAIN as i32,
        39 => rs9p::errno::ENOTEMPTY as i32,
        95 => rs9p::errno::EOPNOTSUPP as i32,
        other => other as i32,
    };
    io::Error::from_raw_os_error(host_errno)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    use super::{Client, decode_linux_errno};

    #[test]
    fn linux_wire_errnos_map_to_host_io_error_kinds() {
        assert_eq!(decode_linux_errno(11).kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            decode_linux_errno(39).kind(),
            io::ErrorKind::DirectoryNotEmpty
        );
        assert_eq!(decode_linux_errno(95).kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn attach_with_timeout_bounds_unresponsive_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hung.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let _server = std::thread::spawn(move || {
            let _accepted = listener.accept();
            std::thread::sleep(Duration::from_secs(2));
        });
        let started = Instant::now();
        let err = match Client::attach_with_timeout(&socket, "", Duration::from_millis(80)) {
            Ok(_) => panic!("unresponsive server should time out"),
            Err(err) => err,
        };
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "unexpected error kind: {err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}

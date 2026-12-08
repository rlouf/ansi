//! 9P entry traits and observable host-owned invocation state.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

/// A directory whose children the host names on demand, so a subtree can
/// follow host state that changes after the mount: sessions that appear,
/// finish, or disappear.
///
/// Children are materialized as they are walked or listed, and a child's
/// entry is refreshed on every walk, so a view always reads the present.
pub trait Listing: Send + Sync {
    /// Every child by name, in listing order.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot enumerate the directory.
    fn entries(&self) -> io::Result<Vec<(String, Entry)>>;
    /// One child by name, or none when there is no such child now.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot resolve the name.
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>>;
}

/// A read-only file whose bytes are computed when it is opened.
pub trait View: Send + Sync {
    /// The bytes one open of the file reads.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot produce the document.
    fn read(&self) -> io::Result<Vec<u8>>;
}

/// A file that grows while it is open: a log whose bytes at an offset never
/// change once written, and whose end a reader may wait at until more
/// arrives. An append-only journal served this way needs no subscription:
/// the read offset is the position, and a read past the end parks.
pub trait Stream: Send + Sync {
    /// Starts one reader for one open of the file; what it remembers
    /// between reads is its own.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot open the stream now.
    fn open(&self) -> io::Result<Box<dyn Reader>>;

    /// Starts one reader for a client whose trust is known: `trusted` is
    /// `true` on the named runtime socket and `false` for a guest or a leased
    /// shell on the private socket. A stream that serves both alike need not
    /// implement this.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot open the stream now.
    fn open_with_trust(&self, _trusted: bool) -> io::Result<Box<dyn Reader>> {
        self.open()
    }
}

/// One open of a [`Stream`].
pub trait Reader: Send {
    /// The bytes a read at `offset` yields now, at most `count` of them.
    /// `Some` of an empty vector is the end of the file; `None` means
    /// nothing is there yet and the read should wait for [`Reader::wake`]
    /// before asking again.
    ///
    /// # Errors
    ///
    /// Returns an error when the host cannot read the position.
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>>;
    /// The signal that fires when a waiting read should try again.
    fn wake(&self) -> Wake;
}

/// Wakes every read parked at the end of a stream.
///
/// # Examples
///
/// ```
/// let wake = ansi_ninep::Wake::new();
/// wake.wake();
/// ```
#[derive(Clone, Default)]
pub struct Wake(Arc<tokio::sync::Notify>);

impl Wake {
    /// A signal nobody waits on yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Lets every parked read try again.
    pub fn wake(&self) {
        self.0.notify_waiters();
    }
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.0.notified()
    }
}

/// A file that acts on each complete line written to it and answers the
/// reads that follow the write with the reply the line produced.
pub trait Control: Send + Sync {
    /// Acts on one complete line and returns the reply readable afterwards.
    ///
    /// # Errors
    ///
    /// Returns an error when the line is malformed or the action is refused;
    /// the write fails and the client reads nothing.
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>>;

    /// Acts on one complete line with caller trust context (`trusted = true`
    /// for clients on the named runtime socket, `false` for untrusted guests
    /// or leased shells on the private socket).
    ///
    /// # Errors
    ///
    /// Returns an error when the line is malformed or the action is refused.
    fn write_with_trust(&self, line: &[u8], _trusted: bool) -> io::Result<Vec<u8>> {
        self.write(line)
    }
}

/// A readable and writable regular file whose writes are validated and
/// committed atomically by the host on flush or close.
pub trait MutableFile: Send + Sync {
    /// Returns the file's current bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read.
    fn read(&self) -> io::Result<Vec<u8>>;

    /// Validates and commits the complete new file contents atomically.
    ///
    /// # Errors
    ///
    /// Returns an error when validation fails or the file cannot be written.
    fn write_all(&self, bytes: &[u8]) -> io::Result<()>;

    /// Returns the Unix permission bits (`0o644` by default).
    fn mode(&self) -> u32 {
        0o644
    }

    /// Updates Unix permission bits when requested via `chmod`.
    ///
    /// # Errors
    ///
    /// Returns an error when the mode change is rejected or fails.
    fn set_mode(&self, _mode: u32) -> io::Result<()> {
        Ok(())
    }
}

/// A dynamic directory that also supports creating files, creating
/// subdirectories, and removing entries.
pub trait MutableDirectory: Listing {
    /// Creates a new empty file in this directory and returns its handle.
    ///
    /// # Errors
    ///
    /// Returns an error when the name is invalid, creation is forbidden, or
    /// the entry cannot be created.
    fn create_file(&self, name: &str, mode: u32) -> io::Result<Arc<dyn MutableFile>>;

    /// Creates a new subdirectory in this directory and returns its handle.
    ///
    /// # Errors
    ///
    /// Returns an error when subdirectories are forbidden, the name is invalid,
    /// or the directory cannot be created.
    fn create_dir(&self, name: &str) -> io::Result<Arc<dyn MutableDirectory>>;

    /// Removes a file or empty directory from this directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry does not exist, is not removable, or is
    /// a non-empty directory.
    fn unlink(&self, name: &str, is_dir: bool) -> io::Result<()>;
}

/// One entry a [`Listing`] may name.
#[derive(Clone)]
pub enum Entry {
    /// A directory whose children are named on demand.
    Directory(Arc<dyn Listing>),
    /// A mutable directory whose children can be created or removed.
    MutableDirectory(Arc<dyn MutableDirectory>),
    /// A read-only regular file (`0o444`) with fixed bytes and exact `stat` size.
    File(Arc<[u8]>),
    /// A read-only file computed on open.
    View(Arc<dyn View>),
    /// A readable and writable file committed atomically on flush or close.
    MutableFile(Arc<dyn MutableFile>),
    /// A read-only executable file (`0o555`) with fixed bytes.
    Executable(Arc<[u8]>),
    /// A growing file whose reads may wait at its end.
    Stream(Arc<dyn Stream>),
    /// A file that acts on complete written lines.
    Control(Arc<dyn Control>),
}

/// Holds a host-owned invocation's observable state without scheduling execution.
pub struct Invocation {
    id: String,
    input_id: Option<String>,
    input: Vec<u8>,
    state: Mutex<crate::action::InvocationState>,
    status: Mutex<Vec<u8>>,
    result: Mutex<Option<Arc<Vec<u8>>>>,
    wake: Wake,
    cancelled: Arc<AtomicBool>,
}

impl Invocation {
    /// Creates an unfinished invocation with an immutable input document.
    ///
    /// # Examples
    ///
    /// ```
    /// let call = ansi_ninep::Invocation::new("42", serde_json::json!({"query":"9P"}));
    /// assert_eq!(call.id(), "42");
    /// ```
    pub fn new(id: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            input_id: None,
            input: document(&input),
            state: Mutex::new(crate::action::InvocationState::Running),
            status: Mutex::new(document(&json!({"state":"running"}))),
            result: Mutex::new(None),
            wake: Wake::new(),
            cancelled: Arc::default(),
        }
    }

    /// Attaches the content-addressed digest of the canonical input document.
    #[must_use]
    pub fn with_input_id(mut self, input_id: impl Into<String>) -> Self {
        self.input_id = Some(input_id.into());
        self
    }

    /// Returns the stable action-local identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the content-addressed digest of the canonical input when known.
    pub fn input_id(&self) -> Option<&str> {
        self.input_id.as_deref()
    }

    /// Returns the current lifecycle state of this invocation.
    pub fn state(&self) -> crate::action::InvocationState {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reports whether this invocation has reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        self.state() != crate::action::InvocationState::Running
    }

    /// Returns the cancellation flag polled by the host's executor.
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Publishes a terminal result after the host has retained it durably.
    pub fn finish(&self, result: Value, state: &str) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) =
            crate::action::InvocationState::from_label(state);
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) =
            document(&json!({"state":state}));
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Arc::new(document(&result)));
        self.wake.wake();
    }

    /// Requests cancellation of this invocation.
    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Returns a 9P directory entry exposing `input`, `status`, blocking
    /// `result`, and `ctl` for this invocation.
    #[must_use]
    pub fn as_entry(self: &Arc<Self>) -> Entry {
        crate::action::invocation_entry(Arc::clone(self))
    }

    pub(crate) fn input(&self) -> Vec<u8> {
        self.input.clone()
    }

    pub(crate) fn status(&self) -> Vec<u8> {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn current_result(&self) -> Option<Arc<Vec<u8>>> {
        self.result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn wake(&self) -> Wake {
        self.wake.clone()
    }
}

fn document(value: &Value) -> Vec<u8> {
    format!("{value}\n").into_bytes()
}

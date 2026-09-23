use std::io;
use std::sync::Arc;

/// Identifies accepted work independently of an open file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(pub String);

/// Observes work owned by a service's runtime.
///
/// Dropping this observer must not cancel work. Implementations return only
/// committed outcomes; request identity and recovery belong to the runtime.
pub trait Request: Send {
    /// Returns the retained identity of the accepted request.
    fn id(&self) -> &RequestId;

    /// Returns immutable reply bytes, or `None` while execution is pending.
    ///
    /// # Errors
    ///
    /// Returns an error when the operation failed. A transient lack of a
    /// committed result is represented by `None`, not an error.
    fn poll(&mut self) -> io::Result<Option<Arc<[u8]>>>;
}

/// Defines one mountable operation's documentation and execution binding.
///
/// A service validates its own input and the scope of its mounted capability.
/// It does not implement buffering, read positions, or descriptor lifetimes.
pub trait Service: Send + Sync {
    /// Returns the operation's input and output documentation.
    fn help(&self) -> &str;

    /// Validates and accepts one complete request into the owning runtime.
    ///
    /// Success means the runtime owns the work independently of the returned
    /// observer. Durable services must retain acceptance before returning.
    /// Client retry keys and result recovery are operation-specific for now.
    ///
    /// # Errors
    ///
    /// Returns an error when validation or acceptance fails. An ambiguous
    /// storage failure must be resolved through the runtime's retry identity;
    /// the filesystem never automatically resubmits a failed acceptance.
    fn submit(&self, input: &[u8]) -> io::Result<Box<dyn Request>>;
}

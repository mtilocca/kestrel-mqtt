//! The seam for `$CONTROL` (ADR-071, ADR-080): the connection knows *that* a
//! PUBLISH to `$CONTROL` is a command, never to be routed; `kestrel-broker`
//! knows what the commands do. Same pattern as [`crate::Authenticator`].

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use kestrel_codec::ReasonCode;
use kestrel_core::Principal;

/// One accepted admin request.
pub struct ControlRequest {
    /// Who asks (already allowed by the ACL to publish to `topic`).
    pub principal: Principal,
    /// The full command topic.
    pub topic: String,
    /// The parameters. **May hold a password: never log it.**
    pub payload: Bytes,
    /// The largest reply payload this client accepts (its Maximum Packet
    /// Size, less the reply's own headers).
    pub max_reply_bytes: usize,
}

// Hand-written so the payload can't reach a log line through `{:?}`.
impl fmt::Debug for ControlRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlRequest")
            .field("principal", &self.principal)
            .field("payload_len", &self.payload.len())
            .finish_non_exhaustive()
    }
}

/// The reply payload, on the heap because a `dyn` trait method can't return
/// an `async` block's anonymous type (see `AuthFuture`).
pub type ControlFuture<'a> = Pin<Box<dyn Future<Output = Vec<u8>> + Send + 'a>>;

/// Runs `$CONTROL` commands.
pub trait ControlHandler: fmt::Debug + Send + Sync + 'static {
    /// May this PUBLISH be run as a command? Checked before PUBACK / PUBREC,
    /// after the ACL; the error is that acknowledgement's reason code.
    /// Cheap and non-blocking.
    fn check(
        &self,
        principal: &Principal,
        topic: &str,
        response_topic: Option<&str>,
    ) -> Result<(), ReasonCode>;

    /// Runs the command and returns the reply payload.
    fn run(&self, request: ControlRequest) -> ControlFuture<'_>;
}

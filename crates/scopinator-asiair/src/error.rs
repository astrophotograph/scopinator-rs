//! Errors of the ASIAIR protocol crate.

use std::time::Duration;

/// What can go wrong talking to an ASIAIR.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AsiairError {
    /// The socket could not be opened, or failed while in use.
    #[error("connection to the ASIAIR failed: {0}")]
    Connection(#[from] std::io::Error),

    /// The ASIAIR answered a request with an error: its numeric code and
    /// its own text, e.g. 103 `method not found`.
    #[error("the ASIAIR refused the request: {message} (code {code})")]
    Device { code: i64, message: String },

    /// The ASIAIR did not accept the interoperability key: it gave no
    /// challenge, refused the signature, or still reports the connection as
    /// unverified. Trying again with the same key will not help.
    #[error("the ASIAIR did not accept the interoperability key: {0}")]
    AuthFailed(String),

    /// No reply came in time. On the main service (port 4700) this is also
    /// what an unverified connection looks like: the ASIAIR drops such
    /// requests without a word.
    #[error("no reply to `{method}` within {after:?}")]
    Timeout { method: String, after: Duration },

    /// The connection is down (and being re-established, unless it was shut
    /// down). A request that was waiting for its reply when the connection
    /// went down fails with this too: whether the ASIAIR acted on it is not
    /// known.
    #[error("not connected to the ASIAIR")]
    Disconnected,

    /// The image service has no frame to give: its reply was the text
    /// `there is no image now`. That is the answer before the first
    /// exposure, and also, for as long as it lasts, after a capture was
    /// abandoned without `stop_exposure`.
    #[error("the ASIAIR has no image now (send stop_exposure if a capture was abandoned)")]
    NoImage,

    /// The image service answered a request with some other error text.
    #[error("the ASIAIR refused the image request: {0}")]
    ImageRequest(String),

    /// What the image service sent is not usable: a bad header, a payload
    /// over the size limit, an archive that does not open.
    #[error("unusable reply from the ASIAIR's image service: {0}")]
    ImagePayload(String),

    /// The ASIAIR sent a line longer than a message can be.
    #[error("the ASIAIR sent a line of more than {limit} bytes")]
    LineTooLong { limit: usize },
}

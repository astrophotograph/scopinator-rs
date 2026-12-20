//! Errors of the ASIAIR protocol crate.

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
}

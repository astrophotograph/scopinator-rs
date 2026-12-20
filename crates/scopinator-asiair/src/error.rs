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

    /// A reply did not have the shape the method is known to answer with.
    #[error("unexpected reply to `{method}`: {reply}")]
    UnexpectedReply { method: String, reply: String },

    /// A value was refused here, before anything was sent: a coordinate out
    /// of range or not finite, say.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// The ASIAIR sent a line longer than a message can be.
    #[error("the ASIAIR sent a line of more than {limit} bytes")]
    LineTooLong { limit: usize },
}

impl AsiairError {
    /// The ASIAIR's error code, when this is an answer from the ASIAIR.
    pub fn device_code(&self) -> Option<AirErrorCode> {
        match self {
            Self::Device { code, .. } => Some(AirErrorCode::from_code(*code)),
            _ => None,
        }
    }
}

/// The numeric codes the ASIAIR answers a refused request with, as far as
/// they have been seen (firmware 43.97).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AirErrorCode {
    /// 102: the wrapping of the params is right, their fields are not.
    InvalidParams,
    /// 103: no such method on this service. Mount and guiding methods are
    /// on port 4400, the rest on 4700.
    MethodNotFound,
    /// 104: the param should have been an integer.
    ExpectedInt,
    /// 105: the param should have been a string.
    ExpectedString,
    /// 107: the param should have been a bare object, not a list.
    ExpectedObject,
    /// 108: the param should have been a float.
    ExpectedFloat,
    /// 109: a value of the right type that the method does not take.
    UnexpectedParam,
    /// 206: a capture is under way.
    CaptureActive,
    /// 207: `fail to operate`. Often passes on a second attempt.
    FailToOperate,
    /// 238: the exposure failed.
    ExposureFailed,
    /// 268: another operation (a slew, say) is still in progress.
    OperationInProgress,
    /// 300: `internal error`. A mount that refuses every goto answers this.
    InternalError,
    /// 318: the device the method is for is not connected.
    DeviceNotConnected,
    /// 524: seen for `open_focuser` given a name; it takes the id.
    WrongDeviceArgument,
    /// A code not listed here.
    Other(i64),
}

impl AirErrorCode {
    pub fn from_code(code: i64) -> Self {
        match code {
            102 => Self::InvalidParams,
            103 => Self::MethodNotFound,
            104 => Self::ExpectedInt,
            105 => Self::ExpectedString,
            107 => Self::ExpectedObject,
            108 => Self::ExpectedFloat,
            109 => Self::UnexpectedParam,
            206 => Self::CaptureActive,
            207 => Self::FailToOperate,
            238 => Self::ExposureFailed,
            268 => Self::OperationInProgress,
            300 => Self::InternalError,
            318 => Self::DeviceNotConnected,
            524 => Self::WrongDeviceArgument,
            other => Self::Other(other),
        }
    }

    pub fn code(self) -> i64 {
        match self {
            Self::InvalidParams => 102,
            Self::MethodNotFound => 103,
            Self::ExpectedInt => 104,
            Self::ExpectedString => 105,
            Self::ExpectedObject => 107,
            Self::ExpectedFloat => 108,
            Self::UnexpectedParam => 109,
            Self::CaptureActive => 206,
            Self::FailToOperate => 207,
            Self::ExposureFailed => 238,
            Self::OperationInProgress => 268,
            Self::InternalError => 300,
            Self::DeviceNotConnected => 318,
            Self::WrongDeviceArgument => 524,
            Self::Other(code) => code,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_maps_to_its_name_and_back() {
        for code in 0..600 {
            assert_eq!(AirErrorCode::from_code(code).code(), code);
        }
        assert_eq!(AirErrorCode::from_code(103), AirErrorCode::MethodNotFound);
        assert_eq!(
            AirErrorCode::from_code(268),
            AirErrorCode::OperationInProgress
        );
        assert_eq!(AirErrorCode::from_code(999), AirErrorCode::Other(999));
    }

    #[test]
    fn only_an_answer_from_the_asiair_has_a_code() {
        let refused = AsiairError::Device {
            code: 318,
            message: "device not connected".into(),
        };
        assert_eq!(
            refused.device_code(),
            Some(AirErrorCode::DeviceNotConnected)
        );
        assert_eq!(AsiairError::Disconnected.device_code(), None);
    }
}

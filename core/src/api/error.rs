//! What can go wrong asking a chain service, by who is at fault.

/// A request to a chain service that did not produce a usable answer.
///
/// The variant says what a caller can do about it: `Transport` and `Status`
/// may succeed on another endpoint or later, `Decode` means the service is not
/// speaking the contract this adapter implements, `Rejected` is the service's
/// considered answer, `WrongNetwork` is an endpoint that named another
/// network than the one it is configured for, and `NoEndpoint` and
/// `InvalidInput` never left the device.
///
/// Each holds its text as it came, which an adapter may read; what is shown
/// of it, a service's words included, goes through [`shown`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    /// No answer: connection, TLS, proxy, timeout, the kill switch, or every
    /// retry spent on 429 and 5xx.
    #[error("{}", shown(.0))]
    Transport(String),
    /// The service answered with a non-success status.
    #[error("HTTP {status}: {}", quoted(body))]
    Status { status: u16, body: String },
    /// The answer did not have the shape this adapter expects.
    #[error("{}", shown(.0))]
    Decode(String),
    /// The service understood the request and refused it: an RPC error
    /// object, a rejected broadcast, an unknown account.
    #[error("{}", shown(.0))]
    Rejected(String),
    /// The endpoint answered its network check as another network.
    #[error("{}", shown(.0))]
    WrongNetwork(String),
    /// Nothing to ask: no endpoint serves this request. Missing
    /// configuration, which adding an endpoint mends, and no provider's
    /// failure.
    #[error("No endpoint serves this request. Add one for this network.")]
    NoEndpoint,
    /// The request cannot be formed from what the caller supplied.
    #[error("{}", shown(.0))]
    InvalidInput(String),
}

/// The most characters of an error's text that are shown.
const SHOWN_CHARS: usize = 600;

/// The most characters of a service's refusal that are quoted.
const QUOTED_CHARS: usize = 300;

/// `text` on one line of at most [`SHOWN_CHARS`] characters.
fn shown(text: &str) -> String {
    one_line(text, SHOWN_CHARS)
}

/// A service's own words, in quotation marks so they do not read as the
/// wallet's; a quotation mark in them is written as an apostrophe, so they
/// cannot close it.
fn quoted(body: &str) -> String {
    let text = one_line(body, QUOTED_CHARS).replace('"', "'");
    if text.is_empty() {
        "no reason given".into()
    } else {
        format!("\"{text}\"")
    }
}

/// `text` with each run of whitespace and control characters as one space,
/// without the characters that are invisible or reorder what surrounds
/// them, and cut with an ellipsis past `limit` characters.
fn one_line(text: &str, limit: usize) -> String {
    let mut line = String::new();
    let mut length = 0;
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            gap = length > 0;
            continue;
        }
        if matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}'
        ) {
            continue;
        }
        if length + usize::from(gap) >= limit {
            line.push('…');
            break;
        }
        if gap {
            line.push(' ');
            length += 1;
            gap = false;
        }
        line.push(c);
        length += 1;
    }
    line
}

impl ApiError {
    pub(crate) fn decode(message: impl std::fmt::Display) -> Self {
        Self::Decode(message.to_string())
    }

    pub(crate) fn rejected(message: impl std::fmt::Display) -> Self {
        Self::Rejected(message.to_string())
    }

    pub(crate) fn invalid(message: impl std::fmt::Display) -> Self {
        Self::InvalidInput(message.to_string())
    }

    pub(crate) fn wrong_network(message: impl std::fmt::Display) -> Self {
        Self::WrongNetwork(message.to_string())
    }

    /// Whether another endpoint, or the same one later, might answer.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Status { status, .. } => *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::Decode(format!("json decode: {error}"))
    }
}

impl From<hex::FromHexError> for ApiError {
    fn from(error: hex::FromHexError) -> Self {
        Self::Decode(format!("hex decode: {error}"))
    }
}

/// A field the answer should have carried and did not.
pub(crate) trait OrDecode<T> {
    fn or_decode(self, what: &str) -> Result<T, ApiError>;
}

impl<T> OrDecode<T> for Option<T> {
    fn or_decode(self, what: &str) -> Result<T, ApiError> {
        self.ok_or_else(|| ApiError::Decode(what.to_string()))
    }
}

impl From<ApiError> for crate::error::SpectraBridgeError {
    fn from(error: ApiError) -> Self {
        let message = error.to_string();
        match error {
            ApiError::Transport(_) => Self::Network { reason: message },
            ApiError::Status { .. } if error.is_transient() => Self::Network { reason: message },
            ApiError::Decode(_) => Self::Decode { reason: message },
            ApiError::InvalidInput(_) | ApiError::WrongNetwork(_) | ApiError::NoEndpoint => {
                Self::InvalidInput {
                    reason: message.into(),
                }
            }
            ApiError::Status { .. } | ApiError::Rejected(_) => Self::Failure {
                reason: message.into(),
            },
        }
    }
}

#[cfg(test)]
#[path = "tests/error.rs"]
mod tests;

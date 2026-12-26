//! The seam to the network. The host implements [`Transport`]; this crate never does.

use std::io::Read;

use zeroize::Zeroizing;

/// The cap on every response body except those below.
pub const DEFAULT_RESPONSE_BYTES: u64 = 1024 * 1024;
/// The cap on a response that may carry a page of the log: a pull, and a push answered with
/// `HeadMismatch`. A client limit; the protocol sets none (7.2 leaves page size to the server).
pub const PAGE_RESPONSE_BYTES: u64 = 48 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A device credential. No `Clone`, `Display` or `Serialize`; `Debug` is fixed text and the bytes
/// are zeroed on drop.
pub struct Credential(Zeroizing<String>);

impl Credential {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credential([redacted])")
    }
}

/// One request.
pub struct Request<'a> {
    pub method: Method,
    /// Relative to the base URL, starting with `/`, and possibly carrying a query.
    pub path: &'a str,
    /// Sent as `Authorization: Bearer`, and nowhere else.
    pub bearer: Option<&'a str>,
    /// Further headers to send. Never a credential.
    pub headers: &'a [(&'a str, &'a str)],
    /// A JSON body, sent as `application/json`.
    pub body: Option<&'a [u8]>,
    /// The body cap for a response of the given status. The transport may reject a declared
    /// whole length above this cap before any body reads. The client enforces the actual cap.
    pub response_cap: fn(u16) -> u64,
}

impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("body_len", &self.body.map(<[u8]>::len))
            .finish_non_exhaustive()
    }
}

/// Response headers and the unread body, whatever the status.
pub struct Response<'a> {
    pub status: u16,
    /// The `Retry-After` header in seconds, when present and numeric.
    pub retry_after: Option<u64>,
    /// The client owns reads. Dropping before EOF must abandon the body without draining it.
    pub body: Box<dyn Read + 'a>,
}

impl std::fmt::Debug for Response<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

/// Why there is no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// Nothing usable came back. The request may or may not have reached the server.
    #[error("no answer")]
    NoAnswer,
    /// The server answered with a body over the request's cap.
    #[error("response body too large")]
    ResponseTooLarge,
}

pub trait Transport {
    /// Send one request and return without consuming the body. A non-2xx status is a
    /// [`Response`], not an error. Redirects are not followed. The reader may borrow the
    /// transport, but not the request.
    ///
    /// # Errors
    /// A [`TransportError`].
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError>;
}

impl<T: Transport + ?Sized> Transport for &T {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        (**self).send(request)
    }
}

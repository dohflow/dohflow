//! Unread response seam for the object operations. The host supplies the transport.

use std::io::{self, Read};

use crate::{ClientError, Transport, TransportError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectMethod {
    Get,
    Put,
}

pub struct ObjectRequest<'a> {
    pub method: ObjectMethod,
    /// A relative path starting with `/`, with an optional query.
    pub path: &'a str,
    /// Sent only in the Authorization header.
    pub bearer: Option<&'a str>,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
}

impl std::fmt::Debug for ObjectRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectRequest")
            .field("method", &self.method)
            .field("body_len", &self.body.map(<[u8]>::len))
            .finish_non_exhaustive()
    }
}

pub struct ObjectResponse<'a> {
    pub status: u16,
    /// Retry-After in seconds, when present and numeric.
    pub retry_after: Option<u64>,
    pub declared_len: Option<u64>,
    /// Unread. Drop before EOF abandons the body, without draining it.
    pub body: Box<dyn Read + 'a>,
}

impl std::fmt::Debug for ObjectResponse<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectResponse")
            .field("status", &self.status)
            .field("retry_after", &self.retry_after)
            .field("declared_len", &self.declared_len)
            .finish_non_exhaustive()
    }
}

pub trait ObjectTransport: Transport {
    /// Send once, without following redirects; return the unread body for every HTTP status.
    /// PUT uses `application/octet-stream` and the exact Content-Length, never chunking. GET
    /// sends `Accept: application/octet-stream`. A failed body read is an error; EOF is not.
    /// The body can borrow the transport, not the request. The client applies the read cap.
    ///
    /// # Errors
    /// A [`TransportError`] if no response was obtained.
    fn open<'a>(
        &'a self,
        request: &ObjectRequest<'_>,
    ) -> Result<ObjectResponse<'a>, TransportError>;
}

pub(crate) struct BoundedObject<'a> {
    inner: Option<Box<dyn Read + 'a>>,
    cap: u64,
    remaining_declared: Option<u64>,
    drawn: u64,
    terminal_error: Option<ClientError>,
}

impl<'a> BoundedObject<'a> {
    pub(crate) fn new(body: Box<dyn Read + 'a>, cap: u64, declared: Option<u64>) -> Self {
        Self {
            inner: Some(body),
            cap,
            remaining_declared: declared,
            drawn: 0,
            terminal_error: None,
        }
    }

    fn fail(&mut self, error: ClientError) -> io::Result<usize> {
        self.inner = None;
        self.terminal_error = Some(error.clone());
        Err(io::Error::other(error))
    }

    pub(crate) fn collect(mut self) -> Result<Vec<u8>, ClientError> {
        let mut bytes = Vec::new();
        self.read_to_end(&mut bytes)
            .map_err(|_| self.terminal_error.unwrap_or(ClientError::LostAnswer))?;
        Ok(bytes)
    }
}

impl Read for BoundedObject<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Some(error) = &self.terminal_error {
            return Err(io::Error::other(error.clone()));
        }
        let Some(reader) = &mut self.inner else {
            return Ok(0);
        };
        let remaining = self.cap - self.drawn;
        let mut probe = [0; 1];
        let buf = if remaining == 0 {
            &mut probe[..]
        } else {
            let n = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(out.len());
            &mut out[..n]
        };
        let n = loop {
            match reader.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(n) if n <= buf.len() => break n,
                _ => return self.fail(ClientError::LostAnswer),
            }
        };
        if n == 0 {
            self.inner = None;
            return if self.remaining_declared.is_some_and(|n| n != 0) {
                self.fail(ClientError::LostAnswer)
            } else {
                Ok(0)
            };
        }
        if remaining == 0 {
            return self.fail(ClientError::ResponseTooLarge);
        }
        self.drawn += n as u64;
        if let Some(declared) = &mut self.remaining_declared {
            *declared = declared.saturating_sub(n as u64);
        }
        Ok(n)
    }
}

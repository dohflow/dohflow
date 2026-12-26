//! The HTTP seam. Everything network-shaped goes through [`Transport`], so every test runs on a
//! capturing fake; [`UreqTransport`] is the one real implementation (blocking `ureq` 3, rustls).
//!
//! The agent follows NO redirects (a followed redirect drops `Authorization` and turns a POST
//! into a GET, so a 3xx surfaces as itself), reads no proxy from the environment (a session
//! token must not ride through an ambient proxy), refuses plaintext by construction, and gives
//! up on a stalled peer after 60 seconds. A failure carries its CLASS only, never ureq's own
//! message, which can embed the URL.

use std::sync::OnceLock;
use std::time::Duration;

use zeroize::Zeroizing;

/// The default cap on a response body; a longer one is refused. Account answers are tiny, so the
/// limit is small on purpose, and a caller that expects more says so on that one request.
pub const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One request. The URL is complete and may carry a query, which never holds a secret; `bearer`
/// is the session token, sent only in `Authorization`; `json_body` is the whole body, when there
/// is one. `headers` are sent in addition to the transport's own and never carry a credential.
/// `response_cap` gives the largest body accepted for a response of a given status.
pub struct Request<'a> {
    pub method: Method,
    pub url: &'a str,
    pub bearer: Option<&'a str>,
    pub json_body: Option<&'a [u8]>,
    pub headers: &'a [(&'a str, &'a str)],
    pub response_cap: fn(u16) -> u64,
}

/// A completed HTTP exchange. Error statuses are returned as ordinary responses: the service puts
/// typed error codes in their bodies. `Debug` prints sizes, never bytes.
pub struct Response {
    pub status: u16,
    /// The `Retry-After` header as whole seconds, when present and numeric.
    pub retry_after_secs: Option<u64>,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Response {{ status: {}, body: [{} bytes] }}",
            self.status,
            self.body.len()
        )
    }
}

/// A transport-level failure (DNS, TLS, timeout, connect). A class only: never the URL.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("transport failure: {0}")]
pub struct TransportError(pub &'static str);

impl TransportError {
    /// The peer answered, but its body is longer than the request's `response_cap`. Unlike
    /// the other failures this one repeats on a resend, so a caller can tell it apart.
    pub const RESPONSE_TOO_LARGE: Self = Self("response body too large");
}

/// The crate's whole network surface.
pub trait Transport {
    /// # Errors
    /// [`TransportError`] on a network-level failure only; an HTTP error status is a `Response`.
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError>;
}

impl<T: Transport + ?Sized> Transport for &T {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        (**self).send(request)
    }
}

/// The real transport. The agent is built on first use and shared.
pub struct UreqTransport {
    agent: OnceLock<ureq::Agent>,
    https_only: bool,
}

impl UreqTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            agent: OnceLock::new(),
            https_only: true,
        }
    }

    fn agent(&self) -> &ureq::Agent {
        self.agent
            .get_or_init(|| ureq::Agent::new_with_config(agent_config(self.https_only)))
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

/// The agent's configuration, shared by production and the stub-server tests (which switch off
/// `https_only` only, because a local stub has no certificate).
fn agent_config(https_only: bool) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(60)))
        .https_only(https_only)
        .proxy(None)
        .build()
}

/// The failure class of a ureq error, and nothing else.
fn failure_class(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::HostNotFound => "Dns Failed",
        ureq::Error::ConnectionFailed => "Connection Failed",
        ureq::Error::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            "Connection Failed"
        }
        ureq::Error::BadUri(_) | ureq::Error::RequireHttpsOnly(_) => "Invalid URL",
        ureq::Error::Timeout(_) => "Timed Out",
        _ => "Network Error",
    }
}

/// Reads at most one byte past `max_bytes`, so an over-long body is refused without reading it out.
fn read_capped(reader: impl std::io::Read, max_bytes: u64) -> Result<Vec<u8>, TransportError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| TransportError("unreadable response body"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(TransportError::RESPONSE_TOO_LARGE);
    }
    Ok(bytes)
}

fn read_response(
    response: ureq::http::Response<ureq::Body>,
    response_cap: fn(u16) -> u64,
) -> Result<Response, TransportError> {
    let (parts, mut body) = response.into_parts();
    let retry_after_secs = parts
        .headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let status = parts.status.as_u16();
    let bytes = read_capped(body.as_reader(), response_cap(status))?;
    Ok(Response {
        status,
        retry_after_secs,
        body: bytes,
    })
}

impl Transport for UreqTransport {
    fn send(&self, request: &Request<'_>) -> Result<Response, TransportError> {
        let agent = self.agent();
        // The scratch string holds the token and is zeroed on drop. The copy ureq owns inside the
        // request is the accepted residual, as in the SimpleFIN transport.
        let authorization = request
            .bearer
            .map(|token| Zeroizing::new(format!("Bearer {token}")));
        let result = match request.method {
            Method::Get => {
                let mut call = agent.get(request.url).header("Accept", "application/json");
                if let Some(value) = &authorization {
                    call = call.header("Authorization", value.as_str());
                }
                for (name, value) in request.headers {
                    call = call.header(*name, *value);
                }
                call.call()
            }
            Method::Post => {
                let mut call = agent.post(request.url).header("Accept", "application/json");
                if let Some(value) = &authorization {
                    call = call.header("Authorization", value.as_str());
                }
                for (name, value) in request.headers {
                    call = call.header(*name, *value);
                }
                match request.json_body {
                    Some(body) => call.header("Content-Type", "application/json").send(body),
                    None => call.send_empty(),
                }
            }
        };
        match result {
            Ok(response) => read_response(response, request.response_cap),
            Err(error) => Err(TransportError(failure_class(&error))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::JoinHandle;

    #[test]
    fn response_debug_never_prints_the_body() {
        let response = Response {
            status: 200,
            retry_after_secs: None,
            body: b"{\"session\":\"hunter2-session\"}".to_vec(),
        };
        let shown = format!("{response:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert_eq!(shown, "Response { status: 200, body: [29 bytes] }");
    }

    #[test]
    fn the_real_transport_refuses_plaintext_without_connecting() {
        let transport = UreqTransport::new();
        let url = "http://127.0.0.1:9/v1/account";
        let result = transport.send(&Request {
            method: Method::Get,
            url,
            bearer: Some("tok-should-not-leave"),
            json_body: None,
            headers: &[],
            response_cap: |_| MAX_RESPONSE_BYTES,
        });
        assert_eq!(result.unwrap_err(), TransportError("Invalid URL"));
    }

    // A local stub for the wire-level properties. The production agent is https-only, so these
    // build the SAME configuration with https_only off; everything else is production.
    fn plain_http_transport() -> UreqTransport {
        UreqTransport {
            agent: OnceLock::new(),
            https_only: false,
        }
    }

    /// Serves one canned response and returns the raw request it received.
    fn one_shot(response: &'static str) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/auth/poll", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen);
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if seen.len() >= split + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
            drop(TcpStream::shutdown(&stream, std::net::Shutdown::Both));
            String::from_utf8_lossy(&seen).into_owned()
        });
        (url, handle)
    }

    #[test]
    fn failure_is_reported_as_a_class_and_never_as_ureqs_own_message() {
        assert_eq!(failure_class(&ureq::Error::HostNotFound), "Dns Failed");
        assert_eq!(
            failure_class(&ureq::Error::ConnectionFailed),
            "Connection Failed"
        );
        assert_eq!(
            failure_class(&ureq::Error::Timeout(ureq::Timeout::Global)),
            "Timed Out"
        );
        assert_eq!(
            failure_class(&ureq::Error::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            ))),
            "Connection Failed"
        );
        assert_eq!(
            failure_class(&ureq::Error::BadUri(
                "https://x/secret-in-the-url".to_owned()
            )),
            "Invalid URL"
        );
        assert_eq!(
            failure_class(&ureq::Error::TooManyRedirects),
            "Network Error"
        );
    }

    #[test]
    fn an_ambient_proxy_is_never_used() {
        // The environment is process-wide and the tests run in parallel, so this sets variables that
        // only a transport which READS the environment could be affected by; the real one never does
        // (`proxy(None)`), so no other test here can see them.
        // A proxy named in the environment would see the Authorization header. One listener plays
        // the proxy, another the service; the request must reach the service and never the proxy.
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
        ] {
            std::env::set_var(name, &proxy_url);
        }
        let (url, handle) = one_shot("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let result = plain_http_transport().send(&Request {
            method: Method::Get,
            url: &url,
            bearer: Some("tok-abc"),
            json_body: None,
            headers: &[],
            response_cap: |_| MAX_RESPONSE_BYTES,
        });
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
        ] {
            std::env::remove_var(name);
        }
        assert_eq!(result.unwrap().status, 204);
        assert!(proxy.accept().is_err(), "the proxy was contacted");
        handle.join().unwrap();
    }

    #[test]
    fn a_redirect_surfaces_as_itself_and_is_not_followed() {
        let (url, handle) = one_shot(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: 0\r\n\r\n",
        );
        let response = plain_http_transport()
            .send(&Request {
                method: Method::Post,
                url: &url,
                bearer: Some("tok-abc"),
                json_body: Some(b"{}"),
                headers: &[],
                response_cap: |_| MAX_RESPONSE_BYTES,
            })
            .unwrap();
        assert_eq!(response.status, 302);
        let seen = handle.join().unwrap();
        assert!(seen.starts_with("POST /v1/auth/poll"), "{seen}");
        assert!(seen.contains("authorization: Bearer tok-abc"), "{seen}");
        assert!(seen.contains("content-type: application/json"), "{seen}");
    }

    #[test]
    fn retry_after_is_read_as_whole_seconds_and_an_error_status_is_a_response() {
        let (url, handle) = one_shot(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 2\r\n\r\n{}",
        );
        let response = plain_http_transport()
            .send(&Request {
                method: Method::Get,
                url: &url,
                bearer: None,
                json_body: None,
                headers: &[],
                response_cap: |_| MAX_RESPONSE_BYTES,
            })
            .unwrap();
        assert_eq!(
            (response.status, response.retry_after_secs),
            (429, Some(3600))
        );
        assert_eq!(response.body, b"{}");
        handle.join().unwrap();
    }

    /// A 200 whose body is `length` bytes.
    fn sized(length: usize) -> &'static str {
        let text = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{}",
            "x".repeat(length)
        );
        Box::leak(text.into_boxed_str())
    }

    fn get_capped(url: &str, response_cap: fn(u16) -> u64) -> Result<Response, TransportError> {
        plain_http_transport().send(&Request {
            method: Method::Get,
            url,
            bearer: None,
            json_body: None,
            headers: &[],
            response_cap,
        })
    }

    #[test]
    fn a_body_over_the_cap_is_refused() {
        let over = usize::try_from(MAX_RESPONSE_BYTES).unwrap() + 1;
        let (url, handle) = one_shot(sized(over));
        let result = get_capped(&url, |_| MAX_RESPONSE_BYTES);
        assert_eq!(result.unwrap_err(), TransportError::RESPONSE_TOO_LARGE);
        let _ = handle.join();
    }

    #[test]
    fn the_cap_is_the_requests_own_and_is_inclusive() {
        // Above ureq's 10 MiB default for its own buffered readers, so a hidden limit would show.
        const LENGTH: usize = 11 * 1024 * 1024;
        let (url, handle) = one_shot(sized(LENGTH));
        let response = get_capped(&url, |_| LENGTH as u64).unwrap();
        assert_eq!(response.body.len(), LENGTH);
        let _ = handle.join();

        let (url, handle) = one_shot(sized(17));
        assert_eq!(
            get_capped(&url, |_| 16).unwrap_err(),
            TransportError::RESPONSE_TOO_LARGE
        );
        let _ = handle.join();
    }

    #[test]
    fn the_cap_is_chosen_by_the_status_received() {
        let (url, handle) = one_shot(sized(17));
        let result = get_capped(&url, |status| if status == 200 { 17 } else { 0 });
        assert_eq!(result.unwrap().body.len(), 17);
        let _ = handle.join();

        let (url, handle) = one_shot(sized(17));
        let result = get_capped(&url, |status| if status == 200 { 16 } else { 17 });
        assert_eq!(result.unwrap_err(), TransportError::RESPONSE_TOO_LARGE);
        let _ = handle.join();
    }

    /// A body of `left` bytes that counts what has been taken from it.
    struct Counting {
        left: usize,
        taken: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = buf.len().min(self.left);
            buf[..count].fill(b'x');
            self.left -= count;
            self.taken += count;
            Ok(count)
        }
    }

    #[test]
    fn an_over_long_body_is_read_one_byte_past_the_cap_and_no_further() {
        let mut body = Counting {
            left: 4 * 1024 * 1024,
            taken: 0,
        };
        assert_eq!(
            read_capped(&mut body, 1024).unwrap_err(),
            TransportError::RESPONSE_TOO_LARGE
        );
        assert_eq!(body.taken, 1025);
    }

    #[test]
    fn extra_headers_and_a_query_reach_the_wire_on_get_and_post() {
        for method in [Method::Get, Method::Post] {
            let (url, handle) = one_shot("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            let url = format!("{url}?after=41");
            plain_http_transport()
                .send(&Request {
                    method,
                    url: &url,
                    bearer: None,
                    json_body: None,
                    headers: &[("X-Example-Version", "1"), ("X-Example-Other", "two")],
                    response_cap: |_| MAX_RESPONSE_BYTES,
                })
                .unwrap();
            let seen = handle.join().unwrap();
            let lower = seen.to_ascii_lowercase();
            assert!(seen.contains("/v1/auth/poll?after=41 HTTP/1.1"), "{seen}");
            assert!(lower.contains("\r\nx-example-version: 1\r\n"), "{seen}");
            assert!(lower.contains("\r\nx-example-other: two\r\n"), "{seen}");
        }
    }
}

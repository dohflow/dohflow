//! The Sync wire client's way to the network (personal-cfo-elciw): `sync_client::Transport` over
//! the platform client's transport, under `/sync` on the pinned host.
//!
//! It adds the host and nothing else. The credential, headers, body and response cap pass through
//! as given, and a transport failure becomes one of the wire client's two. It reads no vault, holds
//! no vault id (one only passes through inside a path) and names no kernel type.
//!
//! SYNTHETIC ONLY. The platform client has already read the whole body, up to the request's cap,
//! before this hands it on as a reader. The wire client therefore does not control what is drawn
//! from the network, and nothing here is evidence for that. Do not wire this to a live service.

// Nothing calls this yet: the Sync worker that takes it is a later slice.
#![cfg_attr(not(test), allow(dead_code))]

use platform_client::{self as platform, PINNED_BASE};
use sync_client as sync;

/// A wire-client transport that sends through `T`.
pub(crate) struct SyncTransport<T: platform::Transport> {
    inner: T,
}

impl<T: platform::Transport> SyncTransport<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self { inner }
    }
}

impl<T: platform::Transport> sync::Transport for SyncTransport<T> {
    /// A path that could name another host or leave `/sync` is not sent, and is `NoAnswer`.
    fn send(
        &self,
        request: &sync::Request<'_>,
    ) -> Result<sync::Response<'_>, sync::TransportError> {
        if !stays_under_base(request.path) {
            return Err(sync::TransportError::NoAnswer);
        }
        // `PINNED_BASE` is https, so every URL built here is.
        let url = format!("{PINNED_BASE}/sync{}", request.path);
        let method = match request.method {
            sync::Method::Get => platform::Method::Get,
            sync::Method::Post => platform::Method::Post,
        };
        let response = self
            .inner
            .send(&platform::Request {
                method,
                url: &url,
                bearer: request.bearer,
                json_body: request.body,
                headers: request.headers,
                response_cap: request.response_cap,
            })
            .map_err(|error| {
                if error == platform::TransportError::RESPONSE_TOO_LARGE {
                    sync::TransportError::ResponseTooLarge
                } else {
                    sync::TransportError::NoAnswer
                }
            })?;
        Ok(sync::Response {
            status: response.status,
            retry_after: response.retry_after_secs,
            body: Box::new(std::io::Cursor::new(response.body)),
        })
    }
}

/// Whether `path` is `/segment[/segment..][?query]` in plain characters. This is an allow list, so
/// a scheme, a `//host` form, a backslash, a fragment and any percent-encoding are all refused,
/// and so are empty, `.` and `..` segments.
fn stays_under_base(path: &str) -> bool {
    fn plain(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
    }
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let Some(segments) = route.strip_prefix('/') else {
        return false;
    };
    segments
        .split('/')
        .all(|segment| !matches!(segment, "" | "." | "..") && segment.bytes().all(plain))
        && query
            .bytes()
            .all(|byte| plain(byte) || byte == b'=' || byte == b'&')
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::Read as _;

    use sync_client::Transport as _;

    use super::*;

    const CREDENTIAL: &str = "device-credential-synthetic";
    const VAULT: [u8; 16] = [0x11; 16];

    struct Seen {
        method: platform::Method,
        url: String,
        bearer: Option<String>,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
        response_cap: fn(u16) -> u64,
    }

    /// Records each request and gives every one the same answer.
    struct Capture {
        seen: RefCell<Vec<Seen>>,
        answer: Result<(u16, Option<u64>, &'static str), platform::TransportError>,
    }

    impl Capture {
        fn failing(error: platform::TransportError) -> Self {
            Self {
                seen: RefCell::new(Vec::new()),
                answer: Err(error),
            }
        }

        fn answering(status: u16, retry_after: Option<u64>, body: &'static str) -> Self {
            Self {
                seen: RefCell::new(Vec::new()),
                answer: Ok((status, retry_after, body)),
            }
        }
    }

    impl platform::Transport for Capture {
        fn send(
            &self,
            request: &platform::Request<'_>,
        ) -> Result<platform::Response, platform::TransportError> {
            self.seen.borrow_mut().push(Seen {
                method: request.method,
                url: request.url.to_owned(),
                bearer: request.bearer.map(str::to_owned),
                headers: request
                    .headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                body: request.json_body.map(<[u8]>::to_vec),
                response_cap: request.response_cap,
            });
            match &self.answer {
                Ok((status, retry_after, body)) => Ok(platform::Response {
                    status: *status,
                    retry_after_secs: *retry_after,
                    body: body.as_bytes().to_vec(),
                }),
                Err(error) => Err(platform::TransportError(error.0)),
            }
        }
    }

    fn small_cap(status: u16) -> u64 {
        if status == 200 {
            7
        } else {
            3
        }
    }

    fn get(path: &str) -> sync::Request<'_> {
        sync::Request {
            method: sync::Method::Get,
            path,
            bearer: Some(CREDENTIAL),
            headers: &[],
            body: None,
            response_cap: small_cap,
        }
    }

    #[test]
    fn get_info_goes_to_the_exact_url_with_no_credential() {
        let capture = Capture::failing(platform::TransportError("Connection Failed"));
        let client = sync::SyncClient::new(SyncTransport::new(&capture));
        assert!(client.get_info().is_err());
        let seen = capture.seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, platform::Method::Get);
        assert_eq!(seen[0].url, "https://account.dohflow.app/sync/info");
        assert_eq!(seen[0].bearer, None);
        assert_eq!(seen[0].body, None);
    }

    #[test]
    fn a_pull_goes_to_the_exact_url_with_its_query() {
        let capture = Capture::failing(platform::TransportError("Connection Failed"));
        let client = sync::SyncClient::new(SyncTransport::new(&capture));
        let credential = sync::Credential::new(CREDENTIAL.to_owned());
        assert!(client.pull(&credential, &VAULT, 41).is_err());
        let seen = capture.seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].url,
            "https://account.dohflow.app/sync/vaults/11111111-1111-1111-1111-111111111111/envelopes?after_seq=41"
        );
        assert_eq!(seen[0].bearer.as_deref(), Some(CREDENTIAL));
    }

    #[test]
    fn the_request_and_the_response_pass_through_unchanged() {
        let capture = Capture::answering(429, Some(12), "later");
        let transport = SyncTransport::new(&capture);
        let mut response = transport
            .send(&sync::Request {
                method: sync::Method::Post,
                path: "/vaults/v/acks",
                bearer: Some(CREDENTIAL),
                headers: &[("DohFlow-Protocol", "1")],
                body: Some(br#"{"seq":"7"}"#),
                response_cap: small_cap,
            })
            .expect("an HTTP error status is a response");
        assert_eq!(response.status, 429);
        assert_eq!(response.retry_after, Some(12));
        let mut body = Vec::new();
        response.body.read_to_end(&mut body).expect("read");
        assert_eq!(body, b"later");
        let seen = capture.seen.borrow();
        assert_eq!(seen[0].method, platform::Method::Post);
        assert_eq!(seen[0].bearer.as_deref(), Some(CREDENTIAL));
        assert_eq!(
            seen[0].headers,
            [("DohFlow-Protocol".to_owned(), "1".to_owned())]
        );
        assert_eq!(seen[0].body.as_deref(), Some(&br#"{"seq":"7"}"#[..]));
    }

    #[test]
    fn a_path_that_could_leave_the_base_is_never_sent() {
        let capture = Capture::answering(200, None, "{}");
        let transport = SyncTransport::new(&capture);
        for path in [
            "",
            "info",
            "https://elsewhere.example/info",
            "//elsewhere.example/info",
            "@elsewhere.example/info",
            ".elsewhere.example/info",
            "/",
            "/info/",
            "/vaults//status",
            "/.",
            "/..",
            "/../v1/account",
            "/vaults/../../v1/account",
            "/vaults/./status",
            "/%2e%2e/v1/account",
            "/vaults\\..\\status",
            "/info#fragment",
            "/info?a=1#fragment",
            "/info?next=https://elsewhere.example",
            "/info \r\nHost: elsewhere.example",
        ] {
            assert!(
                matches!(
                    transport.send(&get(path)),
                    Err(sync::TransportError::NoAnswer)
                ),
                "{path:?}"
            );
        }
        assert!(capture.seen.borrow().is_empty());
    }

    #[test]
    fn the_cap_function_reaches_the_transport() {
        let capture = Capture::answering(200, None, "{}");
        SyncTransport::new(&capture)
            .send(&get("/info"))
            .expect("answered");
        let cap = capture.seen.borrow()[0].response_cap;
        assert_eq!((cap(200), cap(409)), (7, 3));
    }

    #[test]
    fn an_over_cap_body_is_too_large_and_not_a_lost_answer() {
        let capture = Capture::failing(platform::TransportError::RESPONSE_TOO_LARGE);
        let transport = SyncTransport::new(&capture);
        assert!(matches!(
            transport.send(&get("/info")),
            Err(sync::TransportError::ResponseTooLarge)
        ));
        assert!(matches!(
            sync::SyncClient::new(transport).get_info(),
            Err(sync::ClientError::ResponseTooLarge)
        ));
    }

    #[test]
    fn every_other_failure_is_no_answer() {
        for class in [
            "Dns Failed",
            "Connection Failed",
            "Timed Out",
            "Invalid URL",
            "Network Error",
            "unreadable response body",
        ] {
            let capture = Capture::failing(platform::TransportError(class));
            assert!(
                matches!(
                    SyncTransport::new(&capture).send(&get("/info")),
                    Err(sync::TransportError::NoAnswer)
                ),
                "{class}"
            );
        }
    }
}

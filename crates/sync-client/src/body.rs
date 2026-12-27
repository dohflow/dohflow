//! Bound the draws from an unread response before the wire decoder sees it.

use std::io::{ErrorKind, Read};

use crate::{ClientError, MAX_ENVELOPE_CONTAINER_BYTES};

const ENVELOPE_SLOTS: usize = (MAX_ENVELOPE_CONTAINER_BYTES * 4).div_ceil(3);
const CHUNK: usize = 65_536;

#[derive(Clone, Copy)]
pub(crate) enum PagePath {
    Pull,
    Push,
}

pub(crate) fn read_bounded(
    source: &mut dyn Read,
    cap: u64,
    path: Option<PagePath>,
    status: u16,
    retry_after: Option<u64>,
) -> Result<Vec<u8>, ClientError> {
    let cap = usize::try_from(cap).map_err(|_| ClientError::ResponseTooLarge)?;
    let mut body = Vec::new();
    collect(source, &mut body, cap, ENVELOPE_SLOTS, path).map_err(|stop| match stop {
        Stop::WholeBody => ClientError::ResponseTooLarge,
        Stop::Candidate => ClientError::BadResponse {
            status,
            retry_after,
        },
        Stop::Io => ClientError::LostAnswer,
    })?;
    Ok(body)
}

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    WholeBody,
    Candidate,
    Io,
}

// `body` starts empty and only grows; its final len also lets unit tests observe the
// retained high-water on refusals. The wire decoder is not called in this function.
fn collect(
    source: &mut dyn Read,
    body: &mut Vec<u8>,
    cap: usize,
    limit: usize,
    path: Option<PagePath>,
) -> Result<(), Stop> {
    let mut scratch = [0; CHUNK];
    let mut scan = path.map(Scanner::new);
    let end = cap.checked_add(1).ok_or(Stop::WholeBody)?;
    loop {
        // Begin outside with a budget of L too: a single read can start a new value.
        let remaining = scan.as_ref().map_or(limit, |scan| scan.budget(limit));
        let budget = CHUNK.min(end - body.len()).min(remaining);
        let bytes = match source.read(&mut scratch[..budget]) {
            Ok(0) => return Ok(()),
            Ok(n) => scratch.get(..n).filter(|_| n <= budget).ok_or(Stop::Io)?,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(Stop::Io),
        };
        for (i, &byte) in bytes.iter().enumerate() {
            if body.len() + i == cap {
                // Only a simultaneous envelope probe takes precedence over the whole cap.
                if scan.as_ref().is_some_and(|s| s.at_probe(limit)) && byte != b'"' {
                    return Err(Stop::Candidate);
                }
                return Err(Stop::WholeBody);
            }
            if let Some(scan) = &mut scan {
                scan.feed(byte, limit).map_err(|()| Stop::Candidate)?;
            }
        }
        body.extend_from_slice(bytes);
    }
}

// Only these containers participate in path matching. Extensions are skipped by
// a separate lexical state; their depth never grows this stack.
#[derive(Clone, Copy)]
enum Shape {
    PullRoot,
    PushRoot,
    Error,
    Details,
    Entries,
    Entry,
}

impl Shape {
    fn key(self) -> &'static [u8] {
        match self {
            Self::PullRoot | Self::Details => b"entries",
            Self::PushRoot => b"error",
            Self::Error => b"details",
            Self::Entry => b"envelope",
            Self::Entries => b"", // Array elements have no keys.
        }
    }

    fn member(self) -> Target {
        match self {
            Self::PullRoot | Self::Details => Target::Shape(Self::Entries),
            Self::PushRoot => Target::Shape(Self::Error),
            Self::Error => Target::Shape(Self::Details),
            Self::Entry => Target::Envelope,
            Self::Entries => Target::Ignore,
        }
    }
}

#[derive(Clone, Copy)]
enum Target {
    Shape(Shape),
    Envelope,
    Ignore,
}

#[derive(Clone, Copy)]
enum Phase {
    Key,
    Colon(bool),
    Member(bool),
    Element,
    AfterValue,
}

struct Frame {
    shape: Shape,
    phase: Phase,
}

// Fixed-size lexical state. Only ASCII values matter to key matching or the
// base64url alphabet. Track multibyte spellings to count one slot per complete
// character; the wire decoder still validates the original JSON and UTF-8.
#[derive(Default)]
enum Escape {
    #[default]
    None,
    Utf8(u8),
    LowSurrogate,
    Backslash {
        low: bool,
    },
    Hex {
        digits: u8,
        value: u16,
        low: bool,
    },
}

impl Escape {
    // None means no complete character yet. The caller handles an unescaped quote.
    fn symbol(&mut self, byte: u8) -> Result<Option<u16>, ()> {
        const NON_ASCII: u16 = 0x100;
        let output = match *self {
            Self::None if byte == b'\\' => {
                *self = Self::Backslash { low: false };
                return Ok(None);
            }
            Self::None if byte.is_ascii() => u16::from(byte),
            Self::None => {
                *self = Self::Utf8(match byte {
                    0xc2..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf4 => 3,
                    _ => return Err(()),
                });
                return Ok(None);
            }
            Self::Utf8(left) if matches!(byte, 0x80..=0xbf) => {
                if left > 1 {
                    *self = Self::Utf8(left - 1);
                    return Ok(None);
                }
                NON_ASCII
            }
            Self::LowSurrogate if byte == b'\\' => {
                *self = Self::Backslash { low: true };
                return Ok(None);
            }
            Self::Backslash { low } if byte == b'u' => {
                *self = Self::Hex {
                    digits: 0,
                    value: 0,
                    low,
                };
                return Ok(None);
            }
            Self::Backslash { low: false } => u16::from(match byte {
                b'"' | b'\\' | b'/' => byte,
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                _ => return Err(()),
            }),
            Self::Hex { digits, value, low } => {
                let nibble = char::from(byte).to_digit(16).ok_or(())? as u16;
                let value = (value << 4) | nibble;
                if digits < 3 {
                    *self = Self::Hex {
                        digits: digits + 1,
                        value,
                        low,
                    };
                    return Ok(None);
                }
                match (low, value) {
                    (true, 0xdc00..=0xdfff) => NON_ASCII,
                    (true, _) | (false, 0xdc00..=0xdfff) => return Err(()),
                    (false, 0xd800..=0xdbff) => {
                        *self = Self::LowSurrogate;
                        return Ok(None);
                    }
                    (false, _) => value,
                }
            }
            _ => return Err(()),
        };
        *self = Self::None;
        Ok(Some(output))
    }

    fn closes(&self, byte: u8) -> bool {
        matches!(self, Self::None) && byte == b'"'
    }
}

#[derive(Default)]
enum Token {
    #[default]
    Between,
    Key {
        matched: Option<usize>,
        escape: Escape,
    },
    Envelope {
        used: usize,
        escape: Escape,
    },
    // Off-path objects/arrays need only balanced depth and string boundaries. Do
    // not restart path matching within them. Their contents go unchanged to serde.
    Ignored {
        depth: usize,
        string: bool,
        escaped: bool,
    },
    Primitive,
}

struct Scanner {
    root: Option<Shape>,
    stack: Vec<Frame>,
    token: Token,
    ambiguous_envelope: bool,
}

impl Scanner {
    fn new(path: PagePath) -> Self {
        Self {
            root: Some(match path {
                PagePath::Pull => Shape::PullRoot,
                PagePath::Push => Shape::PushRoot,
            }),
            stack: Vec::with_capacity(5),
            token: Token::Between,
            ambiguous_envelope: matches!(path, PagePath::Push),
        }
    }

    fn budget(&self, limit: usize) -> usize {
        match self.token {
            Token::Envelope { used, .. } => (limit - used).max(1),
            _ => limit,
        }
    }

    fn at_probe(&self, limit: usize) -> bool {
        matches!(self.token, Token::Envelope { used, .. } if used == limit)
    }

    fn feed(&mut self, byte: u8, limit: usize) -> Result<(), ()> {
        match &mut self.token {
            Token::Key { matched, escape } => {
                let frame = self.stack.last_mut().ok_or(())?;
                let key = frame.shape.key();
                if escape.closes(byte) {
                    frame.phase = Phase::Colon(*matched == Some(key.len()));
                    self.token = Token::Between;
                } else if let Some(symbol) = escape.symbol(byte)? {
                    *matched = matched.and_then(|i| {
                        (key.get(i).copied().map(u16::from) == Some(symbol)).then_some(i + 1)
                    });
                }
                return Ok(());
            }
            Token::Envelope { used, escape } => {
                if escape.closes(byte) {
                    self.token = Token::Between;
                } else if *used == limit {
                    // This one raw byte proves excess even if it starts an escape.
                    return Err(());
                } else if let Some(symbol) = escape.symbol(byte)? {
                    // On push 409 this could still be an ignored extension. Count it,
                    // but let the existing wire decoder enforce a real envelope's alphabet.
                    if !self.ambiguous_envelope {
                        let ascii = u8::try_from(symbol).map_err(|_| ())?;
                        if !(ascii.is_ascii_alphanumeric() || matches!(ascii, b'-' | b'_')) {
                            return Err(());
                        }
                    }
                    *used += 1; // The probe rule keeps used <= limit.
                }
                return Ok(());
            }
            Token::Ignored {
                depth,
                string,
                escaped,
            } => {
                if *string {
                    if *escaped {
                        *escaped = false;
                    } else if byte == b'\\' {
                        *escaped = true;
                    } else if byte == b'"' {
                        *string = false;
                        if *depth == 0 {
                            self.token = Token::Between;
                        }
                    }
                } else {
                    match byte {
                        b'"' => *string = true,
                        b'{' | b'[' => *depth = depth.checked_add(1).ok_or(())?,
                        b'}' | b']' => {
                            *depth = depth.checked_sub(1).ok_or(())?;
                            if *depth == 0 {
                                self.token = Token::Between;
                            }
                        }
                        _ => {}
                    }
                }
                return Ok(());
            }
            Token::Primitive => {
                if !(space(byte) || matches!(byte, b',' | b'}' | b']')) {
                    return Ok(());
                }
                self.token = Token::Between;
                // The delimiter also belongs to the surrounding frame.
            }
            Token::Between => {}
        }
        if space(byte) {
            return Ok(());
        }
        if let Some(root) = self.root.take() {
            return self.value(Target::Shape(root), byte);
        }
        let frame = self.stack.last_mut().ok_or(())?;
        let array = matches!(frame.shape, Shape::Entries);
        let (next, close) = if array {
            (Phase::Element, b']')
        } else {
            (Phase::Key, b'}')
        };
        match frame.phase {
            Phase::Key if byte == b'"' => {
                self.token = Token::Key {
                    matched: Some(0),
                    escape: Escape::None,
                };
            }
            Phase::Key | Phase::Element | Phase::AfterValue if byte == close => {
                self.stack.pop();
            }
            Phase::Colon(matched) if byte == b':' => frame.phase = Phase::Member(matched),
            Phase::Member(matched) => {
                let target = if matched {
                    frame.shape.member()
                } else {
                    Target::Ignore
                };
                frame.phase = Phase::AfterValue;
                self.value(target, byte)?;
            }
            Phase::Element => {
                frame.phase = Phase::AfterValue;
                self.value(Target::Shape(Shape::Entry), byte)?;
            }
            Phase::AfterValue if byte == b',' => frame.phase = next,
            _ => return Err(()),
        }
        Ok(())
    }

    fn value(&mut self, target: Target, byte: u8) -> Result<(), ()> {
        if let Target::Shape(shape) = target {
            let (open, phase) = if matches!(shape, Shape::Entries) {
                (b'[', Phase::Element)
            } else {
                (b'{', Phase::Key)
            };
            if byte == open {
                self.stack.push(Frame { shape, phase });
                return Ok(());
            }
        }
        self.token = match byte {
            b'"' if matches!(target, Target::Envelope) => Token::Envelope {
                used: 0,
                escape: Escape::None,
            },
            b'"' => Token::Ignored {
                depth: 0,
                string: true,
                escaped: false,
            },
            b'{' | b'[' => Token::Ignored {
                depth: 1,
                string: false,
                escaped: false,
            },
            b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => Token::Primitive,
            _ => return Err(()),
        };
        Ok(())
    }
}

fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    const STEPS: [usize; 7] = [1, 2, 3, 5, 7, 16, usize::MAX];
    const L: usize = 3;
    const CAP: usize = 1_024;

    struct Source<'a> {
        bytes: &'a [u8],
        step: usize,
        pos: usize,
        calls: Vec<(usize, usize, usize)>,
        stop: Option<usize>,
        fault: Option<usize>,
        interrupt: bool,
        interrupted: bool,
    }

    impl<'a> Source<'a> {
        fn new(bytes: &'a str, step: usize, stop: Option<usize>) -> Self {
            Self {
                bytes: bytes.as_bytes(),
                step,
                pos: 0,
                calls: Vec::new(),
                stop,
                fault: None,
                interrupt: false,
                interrupted: false,
            }
        }
    }

    impl Read for Source<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(!buf.is_empty());
            assert!(
                self.stop.is_none_or(|end| self.pos < end),
                "read after stop"
            );
            if std::mem::take(&mut self.interrupt) {
                self.interrupted = true;
                return Err(ErrorKind::Interrupted.into());
            }
            if self.fault == Some(self.pos) {
                return Err(io::Error::other("unreported synthetic input error"));
            }
            let n = buf.len().min(self.step).min(self.bytes.len() - self.pos);
            buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
            self.calls.push((self.pos, buf.len(), n));
            self.pos += n;
            Ok(n)
        }
    }

    fn wrap(path: PagePath, entries: &str) -> String {
        match path {
            PagePath::Pull => format!(r#"{{"entries":[{entries}]}}"#),
            PagePath::Push => format!(r#"{{"error":{{"details":{{"entries":[{entries}]}}}}}}"#),
        }
    }

    fn probe(path: PagePath, input: &str, x: usize, cap: usize) {
        for step in STEPS {
            let mut source = Source::new(input, step, Some(x + 1));
            let mut body = Vec::new();
            assert_eq!(
                collect(&mut source, &mut body, cap, L, Some(path)),
                Err(Stop::Candidate)
            );
            assert_eq!(source.pos, x + 1);
            assert_eq!(source.calls.last(), Some(&(x, 1, 1)));
            assert_eq!(body.len(), x);
            assert!(body == input.as_bytes()[..x]);
            assert!(source
                .calls
                .iter()
                .all(|&(at, want, got)| { got > 0 && got <= want && want <= L.min(cap + 1 - at) }));
        }
    }

    fn passes(path: PagePath, input: &str, cap: usize) {
        for step in STEPS {
            let mut source = Source::new(input, step, None);
            let mut body = Vec::new();
            assert_eq!(collect(&mut source, &mut body, cap, L, Some(path)), Ok(()));
            assert!(body == input.as_bytes());
            assert_eq!(source.pos, input.len());
            assert_eq!(source.calls.last().map(|c| c.2), Some(0));
        }
    }

    #[test]
    fn eu1_slots_reset_at_both_exact_paths() {
        for path in [PagePath::Pull, PagePath::Push] {
            for entries in [
                r#"{"envelope":"AA"}"#,
                r#"{"envelope":"AAA"}"#,
                r#"{"envelope":"AAA"},{"envelope":"BBB"}"#,
            ] {
                passes(path, &wrap(path, entries), CAP);
            }
            for entries in [
                r#"{"envelope":"AAAZ"}"#,
                r#"{"envelope":"AAA"},{"envelope":"BBBZ"}"#,
            ] {
                let input = wrap(path, entries);
                probe(path, &input, input.find('Z').unwrap(), CAP);
            }
        }
    }

    #[test]
    fn eu2_split_escapes_count_once_and_excess_backslash_is_enough() {
        for path in [PagePath::Pull, PagePath::Push] {
            let make = |content: &str| match path {
                PagePath::Pull => {
                    format!(r#"{{"\u0065ntries":[{{"\u0065nvelope":"{content}"}}]}}"#)
                }
                PagePath::Push => format!(
                    r#"{{"\u0065rror":{{"d\u0065tails":{{"\u0065ntries":[{{"\u0065nvelope":"{content}"}}]}}}}}}"#
                ),
            };
            passes(path, &make(r"\u0041AA"), CAP);
            passes(path, &make(r"AA\u0041"), CAP);
            let input = make(r"\u0041AA\u005A");
            probe(path, &input, input.find(r"\u005A").unwrap(), CAP);
            let invalid: &[&str] = match path {
                PagePath::Pull => &[r"A\q", r"A\u00x1", r"A\u002f", "Aé", "A="],
                PagePath::Push => &[r"A\q", r"A\u00x1"],
            };
            for &invalid in invalid {
                let input = make(invalid);
                let mut source = Source::new(&input, 1, None);
                assert_eq!(
                    collect(&mut source, &mut Vec::new(), CAP, L, Some(path)),
                    Err(Stop::Candidate)
                );
            }
            let input = make(r"A\u0041");
            let unfinished = &input[..input.find(r"\u0041").unwrap() + 4];
            // EOF returns bounded bytes for the real decoder, not an accepted page.
            passes(path, unfinished, CAP);
            assert!(serde_json::from_str::<serde_json::Value>(unfinished).is_err());
        }
    }

    #[test]
    fn push_candidates_count_complete_nonalphabet_characters() {
        // Three JSON characters: literal UTF-8, a surrogate pair, and an escaped quote.
        let exact = wrap(PagePath::Push, r#"{"envelope":"é\uD83D\uDE00\""}"#);
        passes(PagePath::Push, &exact, CAP);
        let x = exact.find("\\\"\"").unwrap() + 2;
        let excess = format!("{}\\u0041{}", &exact[..x], &exact[x..]);
        probe(PagePath::Push, &excess, x, CAP);
    }

    #[test]
    fn eu3_extensions_do_not_reenter_the_path_but_duplicate_keys_do() {
        for path in [PagePath::Pull, PagePath::Push] {
            let entries = r#"{"extra":[[{"envelope":"XXXXXXXX","quote":"\"}\\,]"}]],"long_unknown_very_long_key":true,"Envelope":"XXXX","envelope":"AAA"},[{"envelope":"XXXXX"}],{"envelope":{"envelope":"XXXXX"}}"#;
            passes(path, &wrap(path, entries), CAP);
            let nested = wrap(path, r#"{"envelope":"AA","envelope":"AAAZ"}"#);
            let input = format!(
                r#"{{"discarded":[[{{"entries":[{{"envelope":"XXXXXX"}}]}}]],{}"#,
                &nested[1..]
            );
            probe(path, &input, input.find('Z').unwrap(), CAP);
        }
    }

    #[test]
    fn eu4_whole_cap_and_envelope_probe_have_defined_precedence() {
        for path in [PagePath::Pull, PagePath::Push] {
            let exact = wrap(path, r#"{"envelope":"AAA"}"#);
            passes(path, &exact, exact.len());
            let input = wrap(path, r#"{"envelope":"AA\u0041Z"}"#);
            let x = input.find('Z').unwrap();
            for cap in [0, x - 3, x - 1] {
                for step in STEPS {
                    let mut source = Source::new(&input, step, Some(cap + 1));
                    let mut body = Vec::new();
                    assert_eq!(
                        collect(&mut source, &mut body, cap, L, Some(path)),
                        Err(Stop::WholeBody)
                    );
                    assert_eq!(source.pos, cap + 1);
                    assert!(body.len() <= cap && input.as_bytes().starts_with(&body));
                    assert!(source
                        .calls
                        .iter()
                        .all(|&(at, want, got)| got > 0 && want <= cap + 1 - at));
                }
            }
            probe(path, &input, x, x);
            probe(path, &input, x, x + 1);
            // A closing quote at the whole cap is not evidence of envelope excess.
            let close = exact.find("AAA").unwrap() + L;
            let mut source = Source::new(&exact, usize::MAX, Some(close + 1));
            assert_eq!(
                collect(&mut source, &mut Vec::new(), close, L, Some(path)),
                Err(Stop::WholeBody)
            );
            assert_eq!(source.calls.last(), Some(&(close, 1, 1)));
        }
    }

    #[test]
    fn eu5_draw_budget_even_when_one_chunk_starts_the_next_envelope() {
        let input = r#"{"entries":[{"envelope":"A"}, {"envelope":"AAAZ"}]}"#;
        let offsets: Vec<_> = input.match_indices(r#"":""#).map(|(i, _)| i + 3).collect();
        let x = input.find('Z').unwrap();
        let mut crossed = false;
        for step in STEPS {
            let mut source = Source::new(input, step, Some(x + 1));
            let mut body = Vec::new();
            assert_eq!(
                collect(&mut source, &mut body, CAP, L, Some(PagePath::Pull)),
                Err(Stop::Candidate)
            );
            for &(at, want, got) in &source.calls {
                crossed |= at < offsets[1] && at + got > offsets[1];
                let left = if (offsets[0]..=offsets[0] + 1).contains(&at) {
                    L - (at - offsets[0])
                } else if (offsets[1]..=x).contains(&at) {
                    (x - at).max(1)
                } else {
                    L
                };
                assert!(got <= want && want <= left);
            }
            assert_eq!(source.calls.last(), Some(&(x, 1, 1)));
            assert_eq!(body.len(), x);
        }
        assert!(crossed);
    }

    #[test]
    fn eu6_interrupted_read_retries_but_io_error_before_decision_is_lost() {
        let exact = r#"{"entries":[{"envelope":"AAA"}]}"#;
        let mut source = Source::new(exact, 1, None);
        source.interrupt = true;
        let mut body = Vec::new();
        assert_eq!(
            collect(&mut source, &mut body, CAP, L, Some(PagePath::Pull)),
            Ok(())
        );
        assert!(source.interrupted && body == exact.as_bytes());
        assert_eq!(source.calls[0].0, 0);

        let mut source = Source::new(exact, 1, None);
        source.fault = Some(3);
        assert!(matches!(
            read_bounded(&mut source, CAP as u64, Some(PagePath::Pull), 200, Some(17)),
            Err(ClientError::LostAnswer)
        ));
        assert_eq!(source.pos, 3);

        let excess = r#"{"entries":[{"envelope":"AAAZ"}]}"#;
        let x = excess.find('Z').unwrap();
        let mut source = Source::new(excess, 1, Some(x + 1));
        source.fault = Some(x + 1);
        assert_eq!(
            collect(&mut source, &mut Vec::new(), CAP, L, Some(PagePath::Pull)),
            Err(Stop::Candidate)
        );
        assert_eq!(source.pos, x + 1);
    }
}

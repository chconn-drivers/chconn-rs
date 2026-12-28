//! What a server writes as text over HTTP: its errors, and what a query did.

use crate::error::ServerException;
use crate::protocol::Progress;

/// `Code: 60. DB::Exception: ` at the start of `text`: the code, the name and
/// where the message starts.
fn head(text: &[u8]) -> Option<(i32, &str, usize)> {
    let rest = text.strip_prefix(b"Code: ")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    let code = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
    let rest = rest[digits..].strip_prefix(b". ")?;
    let word = |b: &&u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':');
    let mut len = rest.iter().take_while(word).count();
    if !rest[len..].starts_with(b" ") || !rest[..len].ends_with(b":") {
        return None;
    }
    len -= 1;
    let name = std::str::from_utf8(&rest[..len]).ok()?;
    if name.strip_prefix("DB::").is_none_or(str::is_empty) {
        return None;
    }
    Some((code, name, text.len() - rest.len() + len + 2))
}

/// `text` without the end of an error, `. (UNKNOWN_TABLE) (version 26.8.47.5
/// (official build))`, and whether that has a version; `None` without such an
/// end.
fn strip_end(text: &[u8]) -> Option<(&[u8], bool)> {
    const VERSION: &[u8] = b" (version ";
    let text = text.trim_ascii_end();
    let version = text
        .windows(VERSION.len())
        .rposition(|w| w == VERSION)
        .filter(|&i| text.ends_with(b")") && !text[i..].contains(&b'\n'));
    let text = &text[..version.unwrap_or(text.len())];
    let name = text.strip_suffix(b")")?;
    let len = name
        .iter()
        .rev()
        .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || **b == b'_')
        .count();
    let text = name[..name.len() - len].strip_suffix(b" (")?;
    if len == 0 {
        return None;
    }
    Some((text.strip_suffix(b".").unwrap_or(text), version.is_some()))
}

/// The error that `text` starts with, as it is over TCP.
pub(super) fn server_error(text: &[u8]) -> Option<ServerException> {
    let (code, name, start) = head(text)?;
    let message = &text[start..];
    let message = strip_end(message).map_or(message, |(m, _)| m);
    Some(ServerException {
        code,
        name: name.to_string(),
        message: String::from_utf8_lossy(message.trim_ascii()).into_owned(),
        stack_trace: String::new(),
        nested: None,
    })
}

/// The last error that starts in `text`.
pub(super) fn last_error(text: &[u8]) -> Option<ServerException> {
    (0..text.len())
        .rev()
        .find_map(|i| (text[i] == b'C').then(|| server_error(&text[i..]))?)
}

/// The error at the end of a body whose server marks none: `Err` holds the
/// end of one whose start is not in `tail`.
pub(super) fn appended(tail: &[u8]) -> Option<Result<ServerException, String>> {
    const UNKNOWN: &[u8] = b"std::exception. Code: ";
    let Some((text, version)) = strip_end(tail) else {
        let i = tail.windows(UNKNOWN.len()).rposition(|w| w == UNKNOWN)?;
        let text = tail[i..].trim_ascii_end();
        let version = text.windows(10).any(|w| w == b" (version ");
        return (version && text.ends_with(b")"))
            .then(|| Err(String::from_utf8_lossy(text).into_owned()));
    };
    if let Some(e) = last_error(tail) {
        return Some(Ok(e));
    }
    // Without the version the text can be data.
    version.then(|| {
        let from = text.len().saturating_sub(1024);
        Err(String::from_utf8_lossy(tail[from..].trim_ascii()).into_owned())
    })
}

/// The error after a marker: `<message><its length> <tag>\r\n__exception__\r\n`.
/// `Err` holds a text that is none.
pub(super) fn marked(mut text: &[u8], tag: &str) -> Result<ServerException, String> {
    let end = format!(" {tag}\r\n__exception__\r\n");
    if let Some(message) = text.strip_suffix(end.as_bytes()) {
        text = message;
        for digits in 1..=10.min(message.len()) {
            let n = message.len() - digits;
            if message[n..] == *n.to_string().as_bytes() {
                text = &message[..n];
                break;
            }
        }
    }
    server_error(text)
        .ok_or_else(|| String::from_utf8_lossy(text[..text.len().min(1024)].trim_ascii()).into())
}

/// The numbers of an `X-ClickHouse-Summary` header; 0 for each it has not.
pub(super) fn progress(summary: &str) -> Progress {
    let get = |name: &str| {
        let (_, v) = summary.split_once(&format!("\"{name}\":\""))?;
        v.split('"').next()?.parse().ok()
    };
    let get = |name| get(name).unwrap_or(0);
    Progress {
        rows: get("read_rows"),
        bytes: get("read_bytes"),
        total_rows: get("total_rows_to_read"),
        written_rows: get("written_rows"),
        written_bytes: get("written_bytes"),
        elapsed_ns: get("elapsed_ns"),
    }
}

/// Finds the marker that a server puts before an error in a result:
/// `\r\n__exception__\r\n<tag>\r\n`. All of a result is searched, so it skips
/// ahead by the byte where the marker would end (Horspool).
pub(super) struct Marker {
    pub tag: String,
    bytes: Vec<u8>,
    skip: [usize; 256],
}

impl Marker {
    pub(super) fn new(tag: &str) -> Marker {
        let bytes = format!("\r\n__exception__\r\n{tag}\r\n").into_bytes();
        let last = bytes.len() - 1;
        let mut skip = [bytes.len(); 256];
        for (i, &b) in bytes[..last].iter().enumerate() {
            skip[usize::from(b)] = last - i;
        }
        Marker {
            tag: tag.to_string(),
            bytes,
            skip,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(super) fn find(&self, data: &[u8]) -> Option<usize> {
        let n = self.bytes.len();
        let mut i = 0;
        while let Some(w) = data.get(i..i + n) {
            if w == self.bytes {
                return Some(i);
            }
            i += self.skip[usize::from(w[n - 1])];
        }
        None
    }

    /// How many bytes at the end of `data` can be the start of the marker.
    pub(super) fn starts_at_end(&self, data: &[u8]) -> usize {
        (1..self.bytes.len())
            .rev()
            .find(|&k| data.ends_with(&self.bytes[..k]))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors() {
        let e = server_error(
            b"Code: 60. DB::Exception: Unknown table 'x'. (UNKNOWN_TABLE) \
              (version 26.8.47.5 (official build))\n",
        )
        .unwrap();
        assert_eq!(
            (e.code, &*e.name, &*e.message),
            (60, "DB::Exception", "Unknown table 'x'")
        );
        let e = server_error(b"Code: 1. DB::NetException: no end").unwrap();
        assert_eq!((&*e.name, &*e.message), ("DB::NetException", "no end"));
        for t in [
            "",
            "Code: ",
            "Code: x. DB::Exception: a",
            "Code: 1. Exception: a",
            "Code: 1. DB::Exception a",
            "Code: 99999999999. DB::Exception: a",
            " Code: 1. DB::Exception: a",
        ] {
            assert_eq!(server_error(t.as_bytes()), None, "{t}");
        }
    }

    #[test]
    fn errors_after_data() {
        let error = "Code: 7. DB::Exception: m. (SOME_NAME) (version 24.8.1.1 (official build))\n";
        let e = appended(format!("\0Code: 1. DB::Exception: data{error}").as_bytes());
        assert_eq!(e.unwrap().unwrap().code, 7);
        assert!(matches!(
            appended(b"xxxx. (NAME) (version 24.8)\n"),
            Some(Err(_))
        ));
        for data in [
            "",
            "xx (NAME)",
            "Code: 1. DB::Exception: data",
            "a (version 1)",
        ] {
            assert_eq!(appended(data.as_bytes()), None, "{data}");
        }
    }

    #[test]
    fn marked_errors() {
        let m = "Code: 7. DB::Exception: ends with 12. (NAME) (version 1)";
        let text = format!("{m}{} tagtag\r\n__exception__\r\n", m.len());
        let e = marked(text.as_bytes(), "tagtag").unwrap();
        assert_eq!(e.message, "ends with 12");
        assert_eq!(marked(b"else", "tagtag").unwrap_err(), "else");
    }

    #[test]
    fn marker_is_found_anywhere() {
        let m = Marker::new("abcdefghijklmnop");
        for before in [
            "",
            "\r",
            "\r\n__exc",
            "\r\n__exception__\r\nabcdefghijklmnox\r\n",
        ] {
            for pad in 0..80 {
                let mut data = [&vec![b'e'; pad], before.as_bytes()].concat();
                let at = data.len();
                assert_eq!(m.find(&data), None);
                data.extend(&m.bytes);
                assert_eq!(m.find(&data), Some(at), "{before:?} {pad}");
                data.push(b'x');
                assert_eq!(m.find(&data), Some(at));
                assert_eq!(m.starts_at_end(&data), 0);
            }
        }
        for k in 1..m.len() {
            let data = [b"\r\n__", &m.bytes[..k]].concat();
            assert_eq!(m.starts_at_end(&data), k);
        }
    }

    #[test]
    fn summary() {
        let p = progress(r#"{"read_rows":"4","read_bytes":"32","elapsed_ns":"15"}"#);
        assert_eq!(
            (p.rows, p.bytes, p.elapsed_ns, p.written_rows),
            (4, 32, 15, 0)
        );
        assert_eq!(progress(""), Progress::default());
    }
}

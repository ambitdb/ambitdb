//! The AmbitDB wire protocol, version 1: message types and how they are written as bytes.
//!
//! No networking here, only bytes, so the server, a client and tests all share one definition.
//! The protocol is specified in `docs/PROTOCOL.md`; this module follows it section by section.

use std::io::{Read, Write};

use crate::query::{ColType, Column, Value};

/// The 4 bytes a client sends first, before the protocol version.
pub const MAGIC: &[u8; 4] = b"AMBT";
pub const MAJOR: u16 = 1;
/// 1.1 added TLS, tokens and named databases (fields at the end of Hello and Welcome).
pub const MINOR: u16 = 1;
pub const DEFAULT_PORT: u16 = 7744;

/// Largest message a client may send (section 10).
pub const MAX_CLIENT_MESSAGE: usize = 1 << 20;
/// Largest query text (section 10).
pub const MAX_QUERY_TEXT: usize = 64 << 10;
/// Largest message a client must accept from a server (section 10).
pub const MAX_SERVER_MESSAGE: usize = 64 << 20;
/// The server sends a `Rows` message once its rows reach about this many bytes.
pub const ROWS_BATCH_BYTES: usize = 256 << 10;

// Client to server (section 2).
pub const HELLO: u8 = b'H';
pub const QUERY: u8 = b'Q';
pub const PING: u8 = b'P';
pub const TERMINATE: u8 = b'X';

// Server to client (section 2).
pub const WELCOME: u8 = b'W';
pub const COLUMNS: u8 = b'C';
pub const ROWS: u8 = b'R';
pub const DONE: u8 = b'D';
pub const ERROR: u8 = b'E';
pub const NOTICE: u8 = b'N';
pub const PONG: u8 = b'O';

// Column kinds and value tags (sections 5 and 6).
pub const KIND_TEXT: u8 = 1;
pub const KIND_INT: u8 = 2;
pub const KIND_DATE: u8 = 3;
pub const TAG_NULL: u8 = 0;

/// Stable error codes (section 7).
pub mod code {
    pub const SYNTAX: &str = "syntax";
    pub const NOT_FOUND: &str = "not_found";
    pub const INVALID: &str = "invalid";
    pub const TOO_LARGE: &str = "too_large";
    pub const PROTOCOL: &str = "protocol";
    pub const VERSION: &str = "version";
    pub const AUTH: &str = "auth";
    pub const INTERNAL: &str = "internal";
}

pub fn kind_of(t: ColType) -> u8 {
    match t {
        ColType::Text => KIND_TEXT,
        ColType::Int => KIND_INT,
        ColType::Date => KIND_DATE,
    }
}

// ---------------------------------------------------------------- writing

/// Builds one message body. Numbers are big-endian (section 3).
#[derive(Default)]
pub struct Body(pub Vec<u8>);

impl Body {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn f64(&mut self, v: f64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
        self
    }
    pub fn opt_str(&mut self, s: Option<&str>) -> &mut Self {
        match s {
            None => self.u8(0),
            Some(s) => self.u8(1).str(s),
        }
    }
    /// One value with its tag (section 6).
    pub fn value(&mut self, v: &Value) -> &mut Self {
        match v {
            Value::Null => self.u8(TAG_NULL),
            Value::Text(s) => self.u8(KIND_TEXT).str(s),
            Value::Int(n) => self.u8(KIND_INT).i64(*n),
            Value::Date(d) => self.u8(KIND_DATE).i32(*d),
        }
    }
    pub fn columns(&mut self, cols: &[Column]) -> &mut Self {
        self.u16(cols.len() as u16);
        for c in cols {
            self.str(c.name).u8(kind_of(c.ty));
        }
        self
    }
}

/// Writes one framed message: type, body length, body (section 2).
pub fn write_message(w: &mut impl Write, ty: u8, body: &[u8]) -> std::io::Result<()> {
    w.write_all(&[ty])?;
    w.write_all(&(body.len() as u32).to_be_bytes())?;
    w.write_all(body)
}

// ---------------------------------------------------------------- reading

/// Why a message could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// The connection closed cleanly between messages.
    Closed,
    Io(std::io::Error),
    /// The message is larger than the reader accepts.
    TooLarge(usize),
}

/// Reads one framed message: returns its type and body.
pub fn read_message(r: &mut impl Read, max: usize) -> Result<(u8, Vec<u8>), ReadError> {
    let mut head = [0u8; 5];
    match r.read(&mut head[..1]) {
        Ok(0) => return Err(ReadError::Closed),
        Ok(_) => {}
        Err(e) => return Err(ReadError::Io(e)),
    }
    r.read_exact(&mut head[1..]).map_err(ReadError::Io)?;
    let len = u32::from_be_bytes(head[1..5].try_into().unwrap()) as usize;
    if len > max {
        return Err(ReadError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(ReadError::Io)?;
    Ok((head[0], body))
}

/// Reads fields from one message body, front to back. Bytes after the last field read are
/// ignored, which is how newer minor versions add fields (section 9).
pub struct Fields<'a> {
    buf: &'a [u8],
}

impl<'a> Fields<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Fields { buf }
    }
    /// Whether every byte has been read: how a reader tells an older, shorter message.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.buf.len() < n {
            return Err("message ends in the middle of a field".into());
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }
    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn str(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| "text is not UTF-8".to_string())
    }
    pub fn opt_str(&mut self) -> Result<Option<String>, String> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.str()?)),
            f => Err(format!("an optional text field has flag {f}, not 0 or 1")),
        }
    }
    pub fn value(&mut self) -> Result<Value, String> {
        Ok(match self.u8()? {
            TAG_NULL => Value::Null,
            KIND_TEXT => Value::Text(self.str()?),
            KIND_INT => Value::Int(self.i64()?),
            KIND_DATE => Value::Date(self.i32()?),
            t => return Err(format!("unknown value tag {t}")),
        })
    }
}

// ---------------------------------------------------------------- parameters

/// Puts parameters into query text (section 5.1): every `$N` outside quotes becomes parameter N
/// in double quotes, with any `"` inside it doubled. A quoted word is never read as a command
/// word, so a parameter can only ever be a name, a day or a number, never part of the query's
/// structure.
pub fn bind(text: &str, params: &[String]) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut used = vec![false; params.len()];
    let mut chars = text.char_indices().peekable();
    let mut quote: Option<char> = None;
    let mut at_word_start = true;
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == q {
                // A doubled quote stays inside the quotes; a single one closes them.
                if chars.peek().map(|&(_, n)| n) == Some(q) {
                    out.push(chars.next().unwrap().1);
                } else {
                    quote = None;
                }
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            out.push(c);
            at_word_start = false;
            continue;
        }
        if c == '-' && text[i..].starts_with("--") {
            out.push_str(&text[i..]); // a comment: copied as it is
            break;
        }
        if c == '$' && at_word_start {
            let digits: String =
                std::iter::from_fn(|| chars.next_if(|(_, d)| d.is_ascii_digit()).map(|(_, d)| d))
                    .collect();
            let ends_word = chars
                .peek()
                .is_none_or(|&(_, n)| n.is_whitespace() || n == ';');
            if !digits.is_empty() && ends_word {
                let n: usize = digits
                    .parse()
                    .map_err(|_| format!("${digits} is not a parameter number"))?;
                let p = n
                    .checked_sub(1)
                    .and_then(|k| params.get(k))
                    .ok_or_else(|| {
                        format!(
                            "the query uses ${n}, but {} parameters were sent",
                            params.len()
                        )
                    })?;
                used[n - 1] = true;
                out.push('"');
                out.push_str(&p.replace('"', "\"\""));
                out.push('"');
                at_word_start = false;
                continue;
            }
            out.push('$');
            out.push_str(&digits);
            at_word_start = false;
            continue;
        }
        at_word_start = c.is_whitespace() || c == ';';
        out.push(c);
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    if let Some(k) = used.iter().position(|u| !u) {
        return Err(format!(
            "parameter ${} was sent but the query does not use it",
            k + 1
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parameters_are_always_quoted() {
        assert_eq!(
            bind("reach from $1 at $2", &p(&["alice", "2026-06-01"])).unwrap(),
            r#"reach from "alice" at "2026-06-01""#
        );
        assert_eq!(
            bind("reach from $1", &p(&["O\"Brien laptop"])).unwrap(),
            r#"reach from "O""Brien laptop""#
        );
        // A parameter that looks like query words stays one quoted name.
        assert_eq!(
            bind("reach from $1", &p(&["x at 2026-01-01 why"])).unwrap(),
            r#"reach from "x at 2026-01-01 why""#
        );
    }

    #[test]
    fn dollars_inside_quotes_or_words_are_left_alone() {
        assert_eq!(
            bind(r#"reach from "$1""#, &[]).unwrap(),
            r#"reach from "$1""#
        );
        assert_eq!(bind("reach from a$1", &[]).unwrap(), "reach from a$1");
        assert_eq!(bind("reach from $1x", &[]).unwrap(), "reach from $1x");
        assert_eq!(bind("stats -- $1", &[]).unwrap(), "stats -- $1");
    }

    #[test]
    fn wrong_parameter_counts_are_errors() {
        assert!(bind("reach from $2", &p(&["a"])).is_err());
        assert!(bind("reach from $1", &p(&["a", "b"])).is_err());
        assert!(bind("reach from $0", &p(&["a"])).is_err());
    }

    #[test]
    fn values_round_trip() {
        let vals = [
            Value::Null,
            Value::Text("é x".into()),
            Value::Int(-5),
            Value::Date(20605),
        ];
        let mut b = Body::default();
        for v in &vals {
            b.value(v);
        }
        let mut f = Fields::new(&b.0);
        for v in &vals {
            assert_eq!(&f.value().unwrap(), v);
        }
    }

    #[test]
    fn framing_round_trips_and_limits_size() {
        let mut buf = Vec::new();
        write_message(&mut buf, PING, &7u64.to_be_bytes()).unwrap();
        assert_eq!(buf[..5], [b'P', 0, 0, 0, 8]);
        let (ty, body) = read_message(&mut buf.as_slice(), 64).unwrap();
        assert_eq!((ty, Fields::new(&body).u64().unwrap()), (PING, 7));
        assert!(matches!(
            read_message(&mut buf.as_slice(), 4),
            Err(ReadError::TooLarge(8))
        ));
        assert!(matches!(
            read_message(&mut [].as_slice(), 64),
            Err(ReadError::Closed)
        ));
    }
}

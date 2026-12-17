//! Bencode encoding and decoding (BEP 3).

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(BTreeMap<Vec<u8>, Value>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    UnexpectedEof,
    InvalidByte(usize),
    InvalidInt(usize),
    TooDeep,
    TrailingData(usize),
    NotADict,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnexpectedEof => write!(f, "unexpected end of bencoded data"),
            Error::InvalidByte(p) => write!(f, "invalid byte at offset {p}"),
            Error::InvalidInt(p) => write!(f, "invalid integer at offset {p}"),
            Error::TooDeep => write!(f, "bencoded data nested too deeply"),
            Error::TrailingData(p) => write!(f, "trailing data at offset {p}"),
            Error::NotADict => write!(f, "expected a dictionary"),
        }
    }
}

impl std::error::Error for Error {}

impl Value {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, Value>> {
        match self {
            Value::Dict(d) => Some(d),
            _ => None,
        }
    }
    /// Look up `key` if this value is a dictionary.
    pub fn get(&self, key: &[u8]) -> Option<&Value> {
        self.as_dict().and_then(|d| d.get(key))
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Bytes(v.as_bytes().to_vec())
    }
}
impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Value::Bytes(v)
    }
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn peek(&self) -> Result<u8, Error> {
        self.buf.get(self.pos).copied().ok_or(Error::UnexpectedEof)
    }

    fn int_until(&mut self, end: u8) -> Result<i64, Error> {
        let start = self.pos;
        let rel = self.buf[start..]
            .iter()
            .position(|&b| b == end)
            .ok_or(Error::UnexpectedEof)?;
        let digits = &self.buf[start..start + rel];
        let s = std::str::from_utf8(digits).map_err(|_| Error::InvalidInt(start))?;
        let v: i64 = s.parse().map_err(|_| Error::InvalidInt(start))?;
        self.pos = start + rel + 1;
        Ok(v)
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let start = self.pos;
        let len = self.int_until(b':')?;
        let len = usize::try_from(len).map_err(|_| Error::InvalidInt(start))?;
        let end = self.pos.checked_add(len).ok_or(Error::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(Error::UnexpectedEof);
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn value(&mut self, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        match self.peek()? {
            b'i' => {
                self.pos += 1;
                Ok(Value::Int(self.int_until(b'e')?))
            }
            b'l' => {
                self.pos += 1;
                let mut list = Vec::new();
                while self.peek()? != b'e' {
                    list.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(list))
            }
            b'd' => {
                self.pos += 1;
                let mut dict = BTreeMap::new();
                while self.peek()? != b'e' {
                    let key = self.bytes()?.to_vec();
                    let val = self.value(depth + 1)?;
                    dict.insert(key, val);
                }
                self.pos += 1;
                Ok(Value::Dict(dict))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.bytes()?.to_vec())),
            _ => Err(Error::InvalidByte(self.pos)),
        }
    }
}

/// Decode a complete bencoded value; trailing bytes are an error.
pub fn decode(buf: &[u8]) -> Result<Value, Error> {
    let (v, used) = decode_prefix(buf)?;
    if used != buf.len() {
        return Err(Error::TrailingData(used));
    }
    Ok(v)
}

/// Decode one value from the start of `buf`, returning it and the bytes consumed.
pub fn decode_prefix(buf: &[u8]) -> Result<(Value, usize), Error> {
    let mut d = Decoder { buf, pos: 0 };
    let v = d.value(0)?;
    Ok((v, d.pos))
}

/// Byte range of the raw encoding of `key`'s value in a top-level dictionary.
/// Needed for the info-hash, which is computed over the original bytes.
pub fn dict_value_span(buf: &[u8], key: &[u8]) -> Result<Option<Range<usize>>, Error> {
    let mut d = Decoder { buf, pos: 0 };
    if d.peek()? != b'd' {
        return Err(Error::NotADict);
    }
    d.pos += 1;
    while d.peek()? != b'e' {
        let k = d.bytes()?;
        let start = d.pos;
        d.value(1)?;
        if k == key {
            return Ok(Some(start..d.pos));
        }
    }
    Ok(None)
}

pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

pub fn encode_into(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(i) => {
            out.push(b'i');
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(b) => encode_bytes(b, out),
        Value::List(l) => {
            out.push(b'l');
            for v in l {
                encode_into(v, out);
            }
            out.push(b'e');
        }
        Value::Dict(d) => {
            out.push(b'd');
            for (k, v) in d {
                encode_bytes(k, out);
                encode_into(v, out);
            }
            out.push(b'e');
        }
    }
}

fn encode_bytes(b: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let src = b"d3:bar4:spam3:fooi-42e4:listl1:a1:bee";
        let v = decode(src).unwrap();
        assert_eq!(v.get(b"foo").unwrap().as_int(), Some(-42));
        assert_eq!(v.get(b"bar").unwrap().as_str(), Some("spam"));
        assert_eq!(v.get(b"list").unwrap().as_list().unwrap().len(), 2);
        assert_eq!(encode(&v), src);
    }

    #[test]
    fn span() {
        let src = b"d1:ai1e4:infod1:xi2ee1:zi3ee";
        let r = dict_value_span(src, b"info").unwrap().unwrap();
        assert_eq!(&src[r], b"d1:xi2ee");
        assert_eq!(dict_value_span(src, b"nope").unwrap(), None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(b"").is_err());
        assert!(decode(b"i12").is_err());
        assert!(decode(b"5:abc").is_err());
        assert!(decode(b"i1ei2e").is_err());
        assert!(decode(b"99999999999999999999:a").is_err());
        let deep = "l".repeat(1000);
        assert_eq!(decode(deep.as_bytes()), Err(Error::TooDeep));
    }
}

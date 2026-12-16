//! Line access for JSONL transcripts that can reach gigabytes.
//!
//! Lines are parsed into JSON values whose strings are capped, so a tool result
//! holding megabytes of output or a base64 image never becomes a large allocation.
//! The cap keeps more than 100,000 characters, which is all the chat ever shows.

use memchr::memrchr;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

/// Bytes kept from any one JSON string: four bytes per character covers 100,000 characters.
pub const STRING_CAP: usize = 400_000;
const BLOCK: usize = 1 << 20;
/// Lines longer than this are parsed from the file instead of a buffer.
const BIG_LINE: usize = 16 << 20;

struct LeanVisitor;

fn capped(s: &str) -> String {
    if s.len() <= STRING_CAP {
        return s.to_string();
    }
    let mut end = STRING_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

impl<'de> Visitor<'de> for LeanVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(capped(v)))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(if v.len() <= STRING_CAP { Value::String(v) } else { Value::String(capped(&v)) })
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(LeanVisitor)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Lean(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            let Lean(value) = access.next_value()?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }
}

/// A JSON value parsed with capped strings.
pub struct Lean(pub Value);

impl<'de> Deserialize<'de> for Lean {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(LeanVisitor).map(Lean)
    }
}

/// Parses any JSON with capped strings.
pub fn parse_value(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Lean>(bytes).ok().map(|l| l.0)
}

/// Parses a transcript line into the fields the reader uses.
pub fn parse_slice(bytes: &[u8]) -> Option<Value> {
    crate::record::parse_record(bytes)
}

/// Parses `[start, end)` of the file without holding the line in memory.
pub fn parse_file_range(file: &File, start: u64, end: u64) -> Option<Value> {
    let mut handle = file;
    handle.seek(SeekFrom::Start(start)).ok()?;
    let reader = BufReader::with_capacity(BLOCK, handle.take(end - start));
    let mut de = serde_json::Deserializer::from_reader(reader);
    let value = crate::record::parse_record_from(&mut de).ok()?;
    de.end().ok()?;
    Some(value)
}

/// A parsed line and the byte offset where it starts.
pub struct Line {
    pub start: u64,
    pub value: Option<Value>,
}

/// Iterates lines from `end` back to `floor`, parsing each one.
pub struct Backward {
    file: File,
    floor: u64,
    /// Bytes `[buf_start, pos)` of the file.
    buf: Vec<u8>,
    buf_start: u64,
    pos: u64,
    done: bool,
}

impl Backward {
    pub fn new(file: File, floor: u64, end: u64) -> Backward {
        Backward { file, floor, buf: Vec::new(), buf_start: end, pos: end, done: end <= floor }
    }

    fn read_at(&mut self, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let mut data = vec![0; length];
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(&mut data)?;
        Ok(data)
    }

    /// Finds the newline before `self.buf_start` by reading blocks without
    /// keeping them. Returns the offset after it, or the floor.
    fn scan_back(&mut self) -> io::Result<u64> {
        let mut at = self.buf_start;
        while at > self.floor {
            let size = BLOCK.min((at - self.floor) as usize);
            let block = self.read_at(at - size as u64, size)?;
            if let Some(i) = memrchr(b'\n', &block) {
                return Ok(at - size as u64 + i as u64 + 1);
            }
            at -= size as u64;
        }
        Ok(self.floor)
    }

    fn next_line(&mut self) -> io::Result<Option<Line>> {
        loop {
            if self.done {
                return Ok(None);
            }
            let local = (self.pos - self.buf_start) as usize;
            if let Some(i) = memrchr(b'\n', &self.buf[..local]) {
                let start = self.buf_start + i as u64 + 1;
                let empty = i + 1 == local;
                let value = if empty { None } else { parse_slice(&self.buf[i + 1..local]) };
                self.pos = self.buf_start + i as u64;
                if empty {
                    continue;
                }
                return Ok(Some(Line { start, value }));
            }
            if self.buf_start <= self.floor {
                // The remaining bytes are the first line in range.
                self.done = true;
                if local == 0 {
                    return Ok(None);
                }
                let value = parse_slice(&self.buf[..local]);
                return Ok(Some(Line { start: self.floor, value }));
            }
            if local >= BIG_LINE {
                let start = self.scan_back()?;
                let value = parse_file_range(&self.file, start, self.pos);
                if start <= self.floor {
                    self.done = true;
                } else {
                    self.pos = start - 1;
                    self.buf.clear();
                    self.buf_start = self.pos;
                }
                return Ok(Some(Line { start, value }));
            }
            // Grow the buffer backwards, doubling so long lines stay linear.
            let size = BLOCK.max(local).min((self.buf_start - self.floor) as usize);
            let mut block = self.read_at(self.buf_start - size as u64, size)?;
            self.buf.truncate(local);
            block.extend_from_slice(&self.buf);
            self.buf = block;
            self.buf_start -= size as u64;
        }
    }
}

impl Iterator for Backward {
    type Item = Line;
    fn next(&mut self) -> Option<Line> {
        self.next_line().ok().flatten()
    }
}

/// Every line of a zstd-compressed transcript, numbered from zero.
pub fn compressed_records(path: &std::path::Path) -> io::Result<Vec<(u64, Value)>> {
    let file = File::open(path)?;
    let decoder =
        ruzstd::StreamingDecoder::new(BufReader::new(file)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut reader = BufReader::with_capacity(BLOCK, decoder);
    let mut records = Vec::new();
    let mut line = Vec::new();
    let mut index = 0u64;
    loop {
        line.clear();
        let read = io::BufRead::read_until(&mut reader, b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        // Python's enumerate counts only records that parsed.
        if let Some(value) = parse_slice(&line) {
            records.push((index, value));
            index += 1;
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lines(text: &[u8], floor: u64) -> Vec<(u64, Option<Value>)> {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(text).unwrap();
        let end = text.len() as u64;
        Backward::new(file, floor, end).map(|l| (l.start, l.value)).collect()
    }

    #[test]
    fn reads_lines_backwards_with_partial_tail() {
        let big = format!("{{\"content\":\"{}\"}}", "한글".repeat(40000));
        let text = format!("{big}\n{{\"content\":\"last\"}}\n{{\"partial\":");
        let found = lines(text.as_bytes(), 0);
        assert_eq!(found.len(), 3);
        assert!(found[0].1.is_none());
        assert_eq!(found[1].1.as_ref().unwrap()["content"], "last");
        assert_eq!(found[1].0, big.len() as u64 + 1);
        assert_eq!(found[2].0, 0);
        assert_eq!(found[2].1.as_ref().unwrap()["content"].as_str().unwrap().len(), 240000);
    }

    #[test]
    fn caps_large_strings_on_char_boundaries() {
        let text = format!("{{\"content\":\"{}\"}}\n", "é".repeat(STRING_CAP));
        let found = lines(text.as_bytes(), 0);
        let s = found[0].1.as_ref().unwrap()["content"].as_str().unwrap().to_string();
        assert_eq!(s.len(), STRING_CAP);
    }

    #[test]
    fn handles_lines_bigger_than_the_buffer_limit() {
        let huge = format!("{{\"step_index\":1,\"blob\":\"{}\"}}", "x".repeat(BIG_LINE + 10));
        let text = format!("{{\"step_index\":0}}\n{huge}\n{{\"step_index\":2}}\n");
        let found = lines(text.as_bytes(), 0);
        let numbers: Vec<_> = found.iter().map(|l| l.1.as_ref().unwrap()["step_index"].as_i64().unwrap()).collect();
        assert_eq!(numbers, vec![2, 1, 0]);
        assert_eq!(found[1].0, 17);
    }

    #[test]
    fn respects_floor() {
        let text = b"{\"uuid\":0}\n{\"uuid\":1}\n{\"uuid\":2}\n";
        let found = lines(text, 11);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].0, 11);
    }
}

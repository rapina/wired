//! Transcript records parsed into only the fields the reader uses.
//!
//! Tool inputs and outputs, usage statistics and Claude's copy of each tool
//! result are skipped while parsing, which is several times faster than
//! building a full JSON value. Unexpected types become null instead of failing
//! the line, and the result is converted back to a JSON value of the same shape.

use crate::lines::Lean;
use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize as DeriveDeserialize;
use serde_json::{Map, Value};
use std::fmt;
use std::marker::PhantomData;

impl Default for Lean {
    fn default() -> Lean {
        Lean(Value::Null)
    }
}

/// An object field that tolerates any other JSON type by ignoring it.
struct Obj<T>(Option<T>);

impl<T> Default for Obj<T> {
    fn default() -> Self {
        Obj(None)
    }
}

struct ObjVisitor<T>(PhantomData<T>);

macro_rules! ignore_scalars {
    ($value:ty, $none:expr) => {
        fn visit_bool<E>(self, _: bool) -> Result<$value, E> {
            Ok($none)
        }
        fn visit_i64<E>(self, _: i64) -> Result<$value, E> {
            Ok($none)
        }
        fn visit_u64<E>(self, _: u64) -> Result<$value, E> {
            Ok($none)
        }
        fn visit_f64<E>(self, _: f64) -> Result<$value, E> {
            Ok($none)
        }
        fn visit_unit<E>(self) -> Result<$value, E> {
            Ok($none)
        }
        fn visit_none<E>(self) -> Result<$value, E> {
            Ok($none)
        }
    };
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjVisitor<T> {
    type Value = Obj<T>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    ignore_scalars!(Obj<T>, Obj(None));
    fn visit_str<E>(self, _: &str) -> Result<Obj<T>, E> {
        Ok(Obj(None))
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Obj<T>, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Obj<T>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Obj(None))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Obj<T>, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(|t| Obj(Some(t)))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Obj<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ObjVisitor(PhantomData))
    }
}

/// A list of objects; other elements and other types are dropped.
struct List<T>(Option<Vec<T>>);

impl<T> Default for List<T> {
    fn default() -> Self {
        List(None)
    }
}

struct ListVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for ListVisitor<T> {
    type Value = List<T>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    ignore_scalars!(List<T>, List(None));
    fn visit_str<E>(self, _: &str) -> Result<List<T>, E> {
        Ok(List(None))
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<List<T>, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<List<T>, A::Error> {
        let mut items = Vec::new();
        while let Some(Obj(item)) = seq.next_element::<Obj<T>>()? {
            items.extend(item);
        }
        Ok(List(Some(items)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<List<T>, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(List(None))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for List<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ListVisitor(PhantomData))
    }
}

/// Message content: a string, or a list of typed parts.
enum Content {
    Missing,
    Text(Value),
    Parts(Vec<Part>),
}

impl Default for Content {
    fn default() -> Content {
        Content::Missing
    }
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Lists keep their object parts; strings stay text; anything else is dropped.
        struct ContentVisitor;
        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = Content;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("message content")
            }
            ignore_scalars!(Content, Content::Missing);
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Content, E> {
                Ok(Content::Text(Lean::deserialize(de::value::StrDeserializer::<E>::new(v))?.0))
            }
            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Content, D::Error> {
                d.deserialize_any(self)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Content, A::Error> {
                let List(parts) = ListVisitor::<Part>(PhantomData).visit_seq(seq)?;
                Ok(Content::Parts(parts.unwrap_or_default()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Content, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Content::Missing)
            }
        }
        d.deserialize_any(ContentVisitor)
    }
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Part {
    #[serde(rename = "type")]
    kind: Lean,
    text: Lean,
    id: Lean,
    name: Lean,
    tool_use_id: Lean,
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Message {
    role: Lean,
    content: Content,
    phase: Lean,
    channel: Lean,
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Item {
    #[serde(rename = "type")]
    kind: Lean,
    id: Lean,
    role: Lean,
    phase: Lean,
    channel: Lean,
    content: Content,
    internal_chat_message_metadata_passthrough: Lean,
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Payload {
    #[serde(rename = "type")]
    kind: Lean,
    item: Obj<Item>,
    message: Lean,
    id: Lean,
    role: Lean,
    phase: Lean,
    channel: Lean,
    call_id: Lean,
    name: Lean,
    content: Content,
    internal_chat_message_metadata_passthrough: Lean,
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Call {
    name: Lean,
}

#[derive(DeriveDeserialize, Default)]
#[serde(default)]
struct Record {
    #[serde(rename = "type")]
    kind: Lean,
    timestamp: Lean,
    created_at: Lean,
    uuid: Lean,
    id: Lean,
    role: Lean,
    #[serde(rename = "isSidechain")]
    is_sidechain: Lean,
    #[serde(rename = "isMeta")]
    is_meta: Lean,
    source: Lean,
    status: Lean,
    step_index: Lean,
    content: Lean,
    tool_calls: List<Call>,
    payload: Obj<Payload>,
    message: Obj<Message>,
}

struct Out(Map<String, Value>);

impl Out {
    fn new() -> Out {
        Out(Map::new())
    }
    fn put(mut self, key: &str, value: Lean) -> Out {
        if !value.0.is_null() {
            self.0.insert(key.to_string(), value.0);
        }
        self
    }
    fn value(mut self, key: &str, value: Value) -> Out {
        self.0.insert(key.to_string(), value);
        self
    }
    fn content(self, content: Content) -> Out {
        match content {
            Content::Missing => self,
            Content::Text(text) => self.value("content", text),
            Content::Parts(parts) => {
                let parts = parts
                    .into_iter()
                    .map(|p| {
                        Value::Object(
                            Out::new()
                                .put("type", p.kind)
                                .put("text", p.text)
                                .put("id", p.id)
                                .put("name", p.name)
                                .put("tool_use_id", p.tool_use_id)
                                .0,
                        )
                    })
                    .collect();
                self.value("content", Value::Array(parts))
            }
        }
    }
    fn done(self) -> Value {
        Value::Object(self.0)
    }
}

impl Record {
    fn into_value(self) -> Value {
        let mut out = Out::new()
            .put("type", self.kind)
            .put("timestamp", self.timestamp)
            .put("created_at", self.created_at)
            .put("uuid", self.uuid)
            .put("id", self.id)
            .put("role", self.role)
            .put("isSidechain", self.is_sidechain)
            .put("isMeta", self.is_meta)
            .put("source", self.source)
            .put("status", self.status)
            .put("step_index", self.step_index)
            .put("content", self.content);
        if let List(Some(calls)) = self.tool_calls {
            let calls = calls.into_iter().map(|c| Out::new().put("name", c.name).done()).collect();
            out = out.value("tool_calls", Value::Array(calls));
        }
        if let Obj(Some(p)) = self.payload {
            let mut payload = Out::new()
                .put("type", p.kind)
                .put("message", p.message)
                .put("id", p.id)
                .put("role", p.role)
                .put("phase", p.phase)
                .put("channel", p.channel)
                .put("call_id", p.call_id)
                .put("name", p.name)
                .put("internal_chat_message_metadata_passthrough", p.internal_chat_message_metadata_passthrough)
                .content(p.content);
            if let Obj(Some(item)) = p.item {
                let item = Out::new()
                    .put("type", item.kind)
                    .put("id", item.id)
                    .put("role", item.role)
                    .put("phase", item.phase)
                    .put("channel", item.channel)
                    .put("internal_chat_message_metadata_passthrough", item.internal_chat_message_metadata_passthrough)
                    .content(item.content);
                payload = payload.value("item", item.done());
            }
            out = out.value("payload", payload.done());
        }
        if let Obj(Some(m)) = self.message {
            let message = Out::new().put("role", m.role).put("phase", m.phase).put("channel", m.channel).content(m.content);
            out = out.value("message", message.done());
        }
        out.done()
    }
}

/// Parses one transcript line, keeping only the fields the reader looks at.
pub fn parse_record(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Record>(bytes).ok().map(Record::into_value)
}

pub fn parse_record_from<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    Record::deserialize(d).map(Record::into_value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_used_fields_and_drops_tool_payloads() {
        let line = json!({
            "type": "user", "timestamp": "t", "uuid": "u", "toolUseResult": {"stdout": "big"},
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "x", "content": "private"},
                {"type": "text", "text": "hi"}, "stray"
            ]}
        });
        let value = parse_record(line.to_string().as_bytes()).unwrap();
        assert_eq!(
            value,
            json!({"type": "user", "timestamp": "t", "uuid": "u", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "x"}, {"type": "text", "text": "hi"}
            ]}})
        );
    }

    #[test]
    fn unexpected_types_do_not_fail_the_line() {
        let line = br#"{"type":"response_item","payload":"oops","message":[1,2],"tool_calls":{"a":1}}"#;
        assert_eq!(parse_record(line).unwrap(), json!({"type": "response_item"}));
        let line = br#"{"type":"response_item","payload":{"type":"message","content":"plain","item":5}}"#;
        assert_eq!(parse_record(line).unwrap()["payload"], json!({"type": "message", "content": "plain"}));
    }
}

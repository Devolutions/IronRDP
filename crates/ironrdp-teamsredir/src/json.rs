//! JSON text handling shared by the channels.
//!
//! Every channel in this crate carries one JSON text per dynamic channel message.
//! Encoders write members in the order Windows App does, so the output is built by hand rather than through
//! `serde_json::Value`, whose objects sort their keys.

use alloc::string::{String, ToString as _};

use ironrdp_core::{DecodeError, DecodeResult, EncodeResult, ReadCursor, WriteCursor, ensure_size, invalid_field_err};
use serde_json::{Map, Value};

/// Reads the rest of a channel message as UTF-8 text, dropping trailing NUL terminators.
pub(crate) fn read_text<'de>(src: &mut ReadCursor<'de>, context: &'static str) -> DecodeResult<&'de str> {
    let bytes = src.read_slice(src.len());
    let end = bytes.iter().rposition(|&byte| byte != 0).map_or(0, |last| last + 1);
    core::str::from_utf8(&bytes[..end]).map_err(|_| invalid_field_err!(context, "text", "message is not valid UTF-8"))
}

/// Parses a JSON text whose top-level value must be an object.
pub(crate) fn parse_object(text: &str, context: &'static str) -> DecodeResult<Map<String, Value>> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(invalid_field_err!(
            context,
            "text",
            "top-level JSON value is not an object"
        )),
        Err(_) => Err(invalid_field_err!(context, "text", "message is not valid JSON")),
    }
}

/// Returns an error naming a member whose JSON type is not the one the protocol requires.
pub(crate) fn wrong_type(context: &'static str, member: &'static str) -> DecodeError {
    invalid_field_err!(context, member, "member has the wrong JSON type")
}

/// Writes `text`, followed by a NUL terminator when `nul_terminated` is set.
pub(crate) fn encode_text(dst: &mut WriteCursor<'_>, text: &str, nul_terminated: bool) -> EncodeResult<()> {
    ensure_size!(in: dst, size: text.len() + usize::from(nul_terminated));
    dst.write_slice(text.as_bytes());
    if nul_terminated {
        dst.write_u8(0);
    }
    Ok(())
}

/// Builds a compact JSON object with members in insertion order.
pub(crate) struct ObjectWriter {
    out: String,
    empty: bool,
}

impl ObjectWriter {
    pub(crate) fn new() -> Self {
        Self {
            out: String::from("{"),
            empty: true,
        }
    }

    fn key(&mut self, key: &str) -> &mut String {
        if !self.empty {
            self.out.push(',');
        }
        self.empty = false;
        write_string(&mut self.out, key);
        self.out.push(':');
        &mut self.out
    }

    pub(crate) fn string(&mut self, key: &str, value: &str) -> &mut Self {
        write_string(self.key(key), value);
        self
    }

    pub(crate) fn unsigned(&mut self, key: &str, value: u64) -> &mut Self {
        self.key(key).push_str(&value.to_string());
        self
    }

    pub(crate) fn signed(&mut self, key: &str, value: i64) -> &mut Self {
        self.key(key).push_str(&value.to_string());
        self
    }

    pub(crate) fn boolean(&mut self, key: &str, value: bool) -> &mut Self {
        self.key(key).push_str(if value { "true" } else { "false" });
        self
    }

    pub(crate) fn value(&mut self, key: &str, value: &Value) -> &mut Self {
        write_value(self.key(key), value);
        self
    }

    pub(crate) fn object(&mut self, key: &str, value: &Map<String, Value>) -> &mut Self {
        write_object(self.key(key), value);
        self
    }

    /// Writes a member whose value is another writer's finished object.
    pub(crate) fn nested(&mut self, key: &str, value: ObjectWriter) -> &mut Self {
        let nested = value.finish();
        self.key(key).push_str(&nested);
        self
    }

    /// Writes every member of `members`.
    pub(crate) fn members(&mut self, members: &Map<String, Value>) -> &mut Self {
        for (key, value) in members {
            self.value(key, value);
        }
        self
    }

    pub(crate) fn finish(mut self) -> String {
        self.out.push('}');
        self.out
    }
}

/// Writes a JSON value in compact form.
pub(crate) fn write_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        // A serde_json number's display form is its JSON form.
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    out.push(',');
                }
                write_value(out, item);
            }
            out.push(']');
        }
        Value::Object(object) => write_object(out, object),
    }
}

fn write_object(out: &mut String, object: &Map<String, Value>) {
    out.push('{');
    for (index, (key, value)) in object.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        write_string(out, key);
        out.push(':');
        write_value(out, value);
    }
    out.push('}');
}

/// Writes a JSON string, escaping quotes, backslashes, and control characters.
pub(crate) fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            control if control < '\u{20}' => {
                let code = u32::from(control);
                out.push_str("\\u00");
                out.push(char::from_digit(code >> 4, 16).unwrap_or('0'));
                out.push(char::from_digit(code & 0xF, 16).unwrap_or('0'));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

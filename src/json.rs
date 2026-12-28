//! JSON values, read and written exactly as System.Text.Json reads and writes them, so replies, journal files
//! and hashes match the C# server byte for byte.
//!
//! - Numbers keep the text they were read with (12.50000, 1E-05), as JsonNode does.
//! - Objects keep member order. Lookups are ordinal and case-sensitive.
//! - The reader allows at most 64 levels of nesting, the System.Text.Json default, and words its errors as the
//!   .NET reader does, with the line and byte position of the offending character.

use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// The number's JSON text.
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Object),
}

/// A JSON object: members in order. Setting an existing member replaces it in place, as JsonObject does.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Object(Vec<(String, Value)>);

impl Object {
    pub fn new() -> Self {
        Object(Vec::new())
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k == key)
    }

    pub fn insert(&mut self, key: impl Into<String>, value: Value) {
        let key = key.into();
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key, value)),
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let index = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(index).1)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0.iter().map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|(k, _)| k)
    }
}

impl<K: Into<String>> FromIterator<(K, Value)> for Object {
    fn from_iter<I: IntoIterator<Item = (K, Value)>>(iter: I) -> Self {
        let mut object = Object::new();
        for (key, value) in iter {
            object.insert(key, value);
        }
        object
    }
}

impl Value {
    pub fn str(text: impl Into<String>) -> Value {
        Value::String(text.into())
    }

    pub fn int(value: i64) -> Value {
        Value::Number(value.to_string())
    }

    pub fn opt_str(text: Option<&str>) -> Value {
        text.map(Value::str).unwrap_or(Value::Null)
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut Object> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    /// node[key] for an object; None for any other kind or a missing member.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_object().and_then(|o| o.get(key))
    }
}

/// The text JsonNode.ToString() gives: a string's own text, otherwise its JSON (indented for objects and arrays).
pub fn node_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_indented(Encoder::Default),
    }
}

/// The message .NET gives when a member is read from a node that is not an object.
pub const NOT_AN_OBJECT: &str = "The node must be of type 'JsonObject'.";

/// node?[name] as .NET evaluates it: absent or null gives None, an object gives its member, and any other kind
/// fails with InvalidOperationException, which the tool boundary reports as UNEXPECTED_RESPONSE.
pub fn at<'a>(node: Option<&'a Value>, name: &str) -> Result<Option<&'a Value>, crate::error::Fault> {
    match node {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(o)) => Ok(o.get(name)),
        Some(_) => Err(crate::error::Fault::Unexpected(NOT_AN_OBJECT.to_string())),
    }
}

/// A member's text when the node is an object and the member a string.
pub fn text_of<'a>(node: Option<&'a Value>, name: &str) -> Result<Option<&'a str>, crate::error::Fault> {
    Ok(at(node, name)?.and_then(Value::as_str))
}

/// A member's value when the node is an object and the member a boolean.
pub fn bool_of(node: Option<&Value>, name: &str) -> Result<Option<bool>, crate::error::Fault> {
    Ok(at(node, name)?.and_then(Value::as_bool))
}

/// A member as a whole number, as FerryTransfers.Long reads it.
pub fn long_of(node: Option<&Value>, name: &str) -> Result<Option<i64>, crate::error::Fault> {
    Ok(match at(node, name)? {
        Some(Value::Number(text)) => parse_long(text),
        _ => None,
    })
}

/// How many objects and arrays a value nests, itself included.
pub fn depth(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.iter().map(|(_, v)| depth(v)).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// The "X" format, {0x00000000,0x0000,0x0000,{0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00}}, with white space anywhere.
fn guid_x(text: &str) -> Option<String> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let (head, tail) = text.strip_prefix('{')?.strip_suffix("}}")?.split_once(",{")?;
    let head: Vec<&str> = head.split(',').collect();
    let tail: Vec<&str> = tail.split(',').collect();
    if head.len() != 3 || tail.len() != 8 {
        return None;
    }
    let mut out = String::new();
    for (part, digits) in head.into_iter().zip([8, 4, 4]).chain(tail.into_iter().map(|part| (part, 2))) {
        let hex = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X"))?;
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let number = u32::from_str_radix(hex, 16).ok()?;
        let padded = format!("{number:0digits$x}");
        if padded.len() > digits {
            return None;
        }
        out.push_str(&padded);
    }
    Some(out)
}

/// Guid.TryParse then ToString("N"): accepts the D, N, B, P and X formats with surrounding white space.
pub fn normalize_guid(text: Option<&str>) -> Option<String> {
    let text = text?.trim();
    if text.starts_with('{') && text.contains(',') {
        return guid_x(text);
    }
    let inner = if (text.starts_with('{') && text.ends_with('}')) || (text.starts_with('(') && text.ends_with(')')) {
        if text.len() < 2 {
            return None;
        }
        &text[1..text.len() - 1]
    } else {
        text
    };
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let compact = if inner.len() == 32 && inner.len() == text.len() {
        inner.to_string()
    } else if inner.len() == 36 {
        let groups: Vec<&str> = inner.split('-').collect();
        if groups.len() != 5 || groups.iter().map(|g| g.len()).collect::<Vec<_>>() != [8, 4, 4, 4, 12] {
            return None;
        }
        groups.concat()
    } else {
        return None;
    };
    if !hex(&compact) {
        return None;
    }
    Some(compact.to_ascii_lowercase())
}

/// An object value from pairs, in order.
pub fn obj<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Object(pairs.into_iter().collect())
}

/// long.TryParse with a leading sign allowed and nothing else.
pub fn parse_long(text: &str) -> Option<i64> {
    let body = text.strip_prefix(['-', '+']).unwrap_or(text);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).parse::<i64>().ok()
}

/// JavaScript truthiness, as JsonFacts.Truthy: absent, null, false, 0 and "" are false.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.parse::<f64>().map(|d| d != 0.0 && !d.is_nan()).unwrap_or(true),
        Some(_) => true,
    }
}

// ---- Equality ------------------------------------------------------------------------------------

/// JsonNode.DeepEquals: numbers compare by value (1.0 equals 1), objects ignore member order, null equals absent.
pub fn deep_equals(left: Option<&Value>, right: Option<&Value>) -> bool {
    let left = left.filter(|v| !v.is_null());
    let right = right.filter(|v| !v.is_null());
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => equals(a, b),
        _ => false,
    }
}

fn equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (normalize_number(x), normalize_number(y)) {
            (Some(x), Some(y)) => x == y,
            // An exponent too large to compute with: only the same text is known to be the same number.
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| equals(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(key, value)| y.get(key).is_some_and(|other| equals(value, other)))
        }
        _ => false,
    }
}

/// Sign, significant digits and scale of a JSON number text, compared without floating point. None when the exponent
/// does not fit.
fn normalize_number(text: &str) -> Option<(bool, String, i64)> {
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], rest[at + 1..].trim_start_matches('+').parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}").trim_start_matches('0').to_string();
    if digits.is_empty() {
        return Some((false, String::new(), 0));
    }
    let mut scale = exponent.checked_sub(fraction.len() as i64)?;
    while digits.ends_with('0') {
        digits.pop();
        scale = scale.checked_add(1)?;
    }
    Some((negative, digits, scale))
}

// ---- Writing -------------------------------------------------------------------------------------

/// Which System.Text.Json encoder a text is written with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoder {
    /// JavaScriptEncoder.Default: every non-ASCII character and the HTML-sensitive characters are escaped.
    Default,
    /// JavaScriptEncoder.UnsafeRelaxedJsonEscaping: readable text; only what JSON and the encoder's table require.
    Relaxed,
}

fn escaped(c: u32, encoder: Encoder) -> bool {
    match encoder {
        Encoder::Default => c < 0x20 || c >= 0x7F || matches!(c, 0x22 | 0x26 | 0x27 | 0x2B | 0x3C | 0x3E | 0x5C | 0x60),
        Encoder::Relaxed => {
            if c > 0xFFFF {
                return true;
            }
            let point = c as u16;
            crate::escape_table::RELAXED_ESCAPED
                .binary_search_by(|&(low, high)| {
                    if high < point {
                        std::cmp::Ordering::Less
                    } else if low > point {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        }
    }
}

/// Appends the escaped content of a JSON string, without quotes.
pub fn escape_into(out: &mut String, text: &str, encoder: Encoder) {
    for ch in text.chars() {
        let c = ch as u32;
        if !escaped(c, encoder) {
            out.push(ch);
            continue;
        }
        match c {
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0A => out.push_str("\\n"),
            0x0C => out.push_str("\\f"),
            0x0D => out.push_str("\\r"),
            0x5C => out.push_str("\\\\"),
            0x22 if encoder == Encoder::Relaxed => out.push_str("\\\""),
            _ => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{:04X}", unit);
                }
            }
        }
    }
}

/// JsonEncodedText.Encode: the escaped content without quotes.
pub fn encode_text(text: &str, encoder: Encoder) -> String {
    let mut out = String::with_capacity(text.len());
    escape_into(&mut out, text, encoder);
    out
}

pub fn quote(out: &mut String, text: &str, encoder: Encoder) {
    out.push('"');
    escape_into(out, text, encoder);
    out.push('"');
}

/// A JSON string literal for text.
pub fn quoted(text: &str, encoder: Encoder) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    quote(&mut out, text, encoder);
    out
}

impl Value {
    /// JsonNode.ToJsonString(): compact, default encoder.
    pub fn to_text(&self) -> String {
        self.to_text_with(Encoder::Default)
    }

    pub fn to_text_with(&self, encoder: Encoder) -> String {
        let mut out = String::new();
        write_compact(&mut out, self, encoder);
        out
    }

    /// WriteIndented: two spaces per level, CRLF (Environment.NewLine on Windows), "key": value.
    pub fn to_indented(&self, encoder: Encoder) -> String {
        let mut out = String::new();
        write_indented(&mut out, self, encoder, 0);
        out
    }
}

pub fn write_compact(out: &mut String, value: &Value, encoder: Encoder) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(n),
        Value::String(s) => quote(out, s, encoder),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_compact(out, item, encoder);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                quote(out, key, encoder);
                out.push(':');
                write_compact(out, item, encoder);
            }
            out.push('}');
        }
    }
}

fn newline(out: &mut String, depth: usize) {
    out.push_str("\r\n");
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_indented(out: &mut String, value: &Value, encoder: Encoder, depth: usize) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_indented(out, item, encoder, depth + 1);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                quote(out, key, encoder);
                out.push_str(": ");
                write_indented(out, item, encoder, depth + 1);
            }
            newline(out, depth);
            out.push('}');
        }
        other => write_compact(out, other, encoder),
    }
}

/// A .NET float (single) as System.Text.Json writes it: shortest round-trip digits, plain up to nine integer
/// digits, otherwise "d.dddE+XX". The C# SDK types progress values as float.
pub fn dotnet_single(value: i64) -> String {
    let f = value as f32;
    if f == 0.0 {
        return "0".to_string();
    }
    let exp_form = format!("{:e}", f);
    let (mantissa, exponent) = exp_form.split_once('e').unwrap_or((&exp_form, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let sign = if mantissa.starts_with('-') { "-" } else { "" };
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let scale = exponent + 1;
    if scale > 9 || scale < -4 {
        let mut text = String::from(sign);
        text.push_str(&digits[..1]);
        if digits.len() > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        let _ = write!(text, "E{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs());
        text
    } else if scale <= 0 {
        format!("{sign}0.{}{}", "0".repeat((-scale) as usize), digits)
    } else if digits.len() as i32 <= scale {
        format!("{sign}{}{}", digits, "0".repeat((scale - digits.len() as i32) as usize))
    } else {
        format!("{sign}{}.{}", &digits[..scale as usize], &digits[scale as usize..])
    }
}

// ---- Reading -------------------------------------------------------------------------------------

/// System.Text.Json's default maximum depth.
pub const MAX_DEPTH: usize = 64;

#[derive(Clone, Copy, Default)]
pub struct ReadOptions {
    pub comments: bool,
    pub trailing_commas: bool,
}

/// A reader error worded as JsonReaderException, with " LineNumber: n | BytePositionInLine: m." appended.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadError(pub String);

/// JsonNode.Parse: strict JSON.
pub fn parse(text: &str) -> Result<Value, ReadError> {
    parse_with(text, ReadOptions::default())
}

/// Comments skipped and trailing commas allowed, as the config file is read.
pub fn parse_lenient(text: &str) -> Result<Value, ReadError> {
    parse_with(text, ReadOptions { comments: true, trailing_commas: true })
}

pub fn parse_with(text: &str, options: ReadOptions) -> Result<Value, ReadError> {
    let mut reader = Parser { bytes: text.as_bytes(), text, at: 0, options };
    reader.skip_space()?;
    if reader.at >= reader.bytes.len() {
        return Err(reader.fail_at(
            "The input does not contain any JSON tokens. Expected the input to start with a valid JSON token, when isFinalBlock is true.",
            reader.at,
        ));
    }
    let value = reader.value(0)?;
    reader.skip_space()?;
    if reader.at < reader.bytes.len() {
        let c = reader.char_at(reader.at);
        return Err(reader.fail_at(&format!("'{c}' is invalid after a single JSON value. Expected end of data."), reader.at));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    at: usize,
    options: ReadOptions,
}

impl<'a> Parser<'a> {
    fn char_at(&self, at: usize) -> String {
        let c = self.text[at..].chars().next().unwrap_or(' ');
        if (c as u32) < 0x20 { format!("0x{:02X}", c as u32) } else { c.to_string() }
    }

    fn fail_at(&self, message: &str, at: usize) -> ReadError {
        let before = &self.bytes[..at.min(self.bytes.len())];
        let line = before.iter().filter(|&&b| b == b'\n').count();
        let line_start = before.iter().rposition(|&b| b == b'\n').map(|p| p + 1).unwrap_or(0);
        ReadError(format!("{message} LineNumber: {line} | BytePositionInLine: {}.", at - line_start))
    }

    fn end_of_data(&self) -> ReadError {
        self.fail_at(
            "Expected depth to be zero at the end of the JSON payload. There is an open JSON object or array that should be closed.",
            self.at,
        )
    }

    fn skip_space(&mut self) -> Result<(), ReadError> {
        loop {
            while self.at < self.bytes.len() && matches!(self.bytes[self.at], b' ' | b'\t' | b'\n' | b'\r') {
                self.at += 1;
            }
            if self.options.comments && self.at + 1 < self.bytes.len() && self.bytes[self.at] == b'/' {
                match self.bytes[self.at + 1] {
                    b'/' => {
                        // A line comment ends at CR or LF. U+2028 and U+2029 inside one are refused, as in .NET.
                        let start = self.at;
                        while self.at < self.bytes.len() && !matches!(self.bytes[self.at], b'\n' | b'\r') {
                            if matches!(self.bytes[self.at..], [0xE2, 0x80, 0xA8 | 0xA9, ..]) {
                                return Err(self.fail_at("Found invalid line or paragraph separator character while reading a comment.", start));
                            }
                            self.at += 1;
                        }
                        continue;
                    }
                    b'*' => {
                        let start = self.at;
                        self.at += 2;
                        while self.at + 1 < self.bytes.len() && !(self.bytes[self.at] == b'*' && self.bytes[self.at + 1] == b'/') {
                            self.at += 1;
                        }
                        if self.at + 1 >= self.bytes.len() {
                            return Err(self.fail_at("Expected end of comment, but instead reached end of data.", start));
                        }
                        self.at += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            return Ok(());
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, ReadError> {
        let Some(&b) = self.bytes.get(self.at) else { return Err(self.end_of_data()) };
        match b {
            b'{' => self.object(depth + 1),
            b'[' => self.array(depth + 1),
            b'"' => Ok(Value::String(self.string()?)),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(self.fail_at(&format!("'{}' is an invalid start of a value.", self.char_at(self.at)), self.at)),
        }
    }

    fn literal(&mut self, word: &str, value: Value) -> Result<Value, ReadError> {
        for (index, expected) in word.bytes().enumerate() {
            match self.bytes.get(self.at + index) {
                Some(&b) if b == expected => {}
                Some(_) => {
                    let at = self.at + index;
                    return Err(self.fail_at(&format!("'{}' is an invalid JSON literal. Expected the literal '{word}'.", self.char_at(at)), at));
                }
                None => return Err(self.fail_at(&format!("Expected the literal '{word}', but instead reached end of data."), self.bytes.len())),
            }
        }
        self.at += word.len();
        Ok(value)
    }

    fn digit_error(&self, what: &str) -> ReadError {
        match self.bytes.get(self.at) {
            Some(_) => self.fail_at(
                &format!("'{}' is invalid within a number, immediately after {what}. Expected a digit ('0'-'9').", self.char_at(self.at)),
                self.at,
            ),
            None => self.fail_at("Expected end of a number, but instead reached end of data.", self.at),
        }
    }

    fn number(&mut self) -> Result<Value, ReadError> {
        let start = self.at;
        let sign = "a sign character ('+' or '-')";
        if self.bytes[self.at] == b'-' {
            self.at += 1;
            if !self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                return Err(self.digit_error(sign));
            }
        }
        if self.bytes[self.at] == b'0' {
            self.at += 1;
            if self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                return Err(self.fail_at(&format!("Invalid leading zero before '{}'.", self.char_at(self.at)), self.at));
            }
        } else {
            while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                self.at += 1;
            }
        }
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            if !self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                return Err(self.digit_error("a decimal point ('.')"));
            }
            while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                self.at += 1;
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                return Err(self.digit_error(sign));
            }
            while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                self.at += 1;
            }
        }
        if let Some(&b) = self.bytes.get(self.at)
            && !matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
        {
            return Err(self.fail_at(&format!("'{}' is an invalid end of a number. Expected a delimiter.", self.char_at(self.at)), self.at));
        }
        Ok(Value::Number(self.text[start..self.at].to_string()))
    }

    fn hex4(&mut self) -> Result<u16, ReadError> {
        let mut value = 0u16;
        for _ in 0..4 {
            let Some(&b) = self.bytes.get(self.at) else {
                return Err(self.fail_at("Expected end of string, but instead reached end of data.", self.at));
            };
            let Some(digit) = (b as char).to_digit(16) else {
                return Err(self.fail_at(
                    &format!("'{}' is not a hex digit following '\\u' within a JSON string. The string should be correctly escaped.", self.char_at(self.at)),
                    self.at,
                ));
            };
            value = value * 16 + digit as u16;
            self.at += 1;
        }
        Ok(value)
    }

    fn string(&mut self) -> Result<String, ReadError> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let Some(&b) = self.bytes.get(self.at) else {
                return Err(self.fail_at("Expected end of string, but instead reached end of data.", self.at));
            };
            match b {
                b'"' => {
                    self.at += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.at += 1;
                    let Some(&e) = self.bytes.get(self.at) else {
                        return Err(self.fail_at("Expected end of string, but instead reached end of data.", self.at));
                    };
                    self.at += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&unit) {
                                // A high surrogate must be followed by an escaped low surrogate.
                                if self.bytes.get(self.at) == Some(&b'\\') && self.bytes.get(self.at + 1) == Some(&b'u') {
                                    self.at += 2;
                                    let low = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&low) {
                                        return Err(self.fail_at("Cannot read invalid UTF-16 JSON text as string. Invalid surrogate value.", self.at));
                                    }
                                    char::from_u32(0x10000 + (((unit as u32) - 0xD800) << 10) + ((low as u32) - 0xDC00))
                                } else {
                                    None
                                }
                            } else {
                                char::from_u32(unit as u32)
                            };
                            match ch {
                                Some(ch) => out.push(ch),
                                None => {
                                    return Err(self.fail_at(
                                        "Cannot read incomplete UTF-16 JSON text as string with missing low surrogate.",
                                        self.at,
                                    ));
                                }
                            }
                        }
                        _ => {
                            let at = self.at - 1;
                            return Err(self.fail_at(
                                &format!("'{}' is not a valid escapable character within a JSON string. The string should be correctly escaped.", self.char_at(at)),
                                at,
                            ));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(self.fail_at(
                        &format!("'0x{b:02X}' is invalid within a JSON string. The string should be correctly escaped."),
                        self.at,
                    ));
                }
                _ => {
                    let rest = &self.text[self.at..];
                    let run = rest.find(|c: char| c == '"' || c == '\\' || (c as u32) < 0x20).unwrap_or(rest.len());
                    out.push_str(&rest[..run]);
                    self.at += run;
                }
            }
        }
    }

    fn enter(&self, depth: usize, what: &str) -> Result<(), ReadError> {
        if depth > MAX_DEPTH {
            return Err(self.fail_at(&format!("The maximum configured depth of {MAX_DEPTH} has been exceeded. Cannot read next JSON {what}."), self.at));
        }
        Ok(())
    }

    fn after_value(&mut self, close: u8) -> Result<bool, ReadError> {
        self.skip_space()?;
        match self.bytes.get(self.at) {
            Some(b',') => {
                self.at += 1;
                self.skip_space()?;
                if self.bytes.get(self.at) == Some(&close) {
                    if self.options.trailing_commas {
                        self.at += 1;
                        return Ok(true);
                    }
                    let kind = if close == b']' { "array" } else { "object" };
                    return Err(self.fail_at(
                        &format!("The JSON {kind} contains a trailing comma at the end which is not supported in this mode. Change the reader options."),
                        self.at,
                    ));
                }
                Ok(false)
            }
            Some(&b) if b == close => {
                self.at += 1;
                Ok(true)
            }
            Some(_) => Err(self.fail_at(
                &format!("'{}' is invalid after a value. Expected either ',', '}}', or ']'.", self.char_at(self.at)),
                self.at,
            )),
            None => Err(self.end_of_data()),
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, ReadError> {
        self.enter(depth, "array")?;
        self.at += 1;
        let mut items = Vec::new();
        self.skip_space()?;
        if self.bytes.get(self.at) == Some(&b']') {
            self.at += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_space()?;
            items.push(self.value(depth)?);
            if self.after_value(b']')? {
                return Ok(Value::Array(items));
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, ReadError> {
        self.enter(depth, "object")?;
        self.at += 1;
        let mut members = Object::new();
        self.skip_space()?;
        if self.bytes.get(self.at) == Some(&b'}') {
            self.at += 1;
            return Ok(Value::Object(members));
        }
        loop {
            self.skip_space()?;
            match self.bytes.get(self.at) {
                Some(b'"') => {}
                Some(_) => {
                    return Err(self.fail_at(
                        &format!("'{}' is an invalid start of a property name. Expected a '\"'.", self.char_at(self.at)),
                        self.at,
                    ));
                }
                None => return Err(self.end_of_data()),
            }
            let key = self.string()?;
            self.skip_space()?;
            match self.bytes.get(self.at) {
                Some(b':') => self.at += 1,
                Some(_) => {
                    return Err(self.fail_at(&format!("'{}' is invalid after a property name. Expected a ':'.", self.char_at(self.at)), self.at));
                }
                None => return Err(self.end_of_data()),
            }
            self.skip_space()?;
            let value = self.value(depth)?;
            // A repeated name keeps its first place and takes the last value.
            members.insert(key, value);
            if self.after_value(b'}')? {
                return Ok(Value::Object(members));
            }
        }
    }
}

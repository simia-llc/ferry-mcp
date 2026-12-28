//! Removes credential values from error text before it leaves this process (SecretRedactor), and reduces native
//! text from Ferry's error data (FerryErrorDetails).
//!
//! Every credential value a connection sent (password, token, API key and the Basic header value) is replaced
//! wherever it appears, also in its JSON-escaped forms, and the value after an "Invalid API Key" prefix is masked
//! by pattern, so a key this process does not know is still hidden. Values are matched exactly, whatever their
//! length: a very short credential also masks the same characters elsewhere, which is harder to read, never less safe.

use crate::config::{AuthType, Credentials};
use crate::dotnet_dict::OrdinalDict;
use crate::json::{self, Encoder, Object, Value};
use base64::Engine;
use fancy_regex::{Captures, Regex, RegexBuilder, Replacer};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

pub const MASK: &str = "<redacted>";

// Every value a connection in this process has sent, enumerated as 1.0.1's ConcurrentDictionary did.
fn sent() -> &'static Mutex<OrdinalDict<()>> {
    static SENT: OnceLock<Mutex<OrdinalDict<()>>> = OnceLock::new();
    SENT.get_or_init(|| Mutex::new(OrdinalDict::new()))
}

fn regex(pattern: &str) -> Regex {
    // .NET sets no limit on backtracking. The library's default of 1,000,000 steps would refuse long error text.
    RegexBuilder::new(pattern).backtrack_limit(usize::MAX).build().expect("valid pattern")
}

/// Replaces every match. If the matcher cannot finish, the whole text is masked: it might hold a secret.
fn replace(pattern: &Regex, text: &str, with: impl Replacer) -> String {
    pattern.try_replacen(text, 0, with).map_or_else(|_| MASK.to_string(), |clean| clean.into_owned())
}

fn invalid_api_key() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| regex(r#"(?i)(\bInvalid\s+API[\s_-]*Key\b\s*[:=]?\s*)("[^"]*"|'[^']*'|\S+)"#))
}

/// Remembers the values a connection sends, so error text from any later step is cleaned of them.
pub fn remember(credentials: &Credentials) {
    let mut set = sent().lock().unwrap();
    for value in values(credentials) {
        if !set.contains_key(&value) {
            set.insert(&value, ());
        }
    }
}

/// Cleans text of the given connection's values, every remembered value and the Invalid API Key pattern.
pub fn redact(text: &str, credentials: Option<&Credentials>) -> String {
    if text.is_empty() {
        return String::new();
    }
    // The pattern runs first: an exact value that matches part of the prefix ("API") must not hide the key after it.
    let mut text = replace(invalid_api_key(), text, |c: &Captures| format!("{}{}", &c[1], MASK));
    // A HashSet built from the remembered values, then the connection's own: insertion order, no duplicates.
    let mut all: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let remembered = sent().lock().unwrap().keys();
    let own = credentials.map(values).unwrap_or_default();
    for value in remembered.into_iter().chain(own) {
        if seen.insert(value.clone()) {
            all.push(value);
        }
    }
    // Longest first (UTF-16 length, a stable sort), so a value that contains another is masked whole.
    all.sort_by_key(|value| std::cmp::Reverse(value.encode_utf16().count()));
    for value in all {
        if text.contains(&value) {
            text = text.replace(&value, MASK);
        }
    }
    text
}

pub fn redact_remembered(text: &str) -> String {
    redact(text, None)
}

/// A copy of a JSON value with every string cleaned, for server records (jobs) and journal entries.
pub fn redact_strings(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut copy = Object::new();
            for (key, item) in map.iter() {
                copy.insert(key.as_str(), redact_strings(item));
            }
            Value::Object(copy)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_strings).collect()),
        Value::String(s) => Value::String(redact_remembered(s)),
        other => other.clone(),
    }
}

fn values(credentials: &Credentials) -> Vec<String> {
    let mut result = Vec::new();
    let basic = basic_value(credentials);
    for value in [credentials.password.clone(), credentials.token.clone(), credentials.api_key.clone(), basic].into_iter().flatten() {
        if value.is_empty() {
            continue;
        }
        // The same value as it reads inside JSON text serialized before cleaning, with the default and the relaxed encoder.
        let forms: Vec<String> = [Encoder::Default, Encoder::Relaxed].iter().map(|encoder| json::encode_text(&value, *encoder)).collect();
        result.push(value.clone());
        for escaped in forms {
            if escaped != value {
                result.push(escaped);
            }
        }
    }
    result
}

/// The Basic Authorization value carries the password in Base64; an echo of the header must not expose it.
pub fn basic_value(credentials: &Credentials) -> Option<String> {
    match (&credentials.kind, &credentials.password) {
        (AuthType::Basic, Some(password)) => {
            let user = credentials.username.clone().unwrap_or_default();
            Some(base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}").as_bytes()))
        }
        _ => None,
    }
}

// ---- Ferry error data ----------------------------------------------------------------------------

const ALLOWED: [(&str, &[&str]); 4] = [
    ("Diagnostics", &["Code", "Severity", "File", "StartLine", "StartColumn", "EndLine", "EndColumn", "Message"]),
    ("Conflicts", &["LibraryId", "ExpectedDigest", "ObservedDigest"]),
    ("Operations", &["OperationId", "Phase"]),
    ("CleanupErrors", &["Action", "Code", "Message"]),
];

/// The part of Ferry's oErrorData an AI client may see. Only listed tables and fields pass; other tables are counted.
pub fn safe_error_data(error_data: Option<&Value>) -> Option<Value> {
    let data = match error_data {
        Some(Value::Object(map)) if !map.is_empty() => map,
        _ => return None,
    };
    let mut safe = Object::new();
    let mut omitted = 0i64;
    for (table, rows) in data.iter() {
        let fields = ALLOWED.iter().find(|(name, _)| *name == table).map(|(_, fields)| *fields);
        let (Some(fields), Value::Array(array)) = (fields, rows) else {
            omitted += 1;
            continue;
        };
        let mut kept = Vec::new();
        for row in array {
            let Value::Object(row) = row else { continue };
            let mut clean = Object::new();
            for field in fields {
                let Some(value) = row.get(*field) else { continue };
                if value.is_null() {
                    continue;
                }
                let cleaned = match value {
                    Value::String(text) => Value::String(if *field == "File" { last_segment(text) } else { reduce(text) }),
                    other => other.clone(),
                };
                clean.insert(*field, cleaned);
            }
            kept.push(Value::Object(clean));
        }
        safe.insert(table.as_str(), Value::Array(kept));
    }
    if omitted > 0 {
        safe.insert("omittedTables", Value::int(omitted));
    }
    if safe.is_empty() { None } else { Some(Value::Object(safe)) }
}

struct Patterns {
    url: Regex,
    secret: Regex,
    bearer: Regex,
    path: Regex,
    ip: Regex,
    host: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        url: regex(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s"'<>)]+"#),
        secret: regex(
            r#"(?i)(\b(?:password|pwd|passwd|token|access[_ -]?token|api[_ -]?key|apikey|secret|client[_ -]?secret|authorization|user id|uid|data source|server|initial catalog|database)\s*[=:]\s*)((?:Bearer|Basic)\s+\S+|"[^"]*"|'[^']*'|[^;,\s]+)"#,
        ),
        bearer: regex(r#"(?i)\b(Bearer\s+|Basic\s+)[A-Za-z0-9._~+/=-]{8,}"#),
        path: regex(r#"(?:\b[A-Za-z]:[\\/]|\\\\[^\\\s]+\\|(?<![\w.])/(?=[^\s/]+/))[^\s"'<>|:*?()]*"#),
        ip: regex(r#"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b"#),
        host: regex(
            r#"(?<![\w.-])(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?:com|net|org|io|biz|info|cloud|app|dev|local|lan|internal|intranet|corp|home|test|example|us|uk|ca|au|nz|eu|de|fr|nl|in)(?::\d+)?(?![\w-]|\.[\w-])"#,
        ),
    })
}

/// FerryErrorDetails.Redact: URLs, secret-looking values, paths, addresses and host names, then credential values.
pub fn reduce(text: &str) -> String {
    let p = patterns();
    let text = replace(&p.url, text, "<url>");
    let text = replace(&p.secret, &text, |c: &Captures| format!("{}<redacted>", &c[1]));
    let text = replace(&p.bearer, &text, |c: &Captures| format!("{}<redacted>", &c[1]));
    let text = replace(&p.path, &text, |c: &Captures| last_segment(&c[0]));
    let text = replace(&p.ip, &text, "<address>");
    let text = replace(&p.host, &text, "<host>");
    redact_remembered(&text)
}

fn last_segment(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(cut) => trimmed[cut + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

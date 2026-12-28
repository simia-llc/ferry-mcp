//! Environments: the config file (~/.ferry/mcp.json), its entries, and the settings read from environment variables.
//!
//! The file is read as the C# server read it with System.Text.Json's web defaults: property names match without
//! regard to case (the last match wins), unknown properties are ignored, comments and trailing commas are allowed,
//! and a wrong value type is reported with the same JSON path and position .NET reported.

use crate::error::{Fault, ToolError};
use crate::json::{self, Encoder, Object, Value};
use std::path::PathBuf;

// ---- Settings ------------------------------------------------------------------------------------

/// Process-wide settings, read from environment variables at start.
#[derive(Clone, Debug)]
pub struct ServerSettings {
    pub config_path: String,
    pub state_directory: String,
    pub read_only: bool,
}

impl ServerSettings {
    /// FERRY_MCP_* variables come first. The INLAY_MCP_* names and the ~/.inlay config still work,
    /// so an existing Inlay MCP setup needs no change.
    pub fn from_environment() -> Self {
        let profile = user_profile();
        Self::from(&|name| std::env::var(name).ok(), &|path| std::path::Path::new(path).is_file(), &profile)
    }

    pub fn from(variable: &dyn Fn(&str) -> Option<String>, exists: &dyn Fn(&str) -> bool, user_profile: &str) -> Self {
        let ferry_home = join(user_profile, ".ferry");
        let inlay_home = join(user_profile, ".inlay");
        let pick = |name: &str| {
            variable(&format!("FERRY_MCP_{name}"))
                .filter(|v| !v.is_empty())
                .or_else(|| variable(&format!("INLAY_MCP_{name}")).filter(|v| !v.is_empty()))
        };
        let ferry_config = join(&ferry_home, "mcp.json");
        let inlay_config = join(&inlay_home, "mcp.json");
        ServerSettings {
            config_path: pick("CONFIG").unwrap_or_else(|| {
                if exists(&ferry_config) || !exists(&inlay_config) { ferry_config.clone() } else { inlay_config.clone() }
            }),
            state_directory: pick("STATE").unwrap_or_else(|| join(&ferry_home, "mcp-state")),
            read_only: variable("FERRY_MCP_READ_ONLY").as_deref() == Some("1") || variable("INLAY_MCP_READ_ONLY").as_deref() == Some("1"),
        }
    }
}

/// Environment.GetFolderPath(UserProfile).
pub fn user_profile() -> String {
    std::env::var("USERPROFILE").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| std::env::var("HOME").unwrap_or_default())
}

/// Path.Combine for two parts.
pub fn join(left: &str, right: &str) -> String {
    let mut path = PathBuf::from(left);
    path.push(right);
    path.to_string_lossy().into_owned()
}

// ---- Specs ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum AuthType {
    None,
    Basic,
    Bearer,
    Command,
    WindowsCredential,
    /// An integer outside the named values; System.Text.Json accepted it and the server treated it like none.
    Undefined(i64),
}

impl AuthType {
    fn from_number(n: i64) -> AuthType {
        match n {
            0 => AuthType::None,
            1 => AuthType::Basic,
            2 => AuthType::Bearer,
            3 => AuthType::Command,
            4 => AuthType::WindowsCredential,
            other => AuthType::Undefined(other),
        }
    }

    /// Enum.TryParse(ignoreCase: true) and JsonStringEnumConverter: a name in any case, or an integer.
    pub fn parse(text: &str) -> Option<AuthType> {
        let trimmed = text.trim();
        let named = match trimmed.to_ascii_lowercase().as_str() {
            "none" => Some(AuthType::None),
            "basic" => Some(AuthType::Basic),
            "bearer" => Some(AuthType::Bearer),
            "command" => Some(AuthType::Command),
            "windowscredential" => Some(AuthType::WindowsCredential),
            _ => None,
        };
        named.or_else(|| json::parse_long(trimmed).filter(|n| i32::try_from(*n).is_ok()).map(AuthType::from_number))
    }

    /// AuthType.ToString().ToLowerInvariant().
    pub fn lower(&self) -> String {
        match self {
            AuthType::None => "none".into(),
            AuthType::Basic => "basic".into(),
            AuthType::Bearer => "bearer".into(),
            AuthType::Command => "command".into(),
            AuthType::WindowsCredential => "windowscredential".into(),
            AuthType::Undefined(n) => n.to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AuthSpec {
    pub kind: AuthType,
    pub target: Option<String>,
    pub api_key_target: Option<String>,
    pub username: Option<String>,
    pub username_env: Option<String>,
    pub password: Option<String>,
    pub password_env: Option<String>,
    pub token: Option<String>,
    pub token_env: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    /// Elements may be null, as System.Text.Json allowed; Validate refuses them.
    pub command: Option<Vec<Option<String>>>,
}

impl Default for AuthSpec {
    fn default() -> Self {
        AuthSpec {
            kind: AuthType::None,
            target: None,
            api_key_target: None,
            username: None,
            username_env: None,
            password: None,
            password_env: None,
            token: None,
            token_env: None,
            api_key: None,
            api_key_env: None,
            command: None,
        }
    }
}

impl AuthSpec {
    pub fn validate(&self, name: &str) -> Result<(), ToolError> {
        if self.kind == AuthType::Command
            && self.command.as_ref().is_none_or(|c| c.is_empty() || c.iter().any(|a| a.as_deref().is_none_or(str::is_empty)))
        {
            return Err(ToolError::new("CONNECTION_CONFIG", format!("Environment {name}: auth.command must list the program and its arguments.")));
        }
        if self.kind == AuthType::WindowsCredential && self.target.as_deref().is_none_or(str::is_empty) {
            return Err(ToolError::new(
                "CONNECTION_CONFIG",
                format!("Environment {name}: windowsCredential needs auth.target, the Credential Manager entry name."),
            ));
        }
        Ok(())
    }

    pub fn program(&self) -> Option<String> {
        self.command.as_ref().and_then(|c| c.first().cloned().flatten())
    }
}

/// One Epicor environment: where it is, which company, and how to sign in.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionSpec {
    pub base_url: Option<String>,
    pub company: Option<String>,
    pub plant: Option<String>,
    pub library: Option<String>,
    pub ferry_library: Option<String>,
    pub read_only: bool,
    pub auth: Option<AuthSpec>,
}

/// An Epicor application address, normalized as System.Uri normalizes it for the request.
#[derive(Clone, Debug, PartialEq)]
pub struct AppBase {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    /// Always ends with "/".
    pub path: String,
}

impl AppBase {
    pub fn authority(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{}", self.host, port),
            None => self.host.clone(),
        }
    }

    pub fn url(&self, relative: &str) -> String {
        format!("{}://{}{}{}", self.scheme, self.authority(), self.path, relative)
    }
}

impl ConnectionSpec {
    pub fn library_name(&self) -> String {
        self.library.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| "Inlay".into())
    }

    pub fn ferry_library_name(&self) -> String {
        self.ferry_library.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| "Ferry".into())
    }

    pub fn authentication(&self) -> AuthSpec {
        self.auth.clone().unwrap_or_default()
    }

    pub fn application_base(&self) -> Result<AppBase, ToolError> {
        let refused = || ToolError::new("CONNECTION_CONFIG", "baseUrl must be the Epicor application address, for example https://server.example.com/ERP/");
        let text = self.base_url.as_deref().unwrap_or("");
        let base = parse_base_url(text).ok_or_else(refused)?;
        if names_a_zone(text) {
            return Err(ToolError::new(
                "CONNECTION_CONFIG",
                "baseUrl names an IPv6 zone (the part after % in the address), which is not supported. Use a host name, or an address without a zone.",
            ));
        }
        Ok(base)
    }

    pub fn validate(&self, name: &str) -> Result<(), ToolError> {
        if name.trim().is_empty() {
            return Err(ToolError::new("CONNECTION_CONFIG", "An environment name is required."));
        }
        self.application_base()?;
        if self.company.as_deref().is_none_or(|c| c.trim().is_empty()) {
            return Err(ToolError::new("CONNECTION_CONFIG", format!("Environment {name} needs a company.")));
        }
        self.authentication().validate(name)
    }
}

/// Uri.TryCreate(absolute) for http and https, refusing user info, a query or a fragment. The path keeps a
/// trailing "/" (one is added), backslashes read as slashes, and characters a URL cannot carry are escaped.
pub fn parse_base_url(text: &str) -> Option<AppBase> {
    let text = text.trim();
    let (scheme, rest) = text.split_once("://").or_else(|| text.split_once(":\\\\"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let rest = rest.replace('\\', "/");
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() || authority.contains('@') || tail.contains('?') || tail.contains('#') {
        return None;
    }
    let (host, port) = parse_authority(&scheme, authority)?;
    let mut path = normalize_path(if tail.is_empty() { "/" } else { tail });
    if !path.ends_with('/') {
        path.push('/');
    }
    Some(AppBase { scheme, host, port, path })
}

/// Whether an address parse_base_url accepts has an IPv6 zone. The connection cannot use one, and leaving it out could
/// reach another network than the one named.
fn names_a_zone(text: &str) -> bool {
    text.split(['/', '\\']).nth(2).is_some_and(|authority| authority.starts_with('[') && authority.contains('%'))
}

/// host, host:port, [IPv6] or [IPv6]:port. The scheme's default port is dropped, and an IPv6 address is written in its
/// shortest form without a zone.
pub fn parse_authority(scheme: &str, authority: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (address, after) = rest.split_once(']')?;
            let address: std::net::Ipv6Addr = address.split('%').next()?.parse().ok()?;
            (format!("[{address}]"), if after.is_empty() { "" } else { after.strip_prefix(':')? })
        }
        None => {
            let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
            (host.to_ascii_lowercase(), port)
        }
    };
    if host.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || host.chars().any(|c| c.is_whitespace() || "<>\"{}|^`%".contains(c)) {
        return None;
    }
    let port = if port.is_empty() { None } else { Some(port.parse::<u16>().ok()?) };
    let default_port = if scheme == "https" { 443 } else { 80 };
    Some((host, port.filter(|p| *p != default_port)))
}

pub fn normalize_path(path: &str) -> String {
    // Dot segments are removed and unsafe characters escaped, as System.Uri does for http paths.
    let mut segments: Vec<String> = Vec::new();
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    for segment in path.split('/').skip(1) {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(escape_path(other)),
        }
    }
    let mut result = String::from("/");
    result.push_str(&segments.join("/"));
    if trailing && !result.ends_with('/') {
        result.push('/');
    }
    result
}

fn escape_path(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:@%".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Credentials ready to use. Lives only in memory for one connection.
#[derive(Clone)]
pub struct Credentials {
    pub kind: AuthType,
    pub username: Option<String>,
    pub password: Option<String>,
    pub token: Option<String>,
    pub api_key: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials {{ Type = {:?} }}", self.kind)
    }
}

// ---- Reading the file ----------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Seg {
    Name(String),
}

/// A JsonException as System.Text.Json words a value of the wrong type or a missing required property.
#[derive(Debug, PartialEq)]
pub struct ShapeError(pub String);

struct Reader<'a> {
    root: &'a Value,
}

const SPEC_TYPE: &str = "Ferry.Mcp.Connections.ConnectionSpec";
const AUTH_TYPE: &str = "Ferry.Mcp.Connections.AuthSpec";
const MAP_TYPE: &str = "System.Collections.Generic.Dictionary`2[System.String,Ferry.Mcp.Connections.ConnectionSpec]";
const LIST_TYPE: &str = "System.Collections.Generic.IReadOnlyList`1[System.String]";

impl<'a> Reader<'a> {
    fn wrong(&self, type_name: &str, path: &[Seg]) -> ShapeError {
        let position = position_after(self.root, path).unwrap_or(0);
        ShapeError(format!(
            "The JSON value could not be converted to {type_name}. Path: {} | LineNumber: 0 | BytePositionInLine: {position}.",
            json_path(path)
        ))
    }
}

/// The JSON path System.Text.Json reports: $.a.b, or $['a b'] when a name has special characters.
fn json_path(path: &[Seg]) -> String {
    let mut out = String::from("$");
    for Seg::Name(name) in path {
        if name.chars().any(|c| ". '/\"[]()\t\n\r\u{c}\u{8}\\\u{85}\u{2028}\u{2029}".contains(c)) {
            out.push_str("['");
            out.push_str(name);
            out.push_str("']");
        } else {
            out.push('.');
            out.push_str(name);
        }
    }
    out
}

/// Where the value at a path ends in the compact re-serialization .NET deserialized from: after a scalar token,
/// or after the opening bracket of an object or array.
fn position_after(root: &Value, path: &[Seg]) -> Option<usize> {
    let mut offset = 0usize;
    let mut current = root;
    for Seg::Name(name) in path {
        let Value::Object(map) = current else { return None };
        offset += 1; // {
        let mut found = None;
        for (index, (key, value)) in map.iter().enumerate() {
            if index > 0 {
                offset += 1;
            }
            let mut quoted = String::new();
            json::quote(&mut quoted, key, Encoder::Default);
            offset += quoted.len() + 1;
            if key == name {
                found = Some(value);
                break;
            }
            offset += value.to_text().len();
        }
        current = found?;
    }
    Some(offset + match current {
        Value::Object(_) | Value::Array(_) => 1,
        other => other.to_text().len(),
    })
}

/// Case-insensitive member lookup; the last match wins, as the web defaults read it.
fn member<'v>(map: &'v Object, name: &str) -> Option<(&'v String, &'v Value)> {
    map.iter().filter(|(key, _)| key.eq_ignore_ascii_case(name)).last()
}

/// Reads the config document into named environments, as ConfigFile deserialization did.
pub fn read_environments(root: &Value) -> Result<Vec<(String, ConnectionSpec)>, ShapeError> {
    let reader = Reader { root };
    let map = match root {
        Value::Null => return Ok(Vec::new()),
        Value::Object(map) => map,
        _ => {
            return Err(ShapeError(format!(
                "The JSON value could not be converted to Ferry.Mcp.ConfigFile. Path: $ | LineNumber: 0 | BytePositionInLine: {}.",
                position_after(root, &[]).unwrap_or(0)
            )));
        }
    };
    let Some((key, environments)) = member(map, "environments") else { return Ok(Vec::new()) };
    let base = vec![Seg::Name(key.clone())];
    let environments = match environments {
        Value::Null => return Ok(Vec::new()),
        Value::Object(map) => map,
        _ => return Err(reader.wrong(MAP_TYPE, &base)),
    };
    let mut result: Vec<(String, ConnectionSpec)> = Vec::new();
    for (name, value) in environments.iter() {
        let mut path = base.clone();
        path.push(Seg::Name(name.clone()));
        let spec = match value {
            Value::Null => None,
            Value::Object(_) => Some(read_spec(&reader, value, &path)?),
            _ => return Err(reader.wrong(SPEC_TYPE, &path)),
        };
        match spec {
            Some(spec) => result.push((name.clone(), spec)),
            None => result.push((name.clone(), null_spec())),
        }
    }
    Ok(result)
}

/// The marker for an environment whose value is null: .NET kept a null entry and failed on it later.
pub fn null_spec() -> ConnectionSpec {
    ConnectionSpec { base_url: None, company: None, plant: None, library: None, ferry_library: None, read_only: false, auth: None }
}

pub fn is_null_spec(spec: &ConnectionSpec) -> bool {
    spec.base_url.is_none() && spec.company.is_none() && spec.auth.is_none() && spec.plant.is_none()
        && spec.library.is_none() && spec.ferry_library.is_none() && !spec.read_only
}

fn read_spec(reader: &Reader, value: &Value, path: &[Seg]) -> Result<ConnectionSpec, ShapeError> {
    let Value::Object(map) = value else { return Err(reader.wrong(SPEC_TYPE, path)) };
    let mut missing = Vec::new();
    if member(map, "baseUrl").is_none() {
        missing.push("'baseUrl'");
    }
    if member(map, "company").is_none() {
        missing.push("'company'");
    }
    let text = |name: &str| -> Result<Option<String>, ShapeError> {
        match member(map, name) {
            None | Some((_, Value::Null)) => Ok(None),
            Some((_, Value::String(s))) => Ok(Some(s.clone())),
            Some((key, _)) => Err(reader.wrong(SPEC_TYPE, &child(path, key))),
        }
    };
    // Members are read in document order by .NET; the first wrong one is reported. Check in that order.
    for (key, item) in map.iter() {
        let lower = key.to_ascii_lowercase();
        let is_text = matches!(lower.as_str(), "baseurl" | "company" | "plant" | "library" | "ferrylibrary");
        if is_text && !matches!(item, Value::Null | Value::String(_)) {
            return Err(reader.wrong(SPEC_TYPE, &child(path, key)));
        }
        if lower == "readonly" && !matches!(item, Value::Bool(_)) {
            return Err(reader.wrong(SPEC_TYPE, &child(path, key)));
        }
        if lower == "auth" {
            match item {
                Value::Null | Value::Object(_) => {
                    if let Value::Object(_) = item {
                        read_auth(reader, item, &child(path, key))?;
                    }
                }
                _ => return Err(reader.wrong(AUTH_TYPE, &child(path, key))),
            }
        }
    }
    if !missing.is_empty() {
        return Err(ShapeError(format!(
            "JSON deserialization for type '{SPEC_TYPE}' was missing required properties including: {}.",
            missing.join(", ")
        )));
    }
    let auth = match member(map, "auth") {
        Some((key, item @ Value::Object(_))) => Some(read_auth(reader, item, &child(path, key))?),
        _ => None,
    };
    Ok(ConnectionSpec {
        base_url: text("baseUrl")?,
        company: text("company")?,
        plant: text("plant")?,
        library: text("library")?,
        ferry_library: text("ferryLibrary")?,
        read_only: matches!(member(map, "readOnly"), Some((_, Value::Bool(true)))),
        auth,
    })
}

fn child(path: &[Seg], key: &str) -> Vec<Seg> {
    let mut next = path.to_vec();
    next.push(Seg::Name(key.to_string()));
    next
}

fn read_auth(reader: &Reader, value: &Value, path: &[Seg]) -> Result<AuthSpec, ShapeError> {
    let Value::Object(map) = value else { return Err(reader.wrong(AUTH_TYPE, path)) };
    let mut auth = AuthSpec::default();
    for (key, item) in map.iter() {
        let lower = key.to_ascii_lowercase();
        let wrong = || reader.wrong(AUTH_TYPE, &child(path, key));
        let text = || match item {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(wrong()),
        };
        match lower.as_str() {
            "type" => {
                auth.kind = match item {
                    Value::String(s) => auth_type_from_json_string(s).ok_or_else(wrong)?,
                    Value::Number(n) => json::parse_long(n)
                        .filter(|n| i32::try_from(*n).is_ok())
                        .map(AuthType::from_number)
                        .ok_or_else(wrong)?,
                    _ => return Err(wrong()),
                }
            }
            "target" => auth.target = text()?,
            "apikeytarget" => auth.api_key_target = text()?,
            "username" => auth.username = text()?,
            "usernameenv" => auth.username_env = text()?,
            "password" => auth.password = text()?,
            "passwordenv" => auth.password_env = text()?,
            "token" => auth.token = text()?,
            "tokenenv" => auth.token_env = text()?,
            "apikey" => auth.api_key = text()?,
            "apikeyenv" => auth.api_key_env = text()?,
            "command" => {
                auth.command = match item {
                    Value::Null => None,
                    Value::Array(items) => {
                        let mut list = Vec::new();
                        for element in items {
                            match element {
                                Value::Null => list.push(None),
                                Value::String(s) => list.push(Some(s.clone())),
                                _ => return Err(reader.wrong(LIST_TYPE, &child(path, key))),
                            }
                        }
                        Some(list)
                    }
                    _ => return Err(reader.wrong(LIST_TYPE, &child(path, key))),
                }
            }
            _ => {}
        }
    }
    Ok(auth)
}

/// JsonStringEnumConverter reading a string: a name in any case, or an integer written as text.
fn auth_type_from_json_string(text: &str) -> Option<AuthType> {
    if text.trim() != text {
        return None;
    }
    AuthType::parse(text)
}

/// Reads one AuthSpec printed by a credential command. Any shape error is "not one JSON object".
pub fn read_auth_document(value: &Value) -> Result<Option<AuthSpec>, ShapeError> {
    match value {
        Value::Null => Ok(None),
        Value::Object(_) => read_auth(&Reader { root: value }, value, &[]).map(Some),
        _ => Err(ShapeError("not an object".into())),
    }
}

/// Reads a single environment written by the setup commands, as ConfigEditor.Add checks it.
pub fn read_single_spec(value: &Value) -> Result<ConnectionSpec, ShapeError> {
    read_spec(&Reader { root: value }, value, &[])
}

/// Reads the config file. A missing file means no environments.
pub fn load(path: &str) -> Result<Vec<(String, ConnectionSpec)>, Fault> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Fault::io(&error)),
    };
    let text = decode_text(&bytes);
    let invalid = |message: String| Fault::Tool(ToolError::new("CONNECTION_CONFIG", format!("{path} is not valid: {message}")));
    let document = json::parse_lenient(&text).map_err(|e| invalid(e.0))?;
    let environments = read_environments(&document).map_err(|e| invalid(e.0))?;
    for (name, spec) in &environments {
        if is_null_spec(spec) && null_entry(&document, name) {
            return Err(Fault::Other("Object reference not set to an instance of an object.".into()));
        }
        spec.validate(name)?;
    }
    Ok(environments)
}

fn null_entry(document: &Value, name: &str) -> bool {
    let Value::Object(map) = document else { return false };
    let Some((_, Value::Object(environments))) = member(map, "environments") else { return false };
    matches!(environments.get(name), Some(Value::Null))
}

/// File.ReadAllText: UTF-8 with or without a byte order mark; invalid bytes become U+FFFD.
pub fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

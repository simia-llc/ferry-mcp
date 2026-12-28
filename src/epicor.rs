//! Calls Epicor Functions through the Epicor REST v2 API: POST api/v2/efx/{company}/{library}/{function}.
//!
//! HTTP/1.1 over Windows Schannel (native-tls), the TLS stack the .NET server used, so the same servers and
//! certificates are accepted. There is no client-side timeout: server jobs and installs take as long as they
//! take, and callers cancel.

use crate::config::{AppBase, AuthType, Credentials};
use crate::error::{Fault, ToolError};
use crate::json::{self, Object, Value};
use crate::redact;
use base64::Engine;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue, LOCATION};
use hyper_tls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use std::sync::OnceLock;

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// One client for the process; it pools connections per host, as .NET's HttpClient handler did.
fn client() -> &'static HttpClient {
    static CLIENT: OnceLock<HttpClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(true);
        let tls = native_tls::TlsConnector::new().expect("Windows TLS is available");
        let https = HttpsConnector::from((http, tls.into()));
        Client::builder(TokioExecutor::new()).build(https)
    })
}

pub struct Epicor {
    pub base: AppBase,
    pub company: String,
    pub plant: Option<String>,
    pub credentials: Credentials,
}

impl Epicor {
    pub async fn call_function(&self, library: &str, function: &str, parameters: &Object) -> Result<Object, Fault> {
        let mut uri = function_uri(&self.base, &self.company, library, function)?;
        let body = Value::Object(parameters.clone()).to_text();
        let body = Bytes::from(body);
        let mut post = true;
        let mut redirects = 0;
        // Redirects on the same server are followed as .NET's HttpClient follows them: the Authorization header is
        // dropped, the other headers stay, and a POST answered with 300 to 303 becomes a GET without a body. A redirect
        // to another server is refused: the API key and the request are for the server in baseUrl only.
        let response = loop {
            let mut request = if post { Request::post(&uri) } else { Request::get(&uri) }
                .header(ACCEPT, "application/json")
                .header("CallSettings", call_settings(&self.company, self.plant.as_deref()));
            if post {
                request = request.header(CONTENT_TYPE, "application/json; charset=utf-8");
            }
            if redirects == 0 && let Some(value) = authorization(&self.credentials) {
                request = request.header(AUTHORIZATION, header_value(&value)?);
            }
            if let Some(key) = self.credentials.api_key.as_deref().filter(|k| !k.is_empty()) {
                request = request.header("X-API-Key", header_value(key)?);
            }
            let content = if post { body.clone() } else { Bytes::new() };
            let request = request.body(Full::new(content)).map_err(|e| Fault::Unexpected(e.to_string()))?;
            let response = match client().request(request).await {
                Ok(response) => response,
                Err(error) => return Err(self.network_error(&error)),
            };
            let status = response.status().as_u16();
            let location = response.headers().get(LOCATION).map(|l| String::from_utf8_lossy(l.as_bytes()).into_owned());
            let next = location.filter(|_| redirects < MAX_REDIRECTS && matches!(status, 300..=303 | 307 | 308)).and_then(|l| redirect_target(&uri, &l));
            let Some(next) = next else { break response };
            if !same_server(&uri, &next) {
                let server = next.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
                let message = if uri.starts_with("https:") && next.starts_with("http:") {
                    format!("Epicor redirected the request to an address without encryption, {server}. Nothing was sent there.")
                } else {
                    format!("Epicor redirected the request to another server, {server}. Nothing was sent there. If that is the right server, set baseUrl to its address.")
                };
                return Err(Fault::Tool(ToolError::new("REDIRECTED", redact::redact(&message, Some(&self.credentials)))));
            }
            redirects += 1;
            post = post && status > 303;
            uri = next;
        };
        let status = response.status().as_u16();
        let bytes = match response.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) => {
                return Err(Fault::Tool(ToolError::new(
                    "NETWORK_ERROR",
                    redact::redact(&format!("Could not reach Epicor: ResponseEnded ({error})"), Some(&self.credentials)),
                )));
            }
        };
        let text = crate::config::decode_text(&bytes);
        let parsed = parse(&text);
        // Error text from Epicor can echo what was sent ("Invalid API Key <value>"): it is cleaned before anything sees it.
        if !(200..300).contains(&status) {
            let message = parsed.as_ref().and_then(message).map(str::to_string).unwrap_or_else(|| format!("Epicor returned HTTP {status}."));
            let mut error = ToolError::epicor(status, redact::redact(&message, Some(&self.credentials)));
            if !post && matches!(status, 401 | 403) {
                // This answers the GET that followed the request, which may have run: not a denial of the request.
                error.code = format!("EPICOR_HTTP_{status}");
            }
            return Err(Fault::Tool(error));
        }
        parsed.ok_or_else(|| Fault::Tool(ToolError::new("EPICOR_RESPONSE", "Epicor returned a response that is not a JSON object.")))
    }

    fn network_error(&self, error: &hyper_util::client::legacy::Error) -> Fault {
        let (kind, detail) = describe_network_error(error, &self.base);
        Fault::Tool(ToolError::new(
            "NETWORK_ERROR",
            redact::redact(&format!("Could not reach Epicor: {kind} ({detail})"), Some(&self.credentials)),
        ))
    }
}

/// The HttpRequestError name and inner message .NET reported for the common failures.
fn describe_network_error(error: &hyper_util::client::legacy::Error, base: &AppBase) -> (&'static str, String) {
    use std::error::Error as _;
    // .NET reported the inner SocketException's message, which names no host or port.
    let _ = base;
    let mut source = error.source();
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            let text = crate::error::io_message(io);
            return match io.kind() {
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::UnexpectedEof => {
                    ("ResponseEnded", "The response ended prematurely. (ResponseEnded)".to_string())
                }
                _ if io.raw_os_error() == Some(11001) => ("NameResolutionError", "No such host is known.".to_string()),
                _ => ("ConnectionError", text),
            };
        }
        if let Some(tls) = inner.downcast_ref::<native_tls::Error>() {
            return ("SecureConnectionError", tls.to_string());
        }
        if let Some(hyper_error) = inner.downcast_ref::<hyper::Error>()
            && (hyper_error.is_incomplete_message() || hyper_error.is_closed() || hyper_error.is_canceled())
        {
            return ("ResponseEnded", "The response ended prematurely. (ResponseEnded)".to_string());
        }
        source = inner.source();
    }
    if error.is_connect() {
        return ("ConnectionError", error.to_string());
    }
    ("Unknown", error.to_string())
}

/// HttpClientHandler.MaxAutomaticRedirections' default, which 1.0.1 used.
const MAX_REDIRECTS: u32 = 50;

/// Where a redirect from current leads, or None when that is not an http or https address.
fn redirect_target(current: &str, location: &str) -> Option<String> {
    let (scheme, rest) = current.split_once("://")?;
    let (authority, path_and_query) = rest.split_at(rest.find('/')?);
    let location = location.split('#').next()?.trim();
    let prefix = &location[..location.find(['/', '?']).unwrap_or(location.len())];
    let (next_scheme, remote) = if let Some((name, _)) = prefix.split_once(':') {
        (name.to_ascii_lowercase(), Some(location[name.len() + 1..].strip_prefix("//")?))
    } else {
        (scheme.to_string(), location.strip_prefix("//"))
    };
    if next_scheme != "https" && next_scheme != "http" {
        return None;
    }
    let path = path_and_query.split('?').next()?;
    let (authority, target) = match remote {
        Some(remote) => {
            let (named, target) = remote.split_at(remote.find(['/', '?']).unwrap_or(remote.len()));
            let (host, port) = crate::config::parse_authority(&next_scheme, named.rsplit('@').next()?)?;
            (port.map_or(host.clone(), |port| format!("{host}:{port}")), if target.starts_with('/') { target.to_string() } else { format!("/{target}") })
        }
        None if location.is_empty() => (authority.to_string(), path_and_query.to_string()),
        None if location.starts_with('/') => (authority.to_string(), location.to_string()),
        None if location.starts_with('?') => (authority.to_string(), format!("{path}{location}")),
        None => (authority.to_string(), format!("{}{location}", &path[..=path.rfind('/')?])),
    };
    let (path, query) = target.split_once('?').map_or((target.as_str(), None), |(path, query)| (path, Some(query)));
    let mut next = format!("{next_scheme}://{authority}{}", crate::config::normalize_path(path));
    if let Some(query) = query {
        next.push('?');
        for byte in query.bytes() {
            if byte.is_ascii_graphic() && !matches!(byte, b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'|' | b'\\' | b'^') {
                next.push(byte as char);
            } else {
                next.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    Some(next)
}

/// Whether a redirect stays on the server it came from: the same scheme, host and port, or http to https on the same host.
fn same_server(current: &str, next: &str) -> bool {
    let server = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        let (host, port) = crate::config::parse_authority(scheme, rest.split('/').next()?)?;
        Some((scheme.to_string(), host, port))
    };
    let (Some(current), Some(next)) = (server(current), server(next)) else { return false };
    current == next || current.0 == "http" && next.0 == "https" && current.1 == next.1
}

fn header_value(text: &str) -> Result<HeaderValue, Fault> {
    HeaderValue::from_str(text).map_err(|_| Fault::Unexpected("The format of value is invalid.".to_string()))
}

pub fn authorization(credentials: &Credentials) -> Option<String> {
    match credentials.kind {
        AuthType::Basic => {
            let user = credentials.username.clone().unwrap_or_default();
            let password = credentials.password.clone().unwrap_or_default();
            Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))))
        }
        AuthType::Bearer => Some(format!("Bearer {}", credentials.token.clone().unwrap_or_default())),
        _ => None,
    }
}

/// The CallSettings header: {"Company":…,"Plant":…} with the default encoder.
pub fn call_settings(company: &str, plant: Option<&str>) -> String {
    let mut settings = Object::new();
    settings.insert("Company", Value::str(company));
    if let Some(plant) = plant {
        settings.insert("Plant", Value::str(plant));
    }
    Value::Object(settings).to_text()
}

pub fn function_uri(base: &AppBase, company: &str, library: &str, function: &str) -> Result<String, Fault> {
    Ok(base.url(&format!("api/v2/efx/{}/{}/{}", segment(company)?, segment(library)?, segment(function)?)))
}

/// Identities are single URL segments: routing syntax is refused rather than a naming rule invented.
fn segment(value: &str) -> Result<String, Fault> {
    let control = |c: char| (c as u32) < 0x20 || (0x7F..=0x9F).contains(&(c as u32));
    if value.is_empty() || value == "." || value == ".." || value.contains(['/', '\\', '?', '#', ':']) || value.chars().any(control) {
        return Err(Fault::Tool(ToolError::not_sent("INVALID_ROUTE", format!("'{value}' is not a valid Function route segment."))));
    }
    Ok(escape_data_string(value))
}

/// Uri.EscapeDataString: everything but the RFC 3986 unreserved characters, as %XX of its UTF-8 bytes.
pub fn escape_data_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse(text: &str) -> Option<Object> {
    if text.chars().all(char::is_whitespace) {
        return Some(Object::new());
    }
    match json::parse(text) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn message(body: &Object) -> Option<&str> {
    ["ErrorMessage", "message", "Message"].iter().find_map(|key| body.get(key).and_then(Value::as_str))
}

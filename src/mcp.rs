//! The MCP server over stdio: newline-delimited JSON-RPC 2.0, answered as the C# MCP SDK answered in 1.0.1 (member
//! order, error codes and texts, and the .NET default JSON escaping). stdout carries only protocol messages.

use crate::json::{self, Encoder, Object, Value};
use crate::registry::Registry;
use crate::tools::{self, Outcome};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const SUPPORTED: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST: &str = "2025-11-25";
const LEVELS: [&str; 8] = ["debug", "info", "notice", "warning", "error", "critical", "alert", "emergency"];

type Outbox = mpsc::UnboundedSender<String>;

/// A request id as the client sent it: a string or an integer, kept as its JSON text for the reply.
fn request_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(json::quoted(text, Encoder::Default)),
        Value::Number(text) if !text.contains(['.', 'e', 'E']) && json::parse_long(text).is_some() => Some(json::parse_long(text)?.to_string()),
        _ => None,
    }
}

fn reply(id: &str, result: &str) -> String {
    format!("{{\"result\":{result},\"id\":{id},\"jsonrpc\":\"2.0\"}}")
}

fn error(id: &str, code: i32, message: &str, data: Option<&str>) -> String {
    let data = data.map(|d| format!(",\"data\":{d}")).unwrap_or_default();
    format!("{{\"error\":{{\"code\":{code},\"message\":{}{data}}},\"id\":{id},\"jsonrpc\":\"2.0\"}}", json::quoted(message, Encoder::Default))
}

const INTERNAL: &str = "An error occurred.";

pub struct Server {
    registry: Arc<Registry>,
    outbox: Outbox,
    running: Mutex<HashMap<String, CancellationToken>>,
}

pub async fn run(registry: Registry) {
    let (outbox, mut queue) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = queue.recv().await {
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            if stdout.write_all(&bytes).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let server = Arc::new(Server { registry: Arc::new(registry), outbox, running: Mutex::new(HashMap::new()) });
    let mut lines = BufReader::new(tokio::io::stdin());
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match lines.read_until(b'\n', &mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // StreamReader.ReadLine: a line ends at \n, \r or \r\n; invalid UTF-8 becomes U+FFFD.
        let text = String::from_utf8_lossy(&buffer);
        for line in text.split(['\r', '\n']) {
            if !line.is_empty() {
                server.clone().receive(line);
            }
        }
    }
    // stdin closed: stop. Work still running is canceled with the process, as the hosted C# server stopped.
    for token in server.running.lock().unwrap().values() {
        token.cancel();
    }
    drop(server);
    let _ = writer.await;
}

impl Server {
    fn send(&self, line: String) {
        let _ = self.outbox.send(line);
    }

    fn receive(self: Arc<Self>, line: &str) {
        // Text that is not JSON, a batch, a response from the client and a request whose id is null or fractional
        // get no answer, as in 1.0.1.
        let Ok(Value::Object(message)) = json::parse(line) else { return };
        if message.contains_key("result") || message.contains_key("error") {
            return;
        }
        let id = request_id(message.get("id"));
        if message.contains_key("id") && id.is_none() {
            return;
        }
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            if let Some(id) = id {
                self.send(error(&id, -32700, "Failed to parse the JSON-RPC request.", None));
            }
            return;
        }
        let Some(method) = message.get("method").and_then(Value::as_str).map(str::to_string) else { return };
        let params = message.get("params").cloned();
        match id {
            None => self.notify(&method, params.as_ref()),
            Some(id) => {
                let token = CancellationToken::new();
                self.running.lock().unwrap().insert(id.clone(), token.clone());
                tokio::spawn(async move {
                    let answer = match crate::error::caught(self.request(&method, params.as_ref(), &id, &token)).await {
                        Some(answer) => answer,
                        None => internal_fault(&method, params.as_ref(), &id),
                    };
                    self.running.lock().unwrap().remove(&id);
                    // A canceled request gets no answer.
                    if !token.is_cancelled() {
                        self.send(answer);
                    }
                });
            }
        }
    }

    fn notify(&self, method: &str, params: Option<&Value>) {
        if method == "notifications/cancelled"
            && let Some(id) = request_id(params.and_then(|p| p.get("requestId")))
            && let Some(token) = self.running.lock().unwrap().get(&id)
        {
            token.cancel();
        }
    }

    async fn request(&self, method: &str, params: Option<&Value>, id: &str, ct: &CancellationToken) -> String {
        match method {
            "initialize" => initialize(id, params),
            "ping" => reply(id, "{}"),
            "logging/setLevel" => match params.and_then(|p| p.get("level")).and_then(Value::as_str) {
                Some(level) if LEVELS.contains(&level) => reply(id, "{}"),
                _ => error(id, -32603, INTERNAL, None),
            },
            "tools/list" => {
                // 1.0.1 has one page; any cursor names a later page, which is empty.
                let cursor = params.and_then(|p| p.get("cursor")).is_some_and(|c| !c.is_null());
                reply(id, if cursor { "{\"tools\":[]}" } else { tools::TOOLS_LIST })
            }
            "tools/call" => self.call(id, params, ct).await,
            other => error(id, -32601, &format!("Method '{other}' is not available."), None),
        }
    }

    async fn call(&self, id: &str, params: Option<&Value>, ct: &CancellationToken) -> String {
        let params = match params {
            None | Some(Value::Null) => return error(id, -32602, "Unknown tool: ''", None),
            Some(Value::Object(params)) => params,
            Some(_) => return error(id, -32603, INTERNAL, None),
        };
        let name = match params.get("name") {
            Some(Value::String(name)) => name.clone(),
            _ => return error(id, -32603, INTERNAL, None),
        };
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Object::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => return error(id, -32603, INTERNAL, None),
        };
        if !tools::known(&name) {
            return error(id, -32602, &format!("Unknown tool: '{name}'"), None);
        }
        // Progress goes out only when the client asked for it with a string or numeric token.
        let token = params.get("_meta").and_then(|m| m.get("progressToken")).filter(|t| matches!(t, Value::String(_) | Value::Number(_))).cloned();
        let outbox = self.outbox.clone();
        let notify = token.map(|token| {
            let token = token.to_text();
            move |done: i64, total: i64, phase: &str| {
                let total = if total > 0 { format!(",\"total\":{}", json::dotnet_single(total)) } else { String::new() };
                let _ = outbox.send(format!(
                    "{{\"method\":\"notifications/progress\",\"params\":{{\"progressToken\":{token},\"progress\":{}{total},\"message\":{}}},\"jsonrpc\":\"2.0\"}}",
                    json::dotnet_single(done),
                    json::quoted(phase, Encoder::Default)
                ));
            }
        });
        let progress: crate::ferry::Progress = notify.as_ref().map(|f| f as &(dyn Fn(i64, i64, &str) + Send + Sync));
        let content = match tools::call(&self.registry, &name, &arguments, ct, progress).await {
            // 1.0.1 answered a null result with no content, not with the text "null".
            Outcome::Done(Value::Null) => return reply(id, "{\"content\":[]}"),
            Outcome::Done(value) => return reply(id, &format!("{{\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}", json::quoted(&value.to_text(), Encoder::Default))),
            Outcome::Failed(message) => format!("An error occurred invoking '{name}': {message}"),
            Outcome::Fault => format!("An error occurred invoking '{name}'."),
        };
        reply(id, &format!("{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"isError\":true}}", json::quoted(&content, Encoder::Default)))
    }
}

/// The answer when this program failed while working on a request: what 1.0.1 answered for an unexpected exception.
fn internal_fault(method: &str, params: Option<&Value>, id: &str) -> String {
    match params.and_then(|p| p.get("name")).and_then(Value::as_str) {
        Some(name) if method == "tools/call" => {
            let text = json::quoted(&format!("An error occurred invoking '{name}'."), Encoder::Default);
            reply(id, &format!("{{\"content\":[{{\"type\":\"text\",\"text\":{text}}}],\"isError\":true}}"))
        }
        _ => error(id, -32603, INTERNAL, None),
    }
}

fn initialize(id: &str, params: Option<&Value>) -> String {
    let requested = match params {
        None | Some(Value::Null) => LATEST.to_string(),
        Some(Value::Object(params)) => match params.get("protocolVersion") {
            Some(Value::String(version)) => version.clone(),
            _ => return error(id, -32603, INTERNAL, None),
        },
        Some(_) => return error(id, -32603, INTERNAL, None),
    };
    if !SUPPORTED.contains(&requested.as_str()) {
        let supported: Vec<Value> = SUPPORTED.iter().map(|v| Value::str(*v)).collect();
        let data = json::obj([("supported", Value::Array(supported)), ("requested", Value::str(&requested))]);
        return error(id, -32022, &format!("Protocol version '{requested}' is not available through the initialize handshake."), Some(&data.to_text()));
    }
    reply(
        id,
        &format!(
            "{{\"protocolVersion\":{},\"capabilities\":{{\"logging\":{{}},\"tools\":{{\"listChanged\":true}}}},\"serverInfo\":{{\"name\":\"ferry\",\"version\":\"{VERSION}\"}}}}",
            json::quoted(&requested, Encoder::Default)
        ),
    )
}

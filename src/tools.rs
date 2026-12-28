//! The MCP tools: argument binding as the C# MCP SDK bound them, the shared error boundary, and dispatch to the
//! registry's Ferry and Inlay services. The tool list itself is tools_list.json, 1.0.1's exact tools/list result.

use crate::config::{AuthSpec, AuthType, ConnectionSpec};
use crate::error::Fault;
use crate::ferry::Progress;
use crate::inlay::ChangeTarget;
use crate::json::{self, Object, Value};
use crate::redact;
use crate::registry::Registry;
use tokio_util::sync::CancellationToken;

/// 1.0.1's tools/list result, byte for byte.
pub const TOOLS_LIST: &str = include_str!("tools_list.json");

pub fn known(name: &str) -> bool {
    TOOL_NAMES.contains(&name)
}

const TOOL_NAMES: [&str; 28] = [
    "epicor_environments",
    "epicor_connect",
    "epicor_disconnect",
    "ferry_providers",
    "ferry_describe",
    "ferry_settings",
    "ferry_read",
    "ferry_change",
    "ferry_preview",
    "ferry_apply",
    "ferry_upload",
    "ferry_follow",
    "ferry_download",
    "inlay_environments",
    "inlay_connect",
    "inlay_disconnect",
    "inlay_catalog",
    "inlay_inspect",
    "inlay_jobs",
    "inlay_job",
    "inlay_data_read",
    "inlay_data_inspect",
    "inlay_recover",
    "inlay_install",
    "inlay_preview",
    "inlay_apply",
    "inlay_data_update",
    "inlay_data_reconcile",
];

/// How a tool call ended, as the MCP layer reports it.
pub enum Outcome {
    /// The tool's JSON result.
    Done(Value),
    /// A tool error with a message: "An error occurred invoking '<tool>': <message>".
    Failed(String),
    /// Any other failure, including an argument that does not bind: "An error occurred invoking '<tool>'."
    Fault,
}

/// An argument that the SDK could not bind to the method's parameter.
struct Unbound;

struct Args<'a>(&'a Object);

impl Args<'_> {
    fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    /// string: a JSON string, required.
    fn string(&self, name: &str) -> Result<String, Unbound> {
        match self.get(name) {
            Some(Value::String(text)) => Ok(text.clone()),
            _ => Err(Unbound),
        }
    }

    /// string without a default: required, but a JSON null still binds (the SDK did not enforce nullability).
    fn present_string(&self, name: &str) -> Result<Option<String>, Unbound> {
        match self.get(name) {
            Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            _ => Err(Unbound),
        }
    }

    /// string?: a JSON string or null, or absent.
    fn opt_string(&self, name: &str) -> Result<Option<String>, Unbound> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            _ => Err(Unbound),
        }
    }

    /// string with a default: as string?, but null does not bind.
    fn string_or(&self, name: &str, default: &str) -> Result<String, Unbound> {
        match self.get(name) {
            None => Ok(default.to_string()),
            Some(Value::String(text)) => Ok(text.clone()),
            _ => Err(Unbound),
        }
    }

    /// bool with a default: true or false only.
    fn flag(&self, name: &str) -> Result<bool, Unbound> {
        match self.get(name) {
            None => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            _ => Err(Unbound),
        }
    }

    /// int?: an Int32 number, or a string of digits with an optional sign (number handling AllowReadingFromString).
    fn opt_int(&self, name: &str) -> Result<Option<i64>, Unbound> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(text)) => int32(text).map(Some).ok_or(Unbound),
            Some(Value::String(text)) => {
                let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Unbound);
                }
                int32(text.strip_prefix('+').unwrap_or(text)).map(Some).ok_or(Unbound)
            }
            _ => Err(Unbound),
        }
    }

    /// JsonObject?: an object, or null, or absent.
    fn opt_object(&self, name: &str) -> Result<Option<Object>, Unbound> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(object)) => Ok(Some(object.clone())),
            _ => Err(Unbound),
        }
    }

    /// JsonObject: an object, required.
    fn object(&self, name: &str) -> Result<Object, Unbound> {
        match self.get(name) {
            Some(Value::Object(object)) => Ok(object.clone()),
            _ => Err(Unbound),
        }
    }

    /// JsonNode: any value, null included, but present.
    fn node(&self, name: &str) -> Result<Value, Unbound> {
        self.get(name).cloned().ok_or(Unbound)
    }

    /// string[]?: an array of strings or nulls, or null, or absent.
    fn opt_strings(&self, name: &str) -> Result<Option<Vec<Option<String>>>, Unbound> {
        match self.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    Value::Null => Ok(None),
                    Value::String(text) => Ok(Some(text.clone())),
                    _ => Err(Unbound),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            _ => Err(Unbound),
        }
    }
}

/// An integer literal within Int32 ("-0" is 0); fractions and exponents do not bind.
fn int32(text: &str) -> Option<i64> {
    if text.contains(['.', 'e', 'E']) {
        return None;
    }
    let value = json::parse_long(text)?;
    i32::try_from(value).ok().map(i64::from)
}

/// System.Text.Json's default depth limit, which 1.0.1 applied to every tool result: a deeper one failed without detail.
const MAX_REPLY_DEPTH: usize = 64;

/// The shared error boundary. Every message is cleaned of credential values: Epicor can echo one it was sent.
fn finish(result: Result<Value, Fault>) -> Outcome {
    match result {
        Ok(value) if json::depth(&value) > MAX_REPLY_DEPTH => Outcome::Fault,
        Ok(value) => Outcome::Done(value),
        Err(Fault::Tool(error)) => Outcome::Failed(redact::redact_remembered(&format!("{}: {}", error.code, error.message))),
        Err(Fault::LocalFile(message)) => Outcome::Failed(redact::redact_remembered(&format!("LOCAL_FILE: {message}"))),
        Err(Fault::Unexpected(message)) => Outcome::Failed(redact::redact_remembered(&format!("UNEXPECTED_RESPONSE: {message}"))),
        Err(Fault::Other(_)) | Err(Fault::Canceled) => Outcome::Fault,
    }
}

pub async fn call(registry: &Registry, name: &str, arguments: &Object, ct: &CancellationToken, progress: Progress<'_>) -> Outcome {
    let args = Args(arguments);
    match bind_and_run(registry, name, &args, ct, progress).await {
        Ok(result) => finish(result),
        Err(Unbound) => Outcome::Fault,
    }
}

fn obj(value: Object) -> Value {
    Value::Object(value)
}

async fn bind_and_run(registry: &Registry, name: &str, a: &Args<'_>, ct: &CancellationToken, progress: Progress<'_>) -> Result<Result<Value, Fault>, Unbound> {
    Ok(match name {
        "epicor_environments" | "inlay_environments" => registry.list().map(Value::Array),
        "epicor_connect" | "inlay_connect" => {
            // A null name, address, company or sign-in type reaches validation, as it did in 1.0.1.
            let name = a.present_string("name")?;
            let base_url = a.present_string("baseUrl")?;
            let company = a.present_string("company")?;
            let auth_type = a.present_string("authType")?;
            let plant = a.opt_string("plant")?;
            let library = a.opt_string("library")?;
            let ferry_library = a.opt_string("ferryLibrary")?;
            let read_only = a.flag("readOnly")?;
            let mut auth = AuthSpec {
                username: a.opt_string("username")?,
                username_env: a.opt_string("usernameEnv")?,
                password: a.opt_string("password")?,
                password_env: a.opt_string("passwordEnv")?,
                token: a.opt_string("token")?,
                token_env: a.opt_string("tokenEnv")?,
                api_key: a.opt_string("apiKey")?,
                api_key_env: a.opt_string("apiKeyEnv")?,
                target: a.opt_string("credentialTarget")?,
                api_key_target: a.opt_string("apiKeyTarget")?,
                command: a.opt_strings("credentialCommand")?,
                ..AuthSpec::default()
            };
            match auth_type.as_deref().and_then(AuthType::parse) {
                None => Err(Fault::tool("INVALID_REQUEST", "authType must be none, basic, bearer, windowsCredential or command.")),
                Some(kind) => {
                    auth.kind = kind;
                    let name = name.unwrap_or_default();
                    let spec = ConnectionSpec {
                        base_url,
                        company,
                        plant,
                        library,
                        ferry_library,
                        read_only,
                        auth: Some(auth),
                    };
                    registry.connect(&name, spec)
                }
            }
        }
        "epicor_disconnect" | "inlay_disconnect" => {
            let name = a.string("name")?;
            let disconnected = registry.disconnect(&name);
            Ok(json::obj([("name", Value::str(&name)), ("disconnected", Value::Bool(disconnected))]))
        }

        "ferry_providers" => {
            let env = a.string("env")?;
            let refresh = a.flag("refresh")?;
            async { registry.ferry(&env, false, ct).await?.providers(refresh, ct).await.map(obj) }.await
        }
        "ferry_describe" => {
            let (env, plugin) = (a.string("env")?, a.string("plugin")?);
            async { registry.ferry(&env, false, ct).await?.describe(&plugin, ct).await.map(obj) }.await
        }
        "ferry_settings" => {
            let env = a.string("env")?;
            async { registry.ferry(&env, false, ct).await?.settings(ct).await.map(obj) }.await
        }
        "ferry_read" | "ferry_change" | "ferry_preview" => {
            let (env, plugin, operation) = (a.string("env")?, a.string("plugin")?, a.string("operation")?);
            let arguments = a.opt_object("arguments")?;
            let change = name == "ferry_change";
            async {
                let ferry = registry.ferry(&env, change, ct).await?;
                match name {
                    "ferry_read" => ferry.read(&plugin, &operation, arguments.as_ref(), ct).await,
                    "ferry_change" => ferry.change(&plugin, &operation, arguments.as_ref(), ct).await,
                    _ => ferry.preview(&plugin, &operation, arguments.as_ref(), ct).await,
                }
                .map(obj)
            }
            .await
        }
        "ferry_apply" => {
            let (env, plugin, operation, digest) = (a.string("env")?, a.string("plugin")?, a.string("operation")?, a.string("planDigest")?);
            let arguments = a.opt_object("arguments")?;
            async { registry.ferry(&env, true, ct).await?.apply(&plugin, &operation, &digest, arguments.as_ref(), ct).await.map(obj) }.await
        }
        "ferry_upload" => {
            let (env, plugin) = (a.string("env")?, a.string("plugin")?);
            let location = a.object("location")?;
            let local_path = a.string("localPath")?;
            let on_exists = a.string_or("onExists", "fail")?;
            let chunk = a.opt_int("requestedChunkBytes")?;
            let request_id = a.opt_string("requestId")?;
            async {
                registry
                    .ferry(&env, true, ct)
                    .await?
                    .upload(&plugin, &location, &local_path, &on_exists, chunk, request_id.as_deref(), ct, progress)
                    .await
                    .map(obj)
            }
            .await
        }
        "ferry_follow" => {
            let (env, plugin, operation, done_field) = (a.string("env")?, a.string("plugin")?, a.string("operation")?, a.string("doneField")?);
            let done_value = a.node("doneValue")?;
            let arguments = a.opt_object("arguments")?;
            let done_value = if done_value.is_null() { None } else { Some(done_value) };
            async {
                registry
                    .ferry(&env, true, ct)
                    .await?
                    .follow(&plugin, &operation, arguments.as_ref(), &done_field, done_value.as_ref(), ct, progress)
                    .await
                    .map(obj)
            }
            .await
        }
        "ferry_download" => {
            let (env, plugin) = (a.string("env")?, a.string("plugin")?);
            let location = a.object("location")?;
            let local_path = a.string("localPath")?;
            let overwrite = a.flag("overwrite")?;
            let chunk = a.opt_int("requestedChunkBytes")?;
            let resume = a.flag("resume")?;
            async {
                registry
                    .ferry(&env, false, ct)
                    .await?
                    .download(&plugin, &location, &local_path, overwrite, chunk, ct, resume, progress)
                    .await
                    .map(obj)
            }
            .await
        }

        "inlay_catalog" => {
            let env = a.string("env")?;
            async { registry.manager(&env, false, ct).await?.catalog(ct).await }.await
        }
        "inlay_inspect" => {
            let (env, app_id, revision) = (a.string("env")?, a.string("appId")?, a.string("revision")?);
            async { registry.manager(&env, false, ct).await?.inspect(&app_id, &revision, ct).await }.await
        }
        "inlay_jobs" => {
            let env = a.string("env")?;
            let page_size = a.opt_int("pageSize")?;
            let before = a.opt_string("before")?;
            async { registry.manager(&env, false, ct).await?.jobs(page_size, before.as_deref(), ct).await }.await
        }
        "inlay_job" => {
            let (env, job_id) = (a.string("env")?, a.string("jobId")?);
            async { registry.manager(&env, false, ct).await?.job(&job_id, ct).await }.await
        }
        "inlay_data_read" | "inlay_data_inspect" => {
            let (env, app_id) = (a.string("env")?, a.string("appId")?);
            async {
                let manager = registry.manager(&env, false, ct).await?;
                if name == "inlay_data_read" { manager.data_read(&app_id, ct).await } else { manager.data_inspect(&app_id, ct).await }
            }
            .await
        }
        "inlay_recover" => {
            let (env, request_id) = (a.string("env")?, a.string("requestId")?);
            async { registry.manager(&env, false, ct).await?.recover(&request_id, ct).await }.await
        }
        "inlay_install" => {
            let (env, zip_path) = (a.string("env")?, a.string("zipPath")?);
            let access_menu = a.opt_string("accessMenu")?;
            async { registry.manager(&env, true, ct).await?.install(&zip_path, access_menu.as_deref(), ct).await.map(obj) }.await
        }
        "inlay_preview" => {
            let (env, action) = (a.string("env")?, a.string("action")?);
            let target = ChangeTarget {
                app_id: a.opt_string("appId")?,
                revision: a.opt_string("revision")?,
                job_id: a.opt_string("jobId")?,
                report_policy: a.opt_string("reportPolicy")?,
                entry_id: a.opt_string("entryId")?,
                operation_id: a.opt_string("operationId")?,
                settings: a.opt_object("settings")?,
                remove_data: a.flag("removeData")?,
                menu_placement: a.opt_object("menuPlacement")?,
            };
            async { registry.manager(&env, false, ct).await?.preview(&action, target, ct).await.map(obj) }.await
        }
        "inlay_apply" => {
            let (env, action, plan_hash) = (a.string("env")?, a.string("action")?, a.string("planHash")?);
            let confirm = a.opt_string("confirm")?;
            async { registry.manager(&env, true, ct).await?.apply(&action, &plan_hash, confirm.as_deref(), ct).await.map(obj) }.await
        }
        "inlay_data_update" => {
            let (env, app_id, expected_hash) = (a.string("env")?, a.string("appId")?, a.string("expectedHash")?);
            let settings = a.object("settings")?;
            async { registry.manager(&env, true, ct).await?.data_update(&app_id, &expected_hash, &settings, ct).await.map(obj) }.await
        }
        "inlay_data_reconcile" => {
            let (env, app_id, plan_hash, confirm) = (a.string("env")?, a.string("appId")?, a.string("planHash")?, a.string("confirm")?);
            let settings = a.object("settings")?;
            let collections = a.object("collections")?;
            async {
                registry.manager(&env, true, ct).await?.data_reconcile(&app_id, &plan_hash, &confirm, &settings, &collections, ct).await.map(obj)
            }
            .await
        }
        _ => return Err(Unbound),
    })
}

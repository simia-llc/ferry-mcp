//! Ferry for one environment. Tools are general: the providers' published descriptors say which operations exist
//! and what each can change, so nothing here is written per provider.

use crate::datasets;
use crate::epicor::Epicor;
use crate::error::{Fault, Kind, ToolError};
use crate::journal::{self, ChangeGate, Journal};
use crate::json::{self, Encoder, Object, Value};
use crate::redact;
use crate::transfers;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Progress: done, total (0 when unknown) and the phase.
pub type Progress<'a> = Option<&'a (dyn Fn(i64, i64, &str) + Send + Sync)>;

/// Runs a future until it finishes or the caller cancels.
pub async fn cancellable<T>(future: impl Future<Output = Result<T, Fault>>, ct: &CancellationToken) -> Result<T, Fault> {
    tokio::select! {
        biased;
        _ = ct.cancelled() => Err(Fault::Canceled),
        result = future => result,
    }
}

pub fn report(progress: Progress, done: i64, total: i64, phase: &str) {
    if let Some(progress) = progress {
        progress(done, total, phase);
    }
}

// ---- Effects, aliases and review pairs ---------------------------------------------------------

pub const KINDS: [&str; 6] = ["read", "ownedState", "publication", "nativeMutation", "execution", "unknown"];

/// Whether an operation can change anything, which decides whether a lost reply is uncertain. Same four rules as
/// src/effects.mjs: a fixed table for host operations, a floor of known changes that a descriptor cannot lower,
/// the provider's published declaration, and "unknown" for the rest.
pub fn effect_of(operation: &str, plugin_operation: Option<&str>, descriptor: Option<&Object>) -> Result<String, Fault> {
    let fixed = |s: &str| Ok(s.to_string());
    match operation {
        "io.plan" | "io.status" | "io.list" | "batch.status" | "batch.items" | "bundle.status" => return fixed("read"),
        "bundle.begin" | "bundle.close" => return fixed("ownedState"),
        "bundle.advance" => return fixed("unknown"),
        "io.begin" | "io.seal" | "io.cancel" | "io.close" | "io.cleanup" | "batch.begin" | "batch.plan" | "batch.claim" | "batch.add"
        | "batch.seal" | "batch.cancel" | "batch.close" | "readers.open" | "readers.close" => return fixed("ownedState"),
        _ => {}
    }
    if operation.starts_with("io.") || operation.starts_with("batch.") || operation.starts_with("readers.") {
        return fixed("unknown");
    }
    match operation {
        "upload.publish" | "upload.reconcile" => return fixed("publication"),
        "upload.begin" | "upload.write" | "upload.advance" | "upload.cancel" | "upload.close" | "upload.cleanup" | "upload.cleanup.scan"
        | "upload.acquire" | "batch.selectionComplete" => return fixed("ownedState"),
        _ => {}
    }
    if operation == "plugin.call" {
        // Known mutations form a floor: a stale or wrong declaration cannot make a change look like a read.
        match plugin_operation {
            Some("publish" | "archive.save") => return fixed("publication"),
            Some(
                "delete" | "updateMetadata" | "rename" | "move" | "directory.create" | "directory.ensure" | "directory.remove"
                | "directory.rename" | "directory.move",
            ) => return fixed("nativeMutation"),
            Some("read.begin" | "read.close") => return fixed("ownedState"),
            Some("read.status") => return fixed("read"),
            _ => {}
        }
        let row = descriptor.and_then(|d| d.get("operationEffects")).and_then(Value::as_array).and_then(|rows| {
            rows.iter().filter_map(Value::as_object).find(|row| row.get("operation").and_then(Value::as_str) == plugin_operation)
        });
        let declared = row.and_then(|row| row.get("effect")).filter(|e| !e.is_null()).map(|e| e.as_str().unwrap_or("(not text)").to_string());
        if let Some(declared) = declared {
            return if KINDS.contains(&declared.as_str()) {
                Ok(declared)
            } else {
                Err(Fault::tool("FERRY_RESPONSE", format!("Invalid provider operation effect '{declared}'.")))
            };
        }
        return fixed("unknown");
    }
    match operation {
        "delete" | "updateMetadata" => fixed("nativeMutation"),
        "settings.effective" | "plugins.list" | "plugins.refresh" | "stat" | "list" | "read" | "upload.status" | "upload.status.acquire" => fixed("read"),
        _ => fixed("unknown"),
    }
}

/// Permanent aliases for renamed providers, the same table as the Ferry host (server/Dispatch.cs). Ferry lists only
/// current addresses, so an earlier address is looked up under its current one. Never remove an entry.
pub fn current_provider(plugin: &str) -> &str {
    match plugin {
        "FerryEpicorBOExport/FerryPlugin_EpicorBOExport" => "FerryBOExport/FerryPlugin_BOExport",
        "FerryEpicorDbExport/FerryPlugin_EpicorDbExport" => "FerryDbExport/FerryPlugin_DbExport",
        other => other,
    }
}

/// An apply operation the provider binds to a preview's planDigest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReviewPair {
    pub plugin: &'static str,
    pub preview: &'static str,
    pub apply: &'static str,
}

/// The provider operations whose apply re-checks a planDigest from its preview, as declared in
/// contracts/review-pairs.json. Keep this list equal to that file and the providers' contracts.
pub const REVIEW_PAIRS: [ReviewPair; 4] = [
    ReviewPair { plugin: "FerryEfx/FerryPlugin_Efx", preview: "copy.preview", apply: "copy.apply" },
    ReviewPair { plugin: "FerryEfx/FerryPlugin_Efx", preview: "import.preview", apply: "import.managed" },
    ReviewPair { plugin: "FerryBpm/FerryPlugin_Bpm", preview: "copy.preview", apply: "copy.apply" },
    ReviewPair { plugin: "FerryBpm/FerryPlugin_Bpm", preview: "import.preview", apply: "import.apply" },
];

pub fn pair_for_apply(plugin: &str, operation: &str) -> Option<ReviewPair> {
    REVIEW_PAIRS.iter().copied().find(|p| p.plugin == plugin && p.apply == operation)
}

pub fn pair_for_preview(plugin: &str, operation: &str) -> Option<ReviewPair> {
    REVIEW_PAIRS.iter().copied().find(|p| p.plugin == plugin && p.preview == operation)
}

// ---- The channel -------------------------------------------------------------------------------

/// One answered Ferry call: the rebuilt result object and, for a byte read, the bytes.
#[derive(Clone, Debug)]
pub struct Reply {
    pub value: Object,
    pub bytes: Option<Vec<u8>>,
}

/// Sends one ferry/2 operation to the Ferry host.
pub trait Channel: Send + Sync {
    fn call<'a>(&'a self, operation: &'a str, args: &'a Object, bytes: Option<&'a [u8]>, ct: &'a CancellationToken) -> BoxFuture<'a, Result<Reply, Fault>>;
}

/// Calls Ferry's published host Function, {library}/Dispatch, over REST v2.
pub struct EpicorChannel {
    pub epicor: Arc<Epicor>,
    pub library: String,
}

pub const UNCERTAIN_NEXT: &str = "Do not repeat the change. Run the provider's reconcile or status operation (for example operation.reconcile or operation.status) with the same operationId or requestId.";

impl Channel for EpicorChannel {
    fn call<'a>(&'a self, operation: &'a str, args: &'a Object, bytes: Option<&'a [u8]>, ct: &'a CancellationToken) -> BoxFuture<'a, Result<Reply, Fault>> {
        Box::pin(async move {
            // Encoding runs before anything is sent, so its failures are known not applied.
            let request = datasets::request(operation, args).map_err(|error| match error {
                Fault::Tool(e) if e.kind != Kind::NotSent => Fault::Tool(ToolError::not_sent(&e.code, e.message)),
                other => other,
            })?;
            let mut parameters = Object::new();
            parameters.insert("iOperation", Value::str(operation));
            parameters.insert("iRequest", Value::Object(request));
            parameters.insert(
                "iBase64",
                Value::str(bytes.map(|b| base64::engine::general_purpose::STANDARD.encode(b)).unwrap_or_default()),
            );
            let native = cancellable(self.epicor.call_function(&self.library, "Dispatch", &parameters), ct).await?;
            read_reply(operation, args, &native)
        })
    }
}

pub fn read_reply(operation: &str, args: &Object, native: &Object) -> Result<Reply, Fault> {
    let outputs = match native.get("parameters") {
        Some(Value::Object(o)) => o,
        _ => native,
    };
    let flag = |name: &str| outputs.get(name).and_then(Value::as_bool);
    let text = |name: &str| outputs.get(name).and_then(Value::as_str);
    let (Some(success), Some(_retryable), Some(uncertain), Some(base64), Some(cursor), Some(code), Some(message), Some(epicor_message)) = (
        flag("oSuccess"),
        flag("oRetryable"),
        flag("oUncertain"),
        text("oBase64"),
        text("oNextCursor"),
        text("oErrorCode"),
        text("oErrorMessage"),
        text("oEpicorMessage"),
    ) else {
        return Err(Fault::tool("FERRY_RESPONSE", "Epicor returned an invalid Ferry Function response."));
    };
    let error_data = outputs.get("oErrorData").and_then(Value::as_object);
    if !success {
        // Only the allow-listed, reduced error data leaves this function.
        let safe = redact::safe_error_data(error_data.map(|o| Value::Object(o.clone())).as_ref());
        let error_code = if is_error_code(code) { code.to_string() } else { "OPERATION_FAILED".to_string() };
        let mut text = if message.is_empty() { "Ferry request failed.".to_string() } else { message.to_string() };
        if !epicor_message.is_empty() && epicor_message != message {
            text.push_str(&format!(" Epicor: {epicor_message}"));
        }
        // The message and Epicor text are native too; they are reduced as the error data is.
        let mut text = redact::reduce(&text);
        // Ferry's error tables (for example compiler Diagnostics or Conflicts) are the detail a caller acts on.
        if let Some(safe) = safe {
            text.push_str(" Details: ");
            text.push_str(&safe.to_text_with(Encoder::Relaxed));
        }
        // Ferry says when it cannot know whether the change happened; that is not a refusal.
        if uncertain {
            return Err(Fault::Tool(ToolError::uncertain("Ferry", &error_code, &text, UNCERTAIN_NEXT)));
        }
        return Err(Fault::Tool(ToolError::refused(&error_code, text, true)));
    }
    let byte_read = operation == "read" || (operation == "plugin.call" && args.get("pluginOperation").and_then(Value::as_str) == Some("read"));
    if !byte_read && !base64.is_empty() {
        return Err(Fault::tool("FERRY_RESPONSE", "Ferry returned unexpected file bytes."));
    }
    let value = datasets::result(operation, outputs.get("oData").and_then(Value::as_object), cursor, error_data)?;
    let bytes = if byte_read {
        Some(decode_base64(base64).ok_or_else(|| Fault::tool("FERRY_RESPONSE", "Ferry returned invalid file bytes."))?)
    } else {
        None
    };
    Ok(Reply { value, bytes })
}

fn is_error_code(code: &str) -> bool {
    let mut chars = code.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase()) && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Convert.FromBase64String: white space is ignored, padding is required.
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    base64::engine::general_purpose::STANDARD.decode(compact).ok()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    journal::hex(&Sha256::digest(bytes))
}

// ---- The service -------------------------------------------------------------------------------

// Ferry's own provider default chunk (plugins/managed/OwnedIO.cs). A request, not a ceiling: the provider admits at
// most its own maximum, and callers may ask for more or less.
pub const DEFAULT_CHUNK_BYTES: i64 = 1024 * 1024;
const CHECK_HINT: &str = "Check the target with ferry_read (stat, list or the provider's status operation) before trying again.";
pub const HOST_PLUGIN: &str = "host";
const HOST_FILE_OPERATIONS: [&str; 5] = ["stat", "list", "read", "delete", "updateMetadata"];

/// The local folder for temporary downloads that are verified and then deleted.
pub fn scratch_folder() -> std::path::PathBuf {
    std::env::temp_dir().join("ferry-mcp")
}

struct Reviewed {
    pair: ReviewPair,
    preview_arguments: Object,
    plan: Object,
}

pub struct FerryService {
    pub channel: Arc<dyn Channel>,
    pub journal: Arc<Journal>,
    pub gate: ChangeGate,
    reviewed: Mutex<HashMap<String, Reviewed>>,
    descriptors: Mutex<Option<Object>>,
}

fn invalid(message: impl Into<String>) -> Fault {
    Fault::tool("INVALID_REQUEST", message)
}

/// Waits for this environment's change gate, or the caller's cancellation.
pub async fn hold(gate: &ChangeGate, ct: &CancellationToken) -> Result<tokio::sync::OwnedMutexGuard<()>, Fault> {
    cancellable(async { Ok(gate.clone().lock_owned().await) }, ct).await
}

impl FerryService {
    pub fn new(channel: Arc<dyn Channel>, journal: Arc<Journal>, gate: ChangeGate) -> Self {
        FerryService { channel, journal, gate, reviewed: Mutex::new(HashMap::new()), descriptors: Mutex::new(None) }
    }

    /// Downloads a whole file through a verified snapshot and checks it against the expected descriptor.
    pub async fn read_verified(&self, source: &Object, descriptor: Option<&Object>, ct: &CancellationToken) -> Result<Vec<u8>, Fault> {
        let plugin = source.get("plugin").and_then(Value::as_str).ok_or_else(|| invalid("The file source names no provider."))?;
        let location = source.get("location").and_then(Value::as_object).ok_or_else(|| invalid("The file source has no location."))?;
        let folder = scratch_folder();
        std::fs::create_dir_all(&folder).map_err(|e| Fault::io(&e))?;
        let scratch = folder.join(format!("{}.bin", journal::guid_n()));
        let path = scratch.to_string_lossy().into_owned();
        let outcome = async {
            let downloaded = transfers::download(self.channel.as_ref(), plugin, location, &path, false, DEFAULT_CHUNK_BYTES, &journal::guid_d(), ct, false, None).await?;
            if let Some(descriptor) = descriptor {
                let sha_differs = descriptor.get("sha256").and_then(Value::as_str).is_some_and(|expected| Some(expected) != downloaded.get("sha256").and_then(Value::as_str));
                let length_differs = descriptor
                    .get("byteLength")
                    .filter(|v| !v.is_null())
                    .is_some_and(|length| Some(length.to_text()) != downloaded.get("byteLength").map(Value::to_text));
                if sha_differs || length_differs {
                    return Err(Fault::tool("INTEGRITY", "The downloaded file differs from its expected descriptor."));
                }
            }
            std::fs::read(&scratch).map_err(|e| Fault::io(&e))
        }
        .await;
        let _ = std::fs::remove_file(&scratch);
        outcome
    }

    // ---- Discovery ---------------------------------------------------------------------------

    pub async fn providers(&self, refresh: bool, ct: &CancellationToken) -> Result<Object, Fault> {
        let reply = self.channel.call(if refresh { "plugins.refresh" } else { "plugins.list" }, &Object::new(), None, ct).await?;
        let plugins = match reply.value.get("plugins") {
            Some(Value::Object(o)) => o.clone(),
            _ => Object::new(),
        };
        *self.descriptors.lock().unwrap() = Some(plugins.clone());
        let mut rows = Vec::new();
        for (id, node) in plugins.iter() {
            let Value::Object(descriptor) = node else {
                return Err(Fault::Other("Unable to cast object of type 'JsonValue' to type 'JsonObject'.".into()));
            };
            let mut row = Object::new();
            row.insert("plugin", Value::str(id));
            row.insert("name", descriptor.get("name").cloned().unwrap_or(Value::Null));
            row.insert("contractVersion", descriptor.get("contractVersion").cloned().unwrap_or(Value::Null));
            row.insert("operations", Value::Array(operations(id, descriptor)?));
            rows.push(Value::Object(row));
        }
        let mut result = Object::new();
        result.insert("providers", Value::Array(rows));
        result.insert("errors", reply.value.get("errors").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Array(Vec::new())));
        Ok(result)
    }

    pub async fn describe(&self, plugin: &str, ct: &CancellationToken) -> Result<Object, Fault> {
        let descriptor = self.descriptor(plugin, ct).await?;
        let mut copy = descriptor.clone();
        copy.insert("plugin", Value::str(plugin));
        copy.insert("operations", Value::Array(operations(plugin, &descriptor)?));
        copy.remove("operationEffects");
        Ok(copy)
    }

    pub async fn settings(&self, ct: &CancellationToken) -> Result<Object, Fault> {
        Ok(self.channel.call("settings.effective", &Object::new(), None, ct).await?.value)
    }

    // ---- Reads -------------------------------------------------------------------------------

    pub async fn read(&self, plugin: &str, operation: &str, arguments: Option<&Object>, ct: &CancellationToken) -> Result<Object, Fault> {
        let (host, args) = route(plugin, operation, arguments)?;
        let effect = self.effect(&host, plugin, operation, ct).await?;
        if effect != "read" {
            let tool = if pair_for_apply(plugin, operation).is_none() { "ferry_change" } else { "ferry_preview and ferry_apply" };
            return Err(Fault::tool("NOT_A_READ", format!("{operation} on {plugin} has effect '{effect}'. Use {tool}.")));
        }
        let reply = self.channel.call(&host, &args, None, ct).await?;
        let mut result = Object::new();
        result.insert("result", Value::Object(reply.value));
        if let Some(bytes) = reply.bytes {
            result.insert("byteLength", Value::int(bytes.len() as i64));
            result.insert("sha256", Value::str(sha256_hex(&bytes)));
            result.insert("base64", Value::str(base64::engine::general_purpose::STANDARD.encode(&bytes)));
        }
        Ok(result)
    }

    // ---- Changes -----------------------------------------------------------------------------

    /// Any operation that can change something and has no preview binding. Journaled; a lost reply is OUTCOME_UNKNOWN.
    pub async fn change(&self, plugin: &str, operation: &str, arguments: Option<&Object>, ct: &CancellationToken) -> Result<Object, Fault> {
        let (host, args) = route(plugin, operation, arguments)?;
        let effect = self.effect(&host, plugin, operation, ct).await?;
        if effect == "read" {
            return Err(Fault::tool("IS_A_READ", format!("{operation} on {plugin} only reads. Use ferry_read.")));
        }
        if let Some(pair) = pair_for_apply(plugin, operation) {
            return Err(Fault::tool(
                "REVIEW_REQUIRED",
                format!("{operation} applies a reviewed plan. Call ferry_preview with {} first, then ferry_apply.", pair.preview),
            ));
        }
        let _held = hold(&self.gate, ct).await?;
        let mut entry = entry("change", plugin, operation, &effect, &args);
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let (reply, note) = journal::submit(&self.journal, &mut entry, self.channel.call(&host, &args, None, ct), CHECK_HINT).await?;
        let mut result = Object::new();
        result.insert("outcome", Value::str("done"));
        result.insert("effect", Value::str(&effect));
        result.insert("result", Value::Object(reply.value));
        journal::add_note(&mut result, &note);
        Ok(result)
    }

    /// Runs a preview whose apply re-checks its planDigest, and remembers the plan for ferry_apply.
    pub async fn preview(&self, plugin: &str, operation: &str, arguments: Option<&Object>, ct: &CancellationToken) -> Result<Object, Fault> {
        let Some(pair) = pair_for_preview(plugin, operation) else {
            let all: Vec<String> = REVIEW_PAIRS.iter().map(|p| format!("{} {}", p.plugin, p.preview)).collect();
            return Err(Fault::tool(
                "NOT_A_PREVIEW",
                format!("{operation} on {plugin} is not a preview that an apply binds to. Previews: {}.", all.join(", ")),
            ));
        };
        let args = arguments.cloned().unwrap_or_default();
        let (host, routed) = route(plugin, operation, Some(&args))?;
        // The pairs are fixed here, but the installed provider decides the effect: a preview must not change native data.
        let effect = self.effect(&host, plugin, operation, ct).await?;
        if effect != "read" && effect != "ownedState" {
            return Err(Fault::tool(
                "NOT_A_PREVIEW",
                format!("The installed {plugin} declares {operation} as '{effect}', so it is not run as a preview."),
            ));
        }
        let reply = self.channel.call(&host, &routed, None, ct).await?;
        let plan = reply.value;
        let digest = plan.get("planDigest").and_then(Value::as_str).map(str::to_string);
        let can_apply = digest.as_deref().is_some_and(|d| !d.is_empty()) && plan.get("canApply").and_then(Value::as_bool) != Some(false);
        if can_apply {
            let key = review_key(&pair, digest.as_deref().unwrap_or_default());
            self.reviewed.lock().unwrap().insert(key, Reviewed { pair, preview_arguments: args.clone(), plan: plan.clone() });
        }
        let next = if can_apply {
            format!(
                "Review the plan, then call ferry_apply with operation {} and this planDigest. Arguments default to the reviewed plan's facts, or the preview's arguments.",
                pair.apply
            )
        } else {
            "The provider reported problems or returned no planDigest, so this plan cannot be applied. Nothing was changed.".to_string()
        };
        let mut result = Object::new();
        result.insert("plan", Value::Object(plan));
        result.insert("planDigest", Value::opt_str(digest.as_deref()));
        result.insert("canApply", Value::Bool(can_apply));
        result.insert("applyOperation", Value::str(pair.apply));
        result.insert("next", Value::str(next));
        Ok(result)
    }

    /// Applies a plan previewed in this session. The provider re-checks the digest against current facts.
    pub async fn apply(&self, plugin: &str, operation: &str, plan_digest: &str, arguments: Option<&Object>, ct: &CancellationToken) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        let Some(pair) = pair_for_apply(plugin, operation) else {
            return Err(Fault::tool("NOT_AN_APPLY", format!("{operation} on {plugin} does not apply a reviewed plan. Use ferry_change.")));
        };
        let key = review_key(&pair, plan_digest);
        let (mut args, preview_arguments) = {
            let reviewed = self.reviewed.lock().unwrap();
            let Some(review) = reviewed.get(&key) else {
                return Err(Fault::tool(
                    "NOT_REVIEWED",
                    format!("No {} with that planDigest was reviewed in this session. Call ferry_preview first.", pair.preview),
                ));
            };
            debug_assert_eq!(review.pair, pair);
            // Without explicit arguments, apply what was reviewed: the plan's own facts (copy) or the preview's arguments (import).
            let args = match arguments {
                Some(a) => a.clone(),
                None => match review.plan.get("facts") {
                    Some(Value::Object(facts)) => facts.clone(),
                    _ => review.preview_arguments.clone(),
                },
            };
            (args, review.preview_arguments.clone())
        };
        if let Some(supplied) = args.get("planDigest").filter(|v| !v.is_null())
            && supplied.as_str() != Some(plan_digest)
        {
            return Err(invalid("arguments.planDigest differs from planDigest."));
        }
        args.insert("planDigest", Value::str(plan_digest));
        // A receipt identity lets the provider reconcile a lost reply instead of repeating the change.
        if args.get("operationId").is_none_or(Value::is_null) {
            args.insert("operationId", Value::str(journal::guid_d()));
        }
        let (host, routed) = route(plugin, operation, Some(&args))?;
        // A request that cannot be encoded fails here and keeps the review.
        datasets::request(&host, &routed)?;
        self.reviewed.lock().unwrap().remove(&key);

        let mut entry = entry("apply", plugin, operation, "nativeMutation", &routed);
        entry.insert("previewArguments", Value::Object(preview_arguments));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let operation_id = args.get("operationId").cloned().unwrap_or(Value::Null);
        let hint = format!("Read the provider's receipt for operationId {} before trying again.", json::node_text(&operation_id));
        let (reply, note) = journal::submit(&self.journal, &mut entry, self.channel.call(&host, &routed, None, ct), &hint).await?;
        let mut result = Object::new();
        result.insert("outcome", Value::str("done"));
        result.insert("operationId", operation_id);
        result.insert("result", Value::Object(reply.value));
        journal::add_note(&mut result, &note);
        Ok(result)
    }

    // ---- Transfers ---------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn upload(
        &self,
        plugin: &str,
        location: &Object,
        local_path: &str,
        on_exists: &str,
        requested_chunk_bytes: Option<i64>,
        request_id: Option<&str>,
        ct: &CancellationToken,
        progress: Progress<'_>,
    ) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        let request_id = request_id.map(str::to_string).unwrap_or_else(journal::guid_d);
        transfers::upload(
            self.channel.as_ref(),
            &self.journal,
            plugin,
            location,
            local_path,
            on_exists,
            requested_chunk_bytes.unwrap_or(DEFAULT_CHUNK_BYTES),
            &request_id,
            ct,
            progress,
        )
        .await
    }

    /// For a caller that already holds this environment's change gate (Inlay's large install).
    pub async fn upload_holding_gate(&self, plugin: &str, location: &Object, local_path: &str, request_id: &str, ct: &CancellationToken) -> Result<Object, Fault> {
        transfers::upload(self.channel.as_ref(), &self.journal, plugin, location, local_path, "fail", DEFAULT_CHUNK_BYTES, request_id, ct, None).await
    }

    /// Deletes a temporary upload this server published, as Inlay's page does: only while it still carries this
    /// transfer's FileStore marker and its bytes verify through a snapshot, and only at that revision. The caller
    /// holds the change gate. Returns None when deleted, otherwise why it was kept.
    pub async fn delete_owned_upload_holding_gate(&self, receipt: &Object, scratch_folder: &std::path::Path, ct: &CancellationToken) -> Result<Option<String>, Fault> {
        let source = receipt.get("destination").and_then(Value::as_object);
        let plugin = source.and_then(|s| s.get("plugin")).and_then(Value::as_str);
        let location = source.and_then(|s| s.get("location")).and_then(Value::as_object);
        let transfer = receipt.get("transferId").and_then(Value::as_str);
        let sha = receipt.get("sha256").and_then(Value::as_str);
        let (Some(plugin), Some(location), Some(transfer), Some(sha)) = (plugin, location, transfer, sha) else {
            return Ok(Some("the publication receipt is incomplete.".into()));
        };
        let Some(transfer_id) = json::normalize_guid(Some(transfer)) else {
            return Ok(Some("the publication receipt is incomplete.".into()));
        };
        let stat_args = file_args(plugin, location);
        let stat = self.channel.call("stat", &stat_args, None, ct).await?.value;
        if stat.get("exists").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let file = json::at(Some(&Value::Object(stat.clone())), "file")?.cloned();
        let provider = json::at(file.as_ref(), "provider")?.cloned();
        if json::text_of(provider.as_ref(), "category")? != Some(format!("Ferry.{transfer_id}").as_str()) {
            return Ok(Some("the file no longer carries this transfer's Ferry marker.".into()));
        }
        let scratch = scratch_folder.join(format!("verify-{}.bin", journal::guid_n()));
        std::fs::create_dir_all(scratch_folder).map_err(|e| Fault::io(&e))?;
        let path = scratch.to_string_lossy().into_owned();
        let verified = transfers::download(self.channel.as_ref(), plugin, location, &path, false, DEFAULT_CHUNK_BYTES, &journal::guid_d(), ct, false, None).await;
        let _ = std::fs::remove_file(&scratch);
        let verified = verified?;
        if verified.get("sha256").and_then(Value::as_str) != Some(sha)
            || verified.get("cleanupPending").and_then(Value::as_bool) == Some(true)
            || verified.get("revision").is_none_or(Value::is_null)
        {
            return Ok(Some("its content, snapshot cleanup or revision could not be verified.".into()));
        }
        let mut arguments = Object::new();
        arguments.insert("location", Value::Object(location.clone()));
        arguments.insert("expectedRevision", verified.get("revision").cloned().unwrap_or(Value::Null));
        let mut delete = Object::new();
        delete.insert("plugin", Value::str(plugin));
        delete.insert("arguments", Value::Object(arguments));
        self.channel.call("delete", &delete, None, ct).await?;
        let after = self.channel.call("stat", &stat_args, None, ct).await?.value;
        Ok(if after.get("exists").and_then(Value::as_bool) == Some(false) { None } else { Some("deletion was not confirmed.".into()) })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn download(
        &self,
        plugin: &str,
        location: &Object,
        local_path: &str,
        overwrite: bool,
        requested_chunk_bytes: Option<i64>,
        ct: &CancellationToken,
        resume: bool,
        progress: Progress<'_>,
    ) -> Result<Object, Fault> {
        transfers::download(
            self.channel.as_ref(),
            plugin,
            location,
            local_path,
            overwrite,
            requested_chunk_bytes.unwrap_or(DEFAULT_CHUNK_BYTES),
            &journal::guid_d(),
            ct,
            resume,
            progress,
        )
        .await
    }

    /// Repeats one provider operation until the result reports it finished: a field equal to a value the caller names.
    /// No count limit: it stops when done, when the provider refuses, when the answer stops changing (reported as
    /// stalled) or when the caller cancels. Changes go through the gate and journal on every call.
    #[allow(clippy::too_many_arguments)]
    pub async fn follow(
        &self,
        plugin: &str,
        operation: &str,
        arguments: Option<&Object>,
        done_field: &str,
        done_value: Option<&Value>,
        ct: &CancellationToken,
        progress: Progress<'_>,
    ) -> Result<Object, Fault> {
        if done_field.trim().is_empty() {
            return Err(invalid("doneField is required, for example complete or phase."));
        }
        let (host, _) = route(plugin, operation, arguments)?;
        let reads = self.effect(&host, plugin, operation, ct).await? == "read";
        let mut last: Option<Value> = None;
        let mut calls: i64 = 1;
        let mut note = String::new();
        loop {
            let answer = if reads { self.read(plugin, operation, arguments, ct).await? } else { self.change(plugin, operation, arguments, ct).await? };
            let reply = answer.get("result").cloned().unwrap_or(Value::Null);
            if let Some(Value::String(text)) = answer.get("journalNote") {
                note.clone_from(text);
            }
            let mut field: Option<Value> = Some(reply.clone());
            for part in done_field.split('.') {
                field = json::at(field.as_ref(), part)?.cloned();
            }
            let field = field.filter(|v| !v.is_null());
            let done = match done_value {
                Some(Value::Array(any)) => any.iter().any(|v| json::deep_equals(field.as_ref(), Some(v))),
                other => json::deep_equals(field.as_ref(), other),
            };
            if done {
                let mut result = Object::new();
                result.insert("outcome", Value::str("done"));
                result.insert("calls", Value::int(calls));
                result.insert("stoppedOn", field.unwrap_or(Value::Null));
                result.insert("result", reply);
                journal::add_note(&mut result, &note);
                return Ok(result);
            }
            if last.as_ref().is_some_and(|previous| json::deep_equals(Some(previous), Some(&reply))) {
                let mut result = Object::new();
                result.insert("outcome", Value::str("stalled"));
                result.insert("calls", Value::int(calls));
                result.insert("result", reply);
                result.insert("next", Value::str("Two calls in a row returned the same answer. Read the provider's status before continuing."));
                journal::add_note(&mut result, &note);
                return Ok(result);
            }
            last = Some(reply);
            report(progress, calls, 0, &format!("{operation} call {calls}"));
            calls += 1;
        }
    }

    // ---- Plumbing ----------------------------------------------------------------------------

    async fn effect(&self, host: &str, plugin: &str, operation: &str, ct: &CancellationToken) -> Result<String, Fault> {
        if host == "plugin.call" {
            let descriptor = self.descriptor(plugin, ct).await?;
            effect_of(host, Some(operation), Some(&descriptor))
        } else {
            effect_of(host, None, None)
        }
    }

    async fn descriptor(&self, plugin: &str, ct: &CancellationToken) -> Result<Object, Fault> {
        // Ferry lists a renamed provider only under its current address; the host accepts either.
        let plugin = current_provider(plugin);
        let known = |descriptors: &Option<Object>| descriptors.as_ref().and_then(|d| d.get(plugin)).and_then(Value::as_object).cloned();
        if let Some(found) = known(&self.descriptors.lock().unwrap()) {
            return Ok(found);
        }
        self.providers(false, ct).await?;
        known(&self.descriptors.lock().unwrap()).ok_or_else(|| {
            Fault::tool("PLUGIN_UNAVAILABLE", format!("Provider {plugin} is not installed or not visible to this user. Call ferry_providers."))
        })
    }
}

/// stat, list, read, delete and updateMetadata are host operations routed to a provider; everything else is plugin.call.
pub fn route(plugin: &str, operation: &str, arguments: Option<&Object>) -> Result<(String, Object), Fault> {
    if plugin.trim().is_empty() {
        return Err(invalid("plugin is required, for example FerryStorage/FerryPlugin_FileStore, or \"host\"."));
    }
    if operation.trim().is_empty() {
        return Err(invalid("operation is required."));
    }
    if plugin == HOST_PLUGIN {
        if operation == "plugin.call" || HOST_FILE_OPERATIONS.contains(&operation) {
            return Err(invalid(format!("{operation} needs a provider; give its plugin instead of \"host\".")));
        }
        return Ok((operation.to_string(), arguments.cloned().unwrap_or_default()));
    }
    let mut args = Object::new();
    args.insert("plugin", Value::str(plugin));
    args.insert("arguments", Value::Object(arguments.cloned().unwrap_or_default()));
    if HOST_FILE_OPERATIONS.contains(&operation) {
        return Ok((operation.to_string(), args));
    }
    args.insert("pluginOperation", Value::str(operation));
    Ok(("plugin.call".to_string(), args))
}

fn operations(plugin: &str, descriptor: &Object) -> Result<Vec<Value>, Fault> {
    let names: Vec<&str> = descriptor.get("operations").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut rows = Vec::new();
    for name in names {
        let mut row = Object::new();
        row.insert("operation", Value::str(name));
        row.insert("effect", Value::str(effect_of("plugin.call", Some(name), Some(descriptor))?));
        if let Some(apply) = pair_for_apply(plugin, name) {
            row.insert("preview", Value::str(apply.preview));
        }
        if let Some(preview) = pair_for_preview(plugin, name) {
            row.insert("apply", Value::str(preview.apply));
        }
        rows.push(Value::Object(row));
    }
    Ok(rows)
}

fn review_key(pair: &ReviewPair, digest: &str) -> String {
    format!("{}\n{}\n{digest}", pair.plugin, pair.apply)
}

pub fn file_args(plugin: &str, location: &Object) -> Object {
    let mut arguments = Object::new();
    arguments.insert("location", Value::Object(location.clone()));
    let mut args = Object::new();
    args.insert("plugin", Value::str(plugin));
    args.insert("arguments", Value::Object(arguments));
    args
}

// Host operations journal their own top-level arguments.
fn entry(kind: &str, plugin: &str, operation: &str, effect: &str, args: &Object) -> Object {
    let mut entry = Object::new();
    entry.insert("product", Value::str("ferry"));
    entry.insert("kind", Value::str(kind));
    entry.insert("plugin", Value::str(plugin));
    entry.insert("operation", Value::str(operation));
    entry.insert("effect", Value::str(effect));
    entry.insert(
        "arguments",
        args.get("arguments").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| Value::Object(args.clone())),
    );
    entry.insert("phase", Value::str("submitting"));
    entry
}

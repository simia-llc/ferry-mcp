//! Inlay application management for one environment: the Applications page's operations, review rules and
//! verification, without a browser.

use crate::epicor::Epicor;
use crate::error::{CLEANUP_PENDING, Fault, Kind, ToolError};
use crate::ferry::{self, BoxFuture, FerryService, cancellable, hold};
use crate::journal::{self, ChangeGate, Journal};
use crate::json::{self, Object, Value};
use crate::redact;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// ---- Reading facts the way the page's JavaScript does --------------------------------------------

fn str_of(node: Option<&Value>, name: &str) -> Result<Option<String>, Fault> {
    Ok(json::text_of(node, name)?.map(str::to_string))
}

fn bool_of(node: Option<&Value>, name: &str) -> Result<Option<bool>, Fault> {
    json::bool_of(node, name)
}

fn truthy_at(node: Option<&Value>, name: &str) -> Result<bool, Fault> {
    Ok(json::truthy(json::at(node, name)?))
}

fn contains(list: Option<&Value>, value: &str) -> bool {
    matches!(list, Some(Value::Array(items)) if items.iter().any(|item| item.as_str() == Some(value)))
}

// ---- The channel -------------------------------------------------------------------------------

/// Sends one Inlay server operation and returns its result (null when there is none).
pub trait InlayChannel: Send + Sync {
    fn invoke<'a>(&'a self, operation: &'a str, payload: Object, ct: &'a CancellationToken) -> BoxFuture<'a, Result<Value, Fault>>;
    fn recover<'a>(&'a self, _response_id: &'a str, _ct: &'a CancellationToken) -> BoxFuture<'a, Result<Value, Fault>> {
        Box::pin(async { Err(Fault::tool("NOT_RECOVERABLE", "This channel cannot recover result files.")) })
    }
}

/// Inlay's Execute envelope (server/execute.cs): iRequest is base64 UTF-8 JSON {id, generation, operation, payload};
/// oResponse carries {id, generation, result | error}.
///
/// Results over Inlay's direct response budget arrive as an encrypted FileStore file (src/result-transfer.mjs): every
/// request carries a fresh AES-256 key, the file is downloaded through Ferry with its snapshot and SHA-256 checks,
/// decrypted (12-byte nonce, ciphertext, 16-byte tag) and then removed with response.close. Keys are held in memory
/// only, so a lost reply can be recovered with inlay_recover while this server runs.
pub struct EpicorInlayChannel {
    pub epicor: Arc<Epicor>,
    pub library: String,
    pub files: Option<Arc<FerryService>>,
    /// Request id (compared without case) to its operation and key.
    keys: Mutex<HashMap<String, (String, [u8; 32])>>,
}

impl EpicorInlayChannel {
    pub fn new(epicor: Arc<Epicor>, library: String, files: Option<Arc<FerryService>>) -> Self {
        EpicorInlayChannel { epicor, library, files, keys: Mutex::new(HashMap::new()) }
    }

    fn forget(&self, id: &str) {
        self.keys.lock().unwrap().remove(&id.to_lowercase());
    }

    async fn invoke_inner(&self, operation: &str, payload: Object, ct: &CancellationToken) -> Result<Value, Fault> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("the system random source is available");
        let transfer_key = if operation.starts_with("response.") { None } else { Some(&key) };
        let (request, id, generation) = envelope_create(operation, payload, transfer_key);
        self.keys.lock().unwrap().insert(id.to_lowercase(), (operation.to_string(), key));
        let mut parameters = Object::new();
        parameters.insert("iRequest", Value::str(request));
        let attempt = async {
            let outputs = cancellable(self.epicor.call_function(&self.library, "Execute", &parameters), ct).await?;
            envelope_read(outputs.get("oResponse").and_then(Value::as_str), &id, &generation)
        }
        .await;
        let reply = match attempt {
            Ok(reply) => reply,
            Err(Fault::Tool(error)) if error.is_refused() => {
                self.forget(&id);
                return Err(Fault::Tool(error));
            }
            Err(Fault::Tool(error)) if matches!(error.kind, Kind::Uncertain { .. }) => {
                return Err(Fault::Tool(error.with_detail(&format!(" (Inlay request {id})"))));
            }
            // The key stays for inlay_recover: the server may have stored a result file for this request.
            Err(Fault::Tool(error)) => return Err(Fault::tool(&error.code, format!("{} (Inlay request {id})", error.message))),
            Err(other) => return Err(other),
        };
        match reply {
            InlayReply::Result(result) => {
                self.forget(&id);
                Ok(result)
            }
            InlayReply::File(file) => {
                // The operation ran. A refusal or sign-in failure while its result is read says nothing about the
                // operation, so it must not pass as one.
                let result = self.finish(&id, &key, &file, ct).await.map_err(|error| {
                    let transient = is_transient(&error);
                    match error {
                        Fault::Tool(e) if e.is_refused() || e.kind == Kind::NotSent || matches!(e.kind, Kind::Epicor { status: 401 | 403 }) => Fault::Tool(ToolError {
                            code: "RESULT_FILE".to_string(),
                            message: format!("Inlay ran the request and stored its result as a file, which could not be read ({}: {}). inlay_recover can read it without running the request again. (Inlay request {id})", e.code, e.message),
                            kind: Kind::ResultFile { transient },
                        }),
                        other => other,
                    }
                })?;
                self.forget(&id);
                Ok(result)
            }
        }
    }

    async fn finish(&self, id: &str, key: &[u8; 32], file: &Object, ct: &CancellationToken) -> Result<Value, Fault> {
        let Some(files) = &self.files else {
            return Err(Fault::tool("RESULT_FILE", format!("Inlay stored the result as a file (request {id}) and no Ferry route is available to read it.")));
        };
        let file_value = Value::Object(file.clone());
        let descriptor = json::at(Some(&file_value), "descriptor")?;
        let sha = json::text_of(descriptor, "sha256")?;
        let source = file.get("source").and_then(Value::as_object);
        let invalid = || Fault::tool("INLAY_RESPONSE", "Invalid Inlay result-file receipt.");
        if file.get("format").and_then(Value::as_str) != Some("inlay-result-aes-gcm-1")
            || !file.get("responseId").and_then(Value::as_str).is_some_and(|r| r.to_lowercase() == id.to_lowercase())
        {
            return Err(invalid());
        }
        let (Some(source), Some(sha)) = (source, sha) else { return Err(invalid()) };
        let bytes = files.read_verified(source, descriptor.and_then(Value::as_object), ct).await?;
        if bytes.len() < 28 {
            return Err(Fault::tool("INTEGRITY", "Incomplete encrypted Inlay result."));
        }
        let cipher = Aes256Gcm::new_from_slice(key).expect("32-byte key");
        let plaintext = cipher
            .decrypt(Nonce::from_slice(&bytes[..12]), &bytes[12..])
            .map_err(|_| Fault::tool("INTEGRITY", "The Inlay result file failed authentication."))?;
        let mut result = json::parse(&String::from_utf8_lossy(&plaintext)).map_err(|_| Fault::tool("INTEGRITY", "The decrypted Inlay result is not JSON."))?;
        let mut close = Object::new();
        close.insert("responseId", Value::str(id));
        let source_value = Value::Object(source.clone());
        close.insert("sourceId", Value::opt_str(json::text_of(json::at(Some(&source_value), "location")?, "id")?));
        close.insert("sha256", Value::str(sha));
        let never = CancellationToken::new();
        match Box::pin(self.invoke_inner("response.close", close, &never)).await {
            Ok(_) => {}
            Err(Fault::Tool(error)) => {
                // The result is verified; cleanup failure must not invite a second run of the operation.
                if let Value::Object(with_note) = &mut result {
                    with_note.insert("cleanupPending", Value::Bool(true));
                    with_note.insert("cleanupError", Value::str(redact::redact_remembered(&format!("{}: {}", error.code, error.message))));
                }
            }
            Err(other) => return Err(other),
        }
        Ok(result)
    }
}

impl InlayChannel for EpicorInlayChannel {
    fn invoke<'a>(&'a self, operation: &'a str, payload: Object, ct: &'a CancellationToken) -> BoxFuture<'a, Result<Value, Fault>> {
        Box::pin(self.invoke_inner(operation, payload, ct))
    }

    /// Recovers a result whose reply was lost, without rerunning the original operation.
    fn recover<'a>(&'a self, response_id: &'a str, ct: &'a CancellationToken) -> BoxFuture<'a, Result<Value, Fault>> {
        Box::pin(async move {
            let held = self.keys.lock().unwrap().get(&response_id.to_lowercase()).cloned();
            let Some((operation, key)) = held else {
                return Err(Fault::tool(
                    "NOT_RECOVERABLE",
                    "This server holds no key for that request. Keys live only in memory for the life of the server; the operation was not rerun.",
                ));
            };
            let mut payload = Object::new();
            payload.insert("responseId", Value::str(response_id));
            let inspected = self.invoke_inner("response.inspect", payload, ct).await?;
            let file = json::at(Some(&inspected), "file")?.and_then(Value::as_object).cloned();
            let (true, Some(file)) = (json::bool_of(Some(&inspected), "exists")? == Some(true), file) else {
                return Err(Fault::tool(
                    "NO_RESULT_FILE",
                    "Inlay holds no result file for that request. A small result was returned directly or never produced; the operation was not rerun.",
                ));
            };
            let result = self.finish(response_id, &key, &file, ct).await?;
            self.forget(response_id);
            // Job records are cleaned however they are read.
            Ok(if operation == "job.status" || operation == "jobs.list" { redact::redact_strings(&result) } else { result })
        })
    }
}

pub enum InlayReply {
    Result(Value),
    File(Object),
}

pub fn envelope_create(operation: &str, payload: Object, transfer_key: Option<&[u8; 32]>) -> (String, String, String) {
    let id = journal::guid_d();
    let generation = journal::guid_d();
    let mut message = Object::new();
    message.insert("id", Value::str(&id));
    message.insert("generation", Value::str(&generation));
    message.insert("operation", Value::str(operation));
    message.insert("payload", Value::Object(payload));
    if let Some(key) = transfer_key {
        message.insert("transferKey", Value::str(base64::engine::general_purpose::STANDARD.encode(key)));
    }
    let request = base64::engine::general_purpose::STANDARD.encode(Value::Object(message).to_text().as_bytes());
    (request, id, generation)
}

pub const INLAY_UNCERTAIN_NEXT: &str = "Do not repeat the change. Check inlay_jobs, inlay_job or inlay_catalog, or reconcile with the same identity.";

pub fn envelope_read(response: Option<&str>, id: &str, generation: &str) -> Result<InlayReply, Fault> {
    let response = response.filter(|r| !r.is_empty()).ok_or_else(|| Fault::tool("INLAY_RESPONSE", "Inlay returned no response."))?;
    let message = ferry::decode_base64(response)
        .and_then(|bytes| json::parse(&String::from_utf8_lossy(&bytes)).ok())
        .and_then(|v| if let Value::Object(o) = v { Some(o) } else { None })
        .ok_or_else(|| Fault::tool("INLAY_RESPONSE", "Inlay returned an unreadable response."))?;
    if message.get("id").and_then(Value::as_str) != Some(id) || message.get("generation").and_then(Value::as_str) != Some(generation) {
        return Err(Fault::tool("INLAY_RESPONSE", "Inlay's response identity differs from the request."));
    }
    if let Some(Value::Object(error)) = message.get("error") {
        let code = error.get("code").and_then(Value::as_str).unwrap_or("INLAY_REQUEST_FAILED");
        let text = error.get("message").and_then(Value::as_str).unwrap_or("Inlay request failed.");
        // Not a refusal when the server may have committed before it failed. Newer Inlay servers say so in
        // error.uncertain; older servers only in their wording.
        let uncertain = error.get("uncertain").and_then(Value::as_bool).unwrap_or_else(|| may_have_committed(code, text));
        if uncertain {
            return Err(Fault::Tool(ToolError::uncertain("Inlay", code, text, INLAY_UNCERTAIN_NEXT)));
        }
        return Err(Fault::Tool(ToolError::refused(code, text, false)));
    }
    match message.get("file") {
        Some(Value::Object(file)) => Ok(InlayReply::File(file.clone())),
        None | Some(Value::Null) => Ok(InlayReply::Result(message.get("result").cloned().unwrap_or(Value::Null))),
        Some(_) => Err(Fault::tool("INLAY_RESPONSE", "Inlay returned an invalid result-file receipt.")),
    }
}

/// Fallback for servers without error.uncertain: a code ending in _UNCERTAIN, readback failures after a store
/// ("outcome may be unknown", "readback"), and unexpected exceptions, which the server words as
/// "Inlay {stage} failed: …" or "Inlay request failed. Check dependency …".
pub fn may_have_committed(code: &str, message: &str) -> bool {
    let lower = message.to_lowercase();
    code.ends_with("_UNCERTAIN")
        || lower.contains("outcome may be unknown")
        || lower.contains("readback")
        || (code == "INLAY_REQUEST_FAILED" && (message.starts_with("Inlay request failed. Check dependency") || stage_failed(message)))
}

fn stage_failed(message: &str) -> bool {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| regex::Regex::new(r"^Inlay [\w .-]+ failed: ").unwrap()).is_match(message)
}

// ---- Jobs --------------------------------------------------------------------------------------

// Waiting 2 s after each reply keeps a watcher to a light, steady load (web/job-watcher.mjs DEFAULT_WATCHER_DELAY_MS).
// It is a cadence, not a deadline.
pub const POLL_DELAY: Duration = Duration::from_secs(2);
// Settle window for an open journal whose native task has already ended: the job's final journal write can become
// visible shortly after the task ends. 10 s is an operating default; it only delays a genuine review-needed report.
pub const SETTLE_WINDOW: Duration = Duration::from_secs(10);

pub struct JobOutcome {
    pub outcome: String,
    pub job: Value,
    pub steps: Vec<String>,
    pub notice: Option<String>,
}

async fn pause(ct: &CancellationToken) -> Result<(), Fault> {
    cancellable(async { tokio::time::sleep(POLL_DELAY).await; Ok(()) }, ct).await
}

pub fn is_transient(error: &Fault) -> bool {
    match error {
        Fault::Tool(e) if e.transient() => true,
        Fault::Tool(e) if e.code == "NETWORK_ERROR" => true,
        // Inlay reports an Epicor-side timeout of job.status as a refusal with this wording.
        Fault::Tool(e) if e.is_refused() => {
            // Only the failure itself counts, not a cleanup that failed after it.
            let lower = e.message.split(CLEANUP_PENDING).next().unwrap_or_default().to_lowercase();
            lower.contains("timed out") || lower.contains("could not complete")
        }
        _ => false,
    }
}

impl JobOutcome {
    /// The outcome as it may be shown or journaled. The job record, steps and notices carry the server's own text,
    /// which can echo a credential Epicor was sent.
    pub fn cleaned(&self) -> JobOutcome {
        JobOutcome {
            outcome: self.outcome.clone(),
            job: redact::redact_strings(&self.job),
            steps: self.steps.iter().map(|step| redact::redact_remembered(step)).collect(),
            notice: self.notice.as_deref().map(redact::redact_remembered),
        }
    }
}

/// Reads a queued server job until it finishes (web/job-watcher.mjs). Reading never changes the job. The outcome holds
/// the server's own values, for decisions; show and journal only cleaned().
pub async fn watch(channel: &dyn InlayChannel, job_id: &str, ct: &CancellationToken) -> Result<JobOutcome, Fault> {
    let mut steps: Vec<String> = Vec::new();
    let mut last = Value::Null;
    let mut settling_since: Option<tokio::time::Instant> = None;
    let paused = |last: Value, steps: Vec<String>, notice: String| JobOutcome { outcome: "observation-paused".into(), job: last, steps, notice: Some(notice) };
    loop {
        let job = match channel.invoke("job.status", json::obj([("jobId", Value::str(job_id))]).as_object().unwrap().clone(), ct).await {
            Ok(job) => job,
            Err(error) if is_transient(&error) => {
                pause(ct).await?;
                continue;
            }
            Err(Fault::Tool(error)) => {
                return Ok(paused(
                    last,
                    steps,
                    format!("Could not read the job ({}). It continues on the server; read it again with inlay_job before doing anything else.", error.message),
                ));
            }
            Err(other) => return Err(other),
        };
        let status = str_of(Some(&job), "status")?;
        if str_of(Some(&job), "id")?.as_deref() != Some(job_id)
            || !matches!(status.as_deref(), Some("queued" | "running" | "done" | "failed" | "interrupted"))
        {
            return Ok(paused(last, steps, "The job status response was not recognized; read it again with inlay_job.".into()));
        }
        last = job.clone();
        if let Some(step) = str_of(Some(&job), "step")?.or(status.clone())
            && steps.last() != Some(&step)
        {
            steps.push(step);
        }
        let outcome = job_outcome(&job)?;
        if outcome.as_deref() == Some("review-needed") && is_settling(&job)? {
            let since = *settling_since.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() < SETTLE_WINDOW {
                pause(ct).await?;
                continue;
            }
            return Ok(JobOutcome {
                outcome: "review-needed".into(),
                job,
                steps,
                notice: Some(format!(
                    "The server task ended, but the job record stayed open for {} s. The recorded operation needs inspection (Operations). Do not submit it again.",
                    SETTLE_WINDOW.as_secs()
                )),
            });
        }
        settling_since = None;
        match outcome.as_deref() {
            Some("done") => return Ok(JobOutcome { outcome: "done".into(), job, steps, notice: None }),
            Some("failed") => {
                let notice = str_of(Some(&job), "message")?.unwrap_or_else(|| "The server job failed; review its failed step and partial components.".into());
                return Ok(JobOutcome { outcome: "failed".into(), job, steps, notice: Some(notice) });
            }
            Some("review-needed") => {
                return Ok(JobOutcome {
                    outcome: "review-needed".into(),
                    job,
                    steps,
                    notice: Some("The recorded operation needs inspection (Operations). Do not submit it again.".into()),
                });
            }
            _ => {}
        }
        pause(ct).await?;
    }
}

pub fn job_outcome(job: &Value) -> Result<Option<String>, Fault> {
    Ok(match str_of(Some(job), "status")?.as_deref() {
        Some("done") => Some("done".into()),
        Some("failed") => Some("failed".into()),
        Some("interrupted") => Some("review-needed".into()),
        _ if truthy_at(Some(job), "recoveryAvailable")?
            || str_of(json::at(Some(job), "nativeExecution")?, "state")?.as_deref() == Some("inconsistent")
            || truthy_at(Some(job), "snapshotUncertain")? =>
        {
            Some("review-needed".into())
        }
        _ => None,
    })
}

/// True when the only reason for review is an open journal after a confirmed terminal native task, which can be the
/// journal's final write not yet visible. Interrupted, inconsistent and uncertain states stay immediate.
pub fn is_settling(job: &Value) -> Result<bool, Fault> {
    Ok(matches!(str_of(Some(job), "status")?.as_deref(), Some("queued" | "running"))
        && truthy_at(Some(job), "recoveryAvailable")?
        && str_of(json::at(Some(job), "nativeExecution")?, "state")?.as_deref() == Some("terminal")
        && !truthy_at(Some(job), "snapshotUncertain")?)
}

// ---- Activation verification -------------------------------------------------------------------

/// After an activation job, confirms the visible selection matches it (web/activation-observer.mjs).
pub async fn verify_activation(channel: &dyn InlayChannel, app_id: &str, expected: &Value, ct: &CancellationToken) -> Result<String, Fault> {
    loop {
        let observed = match read_selection(channel, app_id, expected, ct).await {
            Ok(observed) => observed,
            Err(error) if is_transient(&error) => {
                pause(ct).await?;
                continue;
            }
            Err(Fault::Tool(_)) => return Ok("observation-paused".into()),
            Err(other) => return Err(other),
        };
        let state = classify(expected, &observed)?;
        if state != "pending" {
            return Ok(state);
        }
        pause(ct).await?;
    }
}

async fn read_selection(channel: &dyn InlayChannel, app_id: &str, expected: &Value, ct: &CancellationToken) -> Result<Value, Fault> {
    let mut selected = channel.invoke("activation.selection", json::obj([("appId", Value::str(app_id))]).as_object().unwrap().clone(), ct).await?;
    let activation = json::at(Some(&selected), "activation")?.cloned();
    if matches!(selected, Value::Object(_))
        && str_of(activation.as_ref(), "id")? == str_of(Some(expected), "id")?
        && bool_of(Some(&selected), "enabled")? == Some(true)
        && !truthy_at(Some(&selected), "recoveryRequired")?
        && !truthy_at(Some(&selected), "backendMaintenance")?
        && str_of(activation.as_ref(), "kind")?.as_deref() != Some("resources")
    {
        let delivery = json::obj([
            ("mode", Value::str("if-missing")),
            ("cacheVersion", Value::int(1)),
            ("cachedSha256", Value::opt_str(str_of(Some(expected), "sha256")?.as_deref())),
        ]);
        let payload = json::obj([("appId", Value::str(app_id)), ("packageDelivery", delivery)]);
        let resolved = channel.invoke("resolve", payload.as_object().unwrap().clone(), ct).await?;
        let descriptor = json::at(Some(&resolved), "descriptor")?.cloned().unwrap_or(Value::Null);
        let activation = json::at(Some(&resolved), "activation")?.cloned().unwrap_or(Value::Null);
        if let Value::Object(selection) = &mut selected {
            selection.insert("resolved", json::obj([("descriptor", descriptor), ("activation", activation)]));
        }
    }
    Ok(selected)
}

pub fn classify(expected: &Value, observed: &Value) -> Result<String, Fault> {
    let (Some(id), Some(revision), Some(sha256)) = (str_of(Some(expected), "id")?, str_of(Some(expected), "revision")?, str_of(Some(expected), "sha256")?) else {
        return Ok("unsupported".into());
    };
    let activation = json::at(Some(observed), "activation")?;
    if contains(json::at(activation, "predecessors")?, &id) {
        return Ok("superseded".into());
    }
    if str_of(activation, "id")?.as_deref() != Some(id.as_str()) {
        return Ok("pending".into());
    }
    if truthy_at(Some(observed), "recoveryRequired")? || truthy_at(Some(observed), "backendMaintenance")? {
        return Ok("review-needed".into());
    }
    if bool_of(Some(observed), "enabled")? != Some(true)
        || str_of(Some(observed), "active")?.as_deref() != Some(revision.as_str())
        || str_of(activation, "revision")?.as_deref() != Some(revision.as_str())
        || str_of(activation, "sha256")?.as_deref() != Some(sha256.as_str())
    {
        return Ok("review-needed".into());
    }
    if str_of(Some(expected), "kind")?.as_deref() != Some("resources") {
        let resolved = json::at(Some(observed), "resolved")?;
        let resolved_activation = json::at(resolved, "activation")?;
        if contains(json::at(resolved_activation, "predecessors")?, &id) {
            return Ok("superseded".into());
        }
        if resolved.is_none() || str_of(resolved_activation, "id")?.as_deref() != Some(id.as_str()) {
            return Ok("pending".into());
        }
        let descriptor = json::at(resolved, "descriptor")?;
        if str_of(descriptor, "revision")?.as_deref() != Some(revision.as_str()) || str_of(descriptor, "sha256")?.as_deref() != Some(sha256.as_str()) {
            return Ok("review-needed".into());
        }
    }
    Ok(if json::deep_equals(json::at(Some(expected), "entries")?, json::at(activation, "entries")?) { "ready" } else { "review-needed" }.into())
}

// ---- Actions -----------------------------------------------------------------------------------

/// What a change is about, as the caller asked for it. removeData applies to the whole-app delete only;
/// menuPlacement applies to activate only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChangeTarget {
    pub app_id: Option<String>,
    pub revision: Option<String>,
    pub job_id: Option<String>,
    pub report_policy: Option<String>,
    pub entry_id: Option<String>,
    pub operation_id: Option<String>,
    pub settings: Option<Object>,
    pub remove_data: bool,
    pub menu_placement: Option<Object>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Action {
    pub name: &'static str,
    pub summary: &'static str,
    pub preview_operation: &'static str,
    pub apply_operation: &'static str,
    pub applies_as_job: bool,
    pub requires: &'static [&'static str],
}

pub const ACTIONS: [Action; 11] = [
    Action { name: "activate", summary: "Make a stored version the active one (and enable the app).", preview_operation: "activate.preview", apply_operation: "activate", applies_as_job: true, requires: &["appId", "revision"] },
    Action { name: "repair", summary: "Restore a version's missing components; the active version and enabled state are kept.", preview_operation: "repair.preview", apply_operation: "repair", applies_as_job: true, requires: &["appId", "revision"] },
    Action { name: "disable", summary: "Disable an app; stored versions are kept.", preview_operation: "disable.preview", apply_operation: "disable", applies_as_job: false, requires: &["appId"] },
    Action { name: "delete", summary: "Delete an app, every stored version and its exclusive components. Its saved data is kept unless removeData is set.", preview_operation: "delete.preview", apply_operation: "delete", applies_as_job: true, requires: &["appId"] },
    Action { name: "version.delete", summary: "Delete one stored version and its exclusive components.", preview_operation: "version.delete.preview", apply_operation: "version.delete", applies_as_job: true, requires: &["appId", "revision"] },
    Action { name: "job.recover", summary: "Close an interrupted job's journal without rerunning it.", preview_operation: "job.recovery.preview", apply_operation: "job.recover", applies_as_job: false, requires: &["jobId"] },
    Action { name: "backend.recover", summary: "Restore an app whose activation or repair stopped during backend maintenance.", preview_operation: "backend.recovery.preview", apply_operation: "backend.recover", applies_as_job: false, requires: &["jobId"] },
    Action { name: "entry.apply", summary: "Move an app's stable menu entry to the active version's declaration.", preview_operation: "entry.preview", apply_operation: "entry.apply", applies_as_job: false, requires: &["appId", "entryId", "operationId"] },
    Action { name: "entry.rollback", summary: "Restore a stable menu entry to its state before an entry operation.", preview_operation: "catalog", apply_operation: "entry.rollback", applies_as_job: false, requires: &["appId", "entryId", "operationId"] },
    Action { name: "entry.reconcile", summary: "Settle an interrupted stable-entry transition from the native menu's actual state.", preview_operation: "catalog", apply_operation: "entry.reconcile", applies_as_job: false, requires: &["appId"] },
    Action { name: "menu.apply", summary: "Change a stable menu entry's title, folder, order or visibility; the settings survive new versions.", preview_operation: "menu.preview", apply_operation: "menu.apply", applies_as_job: false, requires: &["appId", "entryId", "operationId", "settings"] },
];

fn s(value: &Option<String>) -> Value {
    Value::opt_str(value.as_deref())
}

/// A payload of the fields whose value is not null.
fn payload(fields: Vec<(&str, Value)>) -> Object {
    let mut payload = Object::new();
    for (name, value) in fields {
        if !value.is_null() {
            payload.insert(name, value);
        }
    }
    payload
}

fn opt_obj(value: &Option<Object>) -> Value {
    value.clone().map(Value::Object).unwrap_or(Value::Null)
}

fn plan_str(plan: &Value, name: &str) -> Result<Value, Fault> {
    Ok(Value::opt_str(str_of(Some(plan), name)?.as_deref()))
}

fn resource_impact(plan: &Value) -> Result<Vec<Value>, Fault> {
    Ok(match json::at(Some(plan), "resourceImpact")? {
        Some(Value::Array(items)) => items.iter().filter(|v| !v.is_null()).cloned().collect(),
        _ => Vec::new(),
    })
}

impl Action {
    pub fn missing_target(&self, target: &ChangeTarget) -> Option<&'static str> {
        self.requires.iter().copied().find(|name| {
            let value = match *name {
                "appId" => target.app_id.clone(),
                "revision" => target.revision.clone(),
                "jobId" => target.job_id.clone(),
                "entryId" => target.entry_id.clone(),
                "operationId" => target.operation_id.clone(),
                "settings" => target.settings.as_ref().map(|s| Value::Object(s.clone()).to_text()),
                _ => None,
            };
            value.is_none_or(|v| v.is_empty())
        })
    }

    pub fn preview_payload(&self, t: &ChangeTarget) -> Object {
        match self.name {
            "activate" => payload(vec![("appId", s(&t.app_id)), ("revision", s(&t.revision)), ("reportPolicy", s(&t.report_policy)), ("menuPlacement", opt_obj(&t.menu_placement))]),
            "repair" | "version.delete" => payload(vec![("appId", s(&t.app_id)), ("revision", s(&t.revision))]),
            "disable" => payload(vec![("appId", s(&t.app_id))]),
            "delete" => payload(vec![("appId", s(&t.app_id)), ("removeData", if t.remove_data { Value::Bool(true) } else { Value::Null })]),
            "job.recover" | "backend.recover" => payload(vec![("jobId", s(&t.job_id))]),
            "entry.apply" => payload(vec![("appId", s(&t.app_id)), ("entryId", s(&t.entry_id)), ("operationId", s(&t.operation_id))]),
            "menu.apply" => payload(vec![("appId", s(&t.app_id)), ("entryId", s(&t.entry_id)), ("operationId", s(&t.operation_id)), ("settings", opt_obj(&t.settings))]),
            _ => Object::new(),
        }
    }

    pub fn review_key(&self, plan: &Value) -> Result<Option<String>, Fault> {
        match self.name {
            "disable" => Ok(str_of(Some(plan), "planHash")?.or(str_of(Some(plan), "registryHash")?)),
            "backend.recover" => str_of(Some(plan), "jobHash"),
            "entry.apply" => str_of(json::at(Some(plan), "plan")?, "planHash"),
            "entry.rollback" | "entry.reconcile" => str_of(Some(plan), "hash"),
            _ => str_of(Some(plan), "planHash"),
        }
    }

    pub fn blocked(&self, plan: &Value, t: &ChangeTarget) -> Result<Option<String>, Fault> {
        Ok(match self.name {
            "activate" => {
                if bool_of(Some(plan), "canApply")? == Some(false) {
                    Some("Native inspection found conflicts; resolve them before activating.".into())
                } else if t.menu_placement.as_ref().is_some_and(|placement| {
                    !json::deep_equals(plan.get("menuPlacement"), Some(&Value::Object(placement.clone())))
                }) {
                    // Inlay echoes an accepted placement exactly; a server that predates menu placement ignores it.
                    Some("Inlay's plan does not confirm the requested menuPlacement (an Inlay server without menu placement ignores it), so the items would not go where asked.".into())
                } else {
                    None
                }
            }
            "repair" => (bool_of(Some(plan), "canApply")? == Some(false)).then(|| "Native inspection found conflicts; repair cannot run until they are resolved.".into()),
            "job.recover" => (!truthy_at(Some(plan), "canReconcile")?).then(|| "This interrupted job cannot be closed from Inlay; review it in Operations.".into()),
            "backend.recover" => (!truthy_at(Some(plan), "canRestore")?)
                .then(|| "Backend recovery needs unchanged ownership and confirmed terminal native execution; inspect the job first.".into()),
            _ => None,
        })
    }

    pub fn confirm_text(&self, plan: &Value, t: &ChangeTarget) -> Result<Option<String>, Fault> {
        Ok(match self.name {
            "activate" => if activation_needs_review(plan)? { t.app_id.clone() } else { None },
            "disable" => {
                let mut optional = false;
                for r in resource_impact(plan)? {
                    if str_of(Some(&r), "effect")?.as_deref() == Some("optional-feature") {
                        optional = true;
                        break;
                    }
                }
                if optional { t.app_id.clone() } else { None }
            }
            "delete" => {
                if t.remove_data {
                    Some(format!("{} and its data", t.app_id.clone().unwrap_or_default()))
                } else {
                    t.app_id.clone()
                }
            }
            "job.recover" | "backend.recover" => t.job_id.clone(),
            "menu.apply" => None,
            _ => t.app_id.clone(),
        })
    }

    pub fn apply_payload(&self, plan: &Value, t: &ChangeTarget, confirm: Option<&str>) -> Result<Object, Fault> {
        let c = Value::opt_str(confirm);
        Ok(match self.name {
            // The placement is sent again with the reviewed planHash: Inlay binds it into the hash and checks it again in the job.
            "activate" => payload(vec![
                ("appId", s(&t.app_id)),
                ("revision", s(&t.revision)),
                ("expectedHash", plan_str(plan, "registryHash")?),
                ("planHash", plan_str(plan, "planHash")?),
                ("reportPolicy", plan_str(plan, "reportPolicy")?),
                ("menuPlacement", opt_obj(&t.menu_placement)),
                ("confirm", c),
            ]),
            "repair" => payload(vec![
                ("appId", s(&t.app_id)),
                ("revision", s(&t.revision)),
                ("expectedHash", plan_str(plan, "registryHash")?),
                ("planHash", plan_str(plan, "planHash")?),
                ("confirm", c),
            ]),
            "disable" => {
                if confirm.is_none() {
                    payload(vec![("appId", s(&t.app_id)), ("expectedHash", plan_str(plan, "registryHash")?)])
                } else {
                    payload(vec![
                        ("appId", s(&t.app_id)),
                        ("expectedHash", plan_str(plan, "registryHash")?),
                        ("planHash", plan_str(plan, "planHash")?),
                        ("confirm", c),
                    ])
                }
            }
            "delete" => payload(vec![
                ("appId", s(&t.app_id)),
                ("removeData", if t.remove_data { Value::Bool(true) } else { Value::Null }),
                ("confirm", c),
                ("expectedHash", plan_str(plan, "registryHash")?),
                ("planHash", plan_str(plan, "planHash")?),
            ]),
            "version.delete" => payload(vec![
                ("appId", s(&t.app_id)),
                ("revision", s(&t.revision)),
                ("confirm", c),
                ("expectedHash", plan_str(plan, "registryHash")?),
                ("planHash", plan_str(plan, "planHash")?),
            ]),
            "job.recover" => payload(vec![("jobId", s(&t.job_id)), ("confirm", c), ("planHash", plan_str(plan, "planHash")?)]),
            "backend.recover" => payload(vec![("jobId", s(&t.job_id)), ("jobHash", plan_str(plan, "jobHash")?), ("expectedHash", plan_str(plan, "registryHash")?)]),
            "entry.apply" => payload(vec![
                ("appId", s(&t.app_id)),
                ("entryId", s(&t.entry_id)),
                ("operationId", s(&t.operation_id)),
                ("expectedHash", plan_str(plan, "hash")?),
                ("planHash", Value::opt_str(str_of(json::at(Some(plan), "plan")?, "planHash")?.as_deref())),
            ]),
            "entry.rollback" => payload(vec![
                ("appId", s(&t.app_id)),
                ("entryId", s(&t.entry_id)),
                ("operationId", s(&t.operation_id)),
                ("expectedHash", plan_str(plan, "hash")?),
            ]),
            "entry.reconcile" => payload(vec![("appId", s(&t.app_id))]),
            "menu.apply" => payload(vec![
                ("appId", s(&t.app_id)),
                ("entryId", s(&t.entry_id)),
                ("operationId", s(&t.operation_id)),
                ("settings", opt_obj(&t.settings)),
                ("expectedHash", plan_str(plan, "expectedHash")?),
                ("planHash", plan_str(plan, "planHash")?),
            ]),
            _ => Object::new(),
        })
    }
}

/// The page asks for the typed app ID whenever an activation has effects to review, and for every rollback to an
/// older stored version (the plan's "rollback" flag; Inlay servers that predate it do not send the field).
pub fn activation_needs_review(plan: &Value) -> Result<bool, Fault> {
    if bool_of(Some(plan), "rollback")? == Some(true) || bool_of(Some(plan), "canApply")? == Some(false) || !resource_impact(plan)?.is_empty() {
        return Ok(true);
    }
    if let Some(Value::Array(groups)) = json::at(Some(plan), "components")? {
        for group in groups {
            if matches!(json::at(Some(group), "bindings")?, Some(Value::Array(b)) if !b.is_empty()) {
                return Ok(true);
            }
        }
    }
    for name in ["schedules", "previousSchedules", "bpm", "previousBpm", "menus", "previousMenus"] {
        if matches!(json::at(Some(plan), name)?, Some(Value::Array(list)) if !list.is_empty()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn action(name: &str) -> Result<Action, Fault> {
    ACTIONS.iter().copied().find(|a| a.name == name).ok_or_else(|| {
        let names: Vec<&str> = ACTIONS.iter().map(|a| a.name).collect();
        Fault::tool("INVALID_REQUEST", format!("Unknown action {name}. Use one of: {}.", names.join(", ")))
    })
}

// ---- The manager -------------------------------------------------------------------------------

// Inline packages up to 8 MiB, Inlay's direct package limit (Inlay src/transport-policy.mjs MAX_DIRECT_PACKAGE_BYTES).
// Larger packages are uploaded to Ferry FileStore and installed from there (src/ferry-packages.mjs).
pub const INLINE_PACKAGE_BYTES: i64 = 8 * 1024 * 1024;
pub const PACKAGE_PLUGIN: &str = "FerryStorage/FerryPlugin_FileStore";
/// Default jobs per page when the caller gives none. Without pageSize Inlay returns its whole history with every
/// job's activity log, which grows too large for an agent's tool result. This is a default, not a limit.
pub const DEFAULT_JOBS_PAGE_SIZE: i64 = 10;
const SUBMIT_HINT: &str = "Check inlay_jobs or inlay_catalog before trying again.";

struct ReviewedPlan {
    action: Action,
    target: ChangeTarget,
    plan: Value,
}

pub struct InlayManager {
    pub channel: Arc<dyn InlayChannel>,
    pub journal: Arc<Journal>,
    pub gate: ChangeGate,
    pub ferry: Option<Arc<FerryService>>,
    reviewed: Mutex<HashMap<String, ReviewedPlan>>,
}

fn obj1(name: &str, value: Value) -> Object {
    let mut o = Object::new();
    o.insert(name, value);
    o
}

/// The .NET "N0" format: digits grouped by thousands with commas.
fn grouped(value: i64) -> String {
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if value < 0 { format!("-{out}") } else { out }
}

impl InlayManager {
    pub fn new(channel: Arc<dyn InlayChannel>, journal: Arc<Journal>, gate: ChangeGate, ferry: Option<Arc<FerryService>>) -> Self {
        InlayManager { channel, journal, gate, ferry, reviewed: Mutex::new(HashMap::new()) }
    }

    pub async fn catalog(&self, ct: &CancellationToken) -> Result<Value, Fault> {
        self.channel.invoke("catalog", Object::new(), ct).await
    }

    pub async fn inspect(&self, app_id: &str, revision: &str, ct: &CancellationToken) -> Result<Value, Fault> {
        let mut payload = obj1("appId", Value::str(app_id));
        payload.insert("revision", Value::str(revision));
        self.channel.invoke("inspect", payload, ct).await
    }

    /// A job record carries the server's own step and failure text, which can echo a credential Epicor was sent.
    pub async fn job(&self, job_id: &str, ct: &CancellationToken) -> Result<Value, Fault> {
        Ok(redact::redact_strings(&self.channel.invoke("job.status", obj1("jobId", Value::str(job_id)), ct).await?))
    }

    pub async fn data_read(&self, app_id: &str, ct: &CancellationToken) -> Result<Value, Fault> {
        self.channel.invoke("data.read", obj1("appId", Value::str(app_id)), ct).await
    }

    pub async fn data_inspect(&self, app_id: &str, ct: &CancellationToken) -> Result<Value, Fault> {
        self.channel.invoke("data.inspect", obj1("appId", Value::str(app_id)), ct).await
    }

    pub async fn recover(&self, response_id: &str, ct: &CancellationToken) -> Result<Value, Fault> {
        self.channel.recover(response_id, ct).await
    }

    pub async fn jobs(&self, page_size: Option<i64>, before: Option<&str>, ct: &CancellationToken) -> Result<Value, Fault> {
        let mut payload = obj1("pageSize", Value::int(page_size.unwrap_or(DEFAULT_JOBS_PAGE_SIZE)));
        if let Some(before) = before {
            payload.insert("before", Value::str(before));
        }
        Ok(redact::redact_strings(&self.channel.invoke("jobs.list", payload, ct).await?))
    }

    /// Uploads, verifies and stores a package version. It stays staged until activated.
    pub async fn install(&self, zip_path: &str, access_menu: Option<&str>, ct: &CancellationToken) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        let full = crate::transfers::full_path(zip_path)?;
        if !full.is_file() {
            return Err(Fault::tool("NOT_FOUND", format!("Package {zip_path} does not exist.")));
        }
        let length = std::fs::metadata(&full).map_err(|e| Fault::io(&e))?.len() as i64;
        if length == 0 {
            return Err(Fault::tool("INVALID_PACKAGE", "The package is empty."));
        }
        if length > INLINE_PACKAGE_BYTES {
            return self.install_from_ferry(&full, length, access_menu, ct).await;
        }
        let bytes = std::fs::read(&full).map_err(|e| Fault::io(&e))?;
        // Inlay saves its registry only when expectedHash equals the current catalog hash (stale-page check).
        let catalog = self.channel.invoke("catalog", Object::new(), ct).await?;
        let mut payload = Object::new();
        payload.insert("bytes", Value::str(base64::engine::general_purpose::STANDARD.encode(&bytes)));
        payload.insert("expectedHash", Value::opt_str(str_of(Some(&catalog), "hash")?.as_deref()));
        if let Some(menu) = access_menu.filter(|m| !m.is_empty()) {
            payload.insert("accessMenu", Value::str(menu));
        }
        let mut entry = Object::new();
        entry.insert("action", Value::str("install"));
        entry.insert("package", Value::str(full.to_string_lossy()));
        entry.insert("byteLength", Value::int(length));
        entry.insert("sha256", Value::str(journal::hex(&Sha256::digest(&bytes))));
        entry.insert("accessMenu", Value::opt_str(access_menu));
        entry.insert("phase", Value::str("submitting"));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let (result, note) = self.submit_with_result(&mut entry, "install", payload, ct).await?;
        let next = if str_of(Some(&result), "status")?.as_deref() == Some("unchanged") {
            "An identical version is already stored."
        } else {
            "Stored and staged. Preview and apply \"activate\" to enable it."
        };
        let mut reply = Object::new();
        reply.insert("outcome", Value::str("done"));
        reply.insert("result", result.clone());
        reply.insert("next", Value::str(next));
        journal::add_note(&mut reply, &note);
        with_manifest_warnings(reply, &result)
    }

    /// A change whose response is lost has an unknown outcome: journal it and say so, never retry it. The product's
    /// result goes into the entry before the "submitted" record.
    async fn submit_with_result(&self, entry: &mut Object, operation: &str, payload: Object, ct: &CancellationToken) -> Result<(Value, String), Fault> {
        let send = async { self.channel.invoke(operation, payload, ct).await };
        journal::submit_with(&self.journal, entry, send, |entry, result| entry.insert("result", result.clone()), SUBMIT_HINT).await
    }

    async fn install_from_ferry(&self, full: &std::path::Path, length: i64, access_menu: Option<&str>, ct: &CancellationToken) -> Result<Object, Fault> {
        let Some(ferry) = &self.ferry else {
            return Err(Fault::tool(
                "ROUTE_UNAVAILABLE",
                format!("The package is {} bytes and needs a Ferry upload, which is not available here.", grouped(length)),
            ));
        };
        let request_id = journal::guid_d();
        let name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // The page's naming (uploadPackageBlob): a retry or reinstall of the same file never meets an earlier upload's name.
        let location = obj1("fileName", Value::str(format!("{request_id}-{name}")));
        let full_text = full.to_string_lossy().into_owned();
        let receipt = ferry.upload_holding_gate(PACKAGE_PLUGIN, &location, &full_text, &request_id, ct).await?;
        let receipt_value = Value::Object(receipt.clone());
        let destination = json::at(Some(&receipt_value), "destination")?.cloned();
        let file_store_id = json::text_of(json::at(destination.as_ref(), "location")?, "id")?.filter(|id| !id.is_empty()).map(str::to_string);
        let Some(file_store_id) = file_store_id else {
            return Err(Fault::tool("INTEGRITY", "Ferry did not return a FileStore ID for the package."));
        };
        let kept = format!("The uploaded package stays in FileStore as {file_store_id} (Ferry request {request_id}) for recovery.");
        let catalog = self.channel.invoke("catalog", Object::new(), ct).await?;
        let destination = destination.unwrap_or(Value::Null);
        let sha = receipt.get("sha256").cloned().unwrap_or(Value::Null);
        let mut payload = Object::new();
        payload.insert("source", destination.clone());
        payload.insert("sha256", sha.clone());
        payload.insert("byteLength", Value::int(length));
        payload.insert("expectedHash", Value::opt_str(str_of(Some(&catalog), "hash")?.as_deref()));
        if let Some(menu) = access_menu.filter(|m| !m.is_empty()) {
            payload.insert("accessMenu", Value::str(menu));
        }
        let mut entry = Object::new();
        entry.insert("action", Value::str("install"));
        entry.insert("package", Value::str(&full_text));
        entry.insert("byteLength", Value::int(length));
        entry.insert("sha256", sha.clone());
        entry.insert("ferryRequestId", Value::str(&request_id));
        entry.insert("source", destination.clone());
        entry.insert("accessMenu", Value::opt_str(access_menu));
        entry.insert("phase", Value::str("submitting"));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let (queued, note) = match self.submit_with_result(&mut entry, "install", payload, ct).await {
            Ok(queued) => queued,
            Err(Fault::Tool(error)) => return Err(Fault::tool(&error.code, format!("{} {kept}", error.message))),
            Err(other) => return Err(other),
        };
        let Some(job_id) = str_of(Some(&queued), "jobId")? else {
            let mut reply = Object::new();
            reply.insert("outcome", Value::str("done"));
            reply.insert("result", queued);
            reply.insert("ferry", Value::Object(receipt));
            journal::add_note(&mut reply, &note);
            return Ok(reply);
        };
        let observed = watch(self.channel.as_ref(), &job_id, ct).await?;
        let outcome = observed.cleaned();
        entry.insert("phase", Value::str(&outcome.outcome));
        entry.insert("job", outcome.job.clone());
        // This record repeats everything in the "submitted" one, so only its own failure matters.
        let note = journal::try_record(&self.journal, &mut entry);
        let result = json::at(Some(&outcome.job), "result")?.cloned().unwrap_or(Value::Null);
        let unchanged = str_of(json::at(Some(&observed.job), "result")?, "status")?.as_deref() == Some("unchanged");
        let mut cleanup = None;
        if outcome.outcome == "done" && unchanged {
            cleanup = self.delete_unused_upload(&receipt, &job_id, length, ct).await?;
        }
        let mut reply = Object::new();
        reply.insert("outcome", Value::str(&outcome.outcome));
        reply.insert("jobId", Value::str(&job_id));
        reply.insert("steps", Value::Array(outcome.steps.iter().map(Value::str).collect()));
        reply.insert("result", result.clone());
        reply.insert(
            "notice",
            if outcome.outcome == "done" {
                Value::opt_str(cleanup.as_deref().map(redact::redact_remembered).as_deref())
            } else {
                Value::str(redact::redact_remembered(format!("{} {kept}", observed.notice.as_deref().unwrap_or_default()).trim()))
            },
        );
        reply.insert("ferry", Value::Object(receipt));
        reply.insert(
            "next",
            if outcome.outcome != "done" {
                Value::Null
            } else if unchanged {
                Value::str("An identical version is already stored.")
            } else {
                Value::str("Stored and staged. Preview and apply \"activate\" to enable it.")
            },
        );
        journal::add_note(&mut reply, &note);
        with_manifest_warnings(reply, &result)
    }

    // An "unchanged" install never adopts its upload. Delete it only when Inlay says nothing else uses it.
    async fn delete_unused_upload(&self, receipt: &Object, job_id: &str, length: i64, ct: &CancellationToken) -> Result<Option<String>, Fault> {
        let receipt_value = Value::Object(receipt.clone());
        let destination = json::at(Some(&receipt_value), "destination")?.cloned();
        let id = json::text_of(json::at(destination.as_ref(), "location")?, "id")?.unwrap_or("").to_string();
        let attempt = async {
            let mut payload = Object::new();
            payload.insert("source", destination.clone().unwrap_or(Value::Null));
            payload.insert("sha256", receipt.get("sha256").cloned().unwrap_or(Value::Null));
            payload.insert("byteLength", Value::int(length));
            payload.insert("completedJobId", Value::str(job_id));
            let inspected = self.channel.invoke("package.source.inspect", payload, ct).await?;
            if bool_of(Some(&inspected), "canDelete")? != Some(true) {
                return Ok(format!("The unused upload {id} was kept: Inlay reports it may still be needed."));
            }
            let ferry = self.ferry.as_ref().expect("the large route has Ferry");
            Ok(match ferry.delete_owned_upload_holding_gate(receipt, &ferry::scratch_folder(), ct).await? {
                None => format!("The unused upload {id} was verified and deleted."),
                Some(reason) => format!("The unused upload {id} was kept: {reason}"),
            })
        };
        match attempt.await {
            Ok(text) => Ok(Some(text)),
            Err(Fault::Tool(error)) => Ok(Some(format!("The unused upload {id} was kept: cleanup failed ({}: {}).", error.code, error.message))),
            Err(other) => Err(other),
        }
    }

    /// Read-only: returns the plan to review and exactly what applying it requires.
    pub async fn preview(&self, action_name: &str, mut target: ChangeTarget, ct: &CancellationToken) -> Result<Object, Fault> {
        let action = action(action_name)?;
        if let Some(missing) = action.missing_target(&target) {
            return Err(Fault::tool("INVALID_REQUEST", format!("{} needs {missing}.", action.name)));
        }
        if target.remove_data && action.name != "delete" {
            return Err(Fault::tool("INVALID_REQUEST", "removeData applies only to the whole-app delete. Nothing was changed."));
        }
        // An empty placement asks for nothing; Inlay neither applies nor echoes it, so it is not sent.
        target.menu_placement = target.menu_placement.filter(|p| !p.is_empty());
        if target.menu_placement.is_some() && action.name != "activate" {
            return Err(Fault::tool("INVALID_REQUEST", "menuPlacement applies only to activate. Nothing was changed."));
        }
        let plan = self.channel.invoke(action.preview_operation, action.preview_payload(&target), ct).await?;
        if plan.is_null() {
            return Err(Fault::tool("INLAY_RESPONSE", "Inlay returned an empty plan."));
        }
        let plan_hash = review_handle(&action, &target, action.review_key(&plan)?.as_deref());
        let blocked = action.blocked(&plan, &target)?;
        let confirm = action.confirm_text(&plan, &target)?;
        if let (Some(hash), None) = (&plan_hash, &blocked) {
            self.reviewed.lock().unwrap().insert(hash.clone(), ReviewedPlan { action, target: target.clone(), plan: plan.clone() });
        }
        let next = if let Some(blocked) = &blocked {
            format!("{blocked} Nothing was changed.")
        } else if plan_hash.is_none() {
            "Inlay returned no review hash, so this plan cannot be applied.".to_string()
        } else {
            format!(
                "Review the plan, then call inlay_apply with this planHash{}.",
                confirm.as_ref().map(|c| format!(" and confirm \"{c}\"")).unwrap_or_default()
            )
        };
        let mut result = Object::new();
        result.insert("action", Value::str(action.name));
        result.insert("summary", Value::str(action.summary));
        result.insert("plan", plan);
        result.insert("planHash", Value::opt_str(plan_hash.as_deref()));
        result.insert("canApply", Value::Bool(blocked.is_none() && plan_hash.is_some()));
        result.insert("blocked", Value::opt_str(blocked.as_deref()));
        result.insert("confirmRequired", Value::Bool(confirm.is_some()));
        result.insert("confirmText", Value::opt_str(confirm.as_deref()));
        result.insert("next", Value::str(next));
        Ok(result)
    }

    /// Applies exactly a plan returned by preview. Inlay's server re-checks the plan before running it.
    pub async fn apply(&self, action_name: &str, plan_hash: &str, confirm: Option<&str>, ct: &CancellationToken) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        let action = action(action_name)?;
        let (target, plan) = {
            let reviewed = self.reviewed.lock().unwrap();
            match reviewed.get(plan_hash) {
                Some(review) if review.action == action => (review.target.clone(), review.plan.clone()),
                _ => {
                    return Err(Fault::tool(
                        "NOT_REVIEWED",
                        format!("No reviewed {} plan with that planHash in this session. Call inlay_preview first.", action.name),
                    ));
                }
            }
        };
        let required = action.confirm_text(&plan, &target)?;
        if let Some(required) = &required
            && confirm != Some(required.as_str())
        {
            return Err(Fault::tool(
                "CONFIRMATION_REQUIRED",
                format!("This change needs confirm \"{required}\", typed exactly, after reviewing the plan. Nothing was changed."),
            ));
        }
        self.reviewed.lock().unwrap().remove(plan_hash);

        let mut entry = Object::new();
        entry.insert("action", Value::str(action.name));
        entry.insert("target", Value::Object(target_json(&target)));
        entry.insert("planHash", Value::str(plan_hash));
        entry.insert("phase", Value::str("submitting"));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        // A confirmation the caller typed is sent even when this client's review did not ask for one: Inlay's server is
        // the authority, and a server newer than this client may require it (for example for a rollback).
        let sent = required.clone().or_else(|| confirm.filter(|c| !c.is_empty()).map(str::to_string));
        let payload = action.apply_payload(&plan, &target, sent.as_deref())?;
        let (submitted, note) = self.submit_with_result(&mut entry, action.apply_operation, payload, ct).await?;
        let job_id = if action.applies_as_job { str_of(Some(&submitted), "jobId")? } else { None };
        let Some(job_id) = job_id else {
            let mut result = Object::new();
            result.insert("action", Value::str(action.name));
            result.insert("outcome", Value::str("done"));
            result.insert("result", submitted);
            journal::add_note(&mut result, &note);
            return Ok(result);
        };

        let observed = watch(self.channel.as_ref(), &job_id, ct).await?;
        let outcome = observed.cleaned();
        entry.insert("phase", Value::str(&outcome.outcome));
        entry.insert("job", outcome.job.clone());
        // The job has finished: a journal failure or a late cancellation must not turn its outcome into an error.
        let mut journal_note = journal::try_record(&self.journal, &mut entry);
        let mut report = Object::new();
        report.insert("action", Value::str(action.name));
        report.insert("outcome", Value::str(&outcome.outcome));
        report.insert("jobId", Value::str(&job_id));
        report.insert("steps", Value::Array(outcome.steps.iter().map(Value::str).collect()));
        report.insert("result", json::at(Some(&outcome.job), "result")?.cloned().unwrap_or(Value::Null));
        report.insert("notice", Value::opt_str(outcome.notice.as_deref()));
        if outcome.outcome == "done" && action.name == "activate" {
            // Compared with the server's own values, so masking cannot make a finished activation look pending.
            let activation = json::at(json::at(Some(&observed.job), "result")?, "activation")?.filter(|v| !v.is_null()).cloned();
            let state = match activation {
                None => "unsupported".to_string(),
                Some(activation) => verify_activation(self.channel.as_ref(), target.app_id.as_deref().unwrap_or_default(), &activation, ct).await?,
            };
            report.insert("verification", Value::str(&state));
            entry.insert("verification", Value::str(&state));
            // Each record repeats the earlier ones, so the last one decides.
            journal_note = journal::try_record(&self.journal, &mut entry);
        }
        journal::add_note(&mut report, &journal_note);
        Ok(report)
    }

    pub async fn data_update(&self, app_id: &str, expected_hash: &str, settings: &Object, ct: &CancellationToken) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        let mut entry = Object::new();
        entry.insert("action", Value::str("data.update"));
        entry.insert("target", Value::Object(obj1("appId", Value::str(app_id))));
        entry.insert("phase", Value::str("submitting"));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let mut change = Object::new();
        change.insert("expectedHash", Value::str(expected_hash));
        change.insert("settings", Value::Object(settings.clone()));
        let mut payload = obj1("appId", Value::str(app_id));
        payload.insert("change", Value::Object(change));
        let (result, note) = self.submit_with_result(&mut entry, "data.update", payload, ct).await?;
        let mut reply = Object::new();
        reply.insert("outcome", Value::str("done"));
        reply.insert("result", result);
        journal::add_note(&mut reply, &note);
        Ok(reply)
    }

    pub async fn data_reconcile(&self, app_id: &str, plan_hash: &str, confirm: &str, settings: &Object, collections: &Object, ct: &CancellationToken) -> Result<Object, Fault> {
        let _held = hold(&self.gate, ct).await?;
        if confirm != app_id {
            return Err(Fault::tool(
                "CONFIRMATION_REQUIRED",
                format!("Reconciling saved data needs confirm \"{app_id}\", typed exactly. Nothing was changed."),
            ));
        }
        let mut entry = Object::new();
        entry.insert("action", Value::str("data.reconcile"));
        entry.insert("target", Value::Object(obj1("appId", Value::str(app_id))));
        entry.insert("planHash", Value::str(plan_hash));
        entry.insert("phase", Value::str("submitting"));
        self.journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
        let mut change = Object::new();
        change.insert("planHash", Value::str(plan_hash));
        change.insert("confirm", Value::str(confirm));
        change.insert("settings", Value::Object(settings.clone()));
        change.insert("collections", Value::Object(collections.clone()));
        let mut payload = obj1("appId", Value::str(app_id));
        payload.insert("change", Value::Object(change));
        let (result, note) = self.submit_with_result(&mut entry, "data.reconcile", payload, ct).await?;
        let mut reply = Object::new();
        reply.insert("outcome", Value::str("done"));
        reply.insert("result", result);
        journal::add_note(&mut reply, &note);
        Ok(reply)
    }
}

// Inlay ignores manifest fields it does not know in its extensible sections and lists them in the install result.
// They are lifted to the top of the reply, so the agent sees which fields this Inlay ignored.
fn with_manifest_warnings(mut reply: Object, result: &Value) -> Result<Object, Fault> {
    let Some(Value::Array(warnings)) = json::at(Some(result), "manifestWarnings")? else { return Ok(reply) };
    if warnings.is_empty() {
        return Ok(reply);
    }
    let warnings = warnings.clone();
    let mut fields = Vec::new();
    for warning in &warnings {
        if let Some(field) = str_of(Some(warning), "field")?.filter(|f| !f.is_empty()) {
            fields.push(field);
        }
    }
    reply.insert("manifestWarnings", Value::Array(warnings));
    let next = reply.get("next").and_then(Value::as_str).unwrap_or("").to_string();
    let text = format!(
        "{next} This Inlay ignored manifest fields it does not know ({}); a newer Inlay may use them. See manifestWarnings.",
        fields.join(", ")
    );
    reply.insert("next", Value::str(text.trim()));
    Ok(reply)
}

// The handle a caller sends back to apply a reviewed plan. Some server keys are not bound to the target (entry.rollback
// and entry.reconcile review against the catalog hash, shared by every entry), so the handle binds the action, the
// exact target and the server key together.
fn review_handle(action: &Action, target: &ChangeTarget, server_key: Option<&str>) -> Option<String> {
    let server_key = server_key?;
    let parts = [
        action.name.to_string(),
        target.app_id.clone().unwrap_or_default(),
        target.revision.clone().unwrap_or_default(),
        target.job_id.clone().unwrap_or_default(),
        target.report_policy.clone().unwrap_or_default(),
        target.entry_id.clone().unwrap_or_default(),
        target.operation_id.clone().unwrap_or_default(),
        target.settings.as_ref().map(|s| Value::Object(s.clone()).to_text()).unwrap_or_default(),
        if target.remove_data { "removeData".to_string() } else { String::new() },
        target.menu_placement.as_ref().map(|p| Value::Object(p.clone()).to_text()).unwrap_or_default(),
        server_key.to_string(),
    ];
    Some(journal::hex(&Sha256::digest(parts.join("\n").as_bytes())))
}

fn target_json(t: &ChangeTarget) -> Object {
    let mut o = Object::new();
    o.insert("appId", s(&t.app_id));
    o.insert("revision", s(&t.revision));
    o.insert("jobId", s(&t.job_id));
    o.insert("reportPolicy", s(&t.report_policy));
    o.insert("entryId", s(&t.entry_id));
    o.insert("operationId", s(&t.operation_id));
    o.insert("settings", opt_obj(&t.settings));
    o.insert("removeData", if t.remove_data { Value::Bool(true) } else { Value::Null });
    o.insert("menuPlacement", opt_obj(&t.menu_placement));
    o
}

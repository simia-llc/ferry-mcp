//! The local change journal and the rule that a change is never retried.
//!
//! Every change request and its outcome is written to {state}/journal/{environment}/{id}.json, so an unclear
//! outcome can be reconciled, never replayed. The file format is the C# server's: the entry as indented JSON
//! written with the default encoder, with "id" and "recordedAtUtc" added.

use crate::error::{Fault, Kind, ToolError};
use crate::json::{Encoder, Object, Value};
use crate::redact;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ---- Time and identifiers ------------------------------------------------------------------------

/// Seconds since the Unix epoch and the 100 ns ticks within that second, as .NET keeps time.
pub fn now() -> (i64, u32) {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (elapsed.as_secs() as i64, elapsed.subsec_nanos() / 100)
}

/// Days since the epoch to (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

fn parts(seconds: i64) -> (i64, u32, u32, i64, i64, i64) {
    let (year, month, day) = civil(seconds.div_euclid(86_400));
    let rem = seconds.rem_euclid(86_400);
    (year, month, day, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// DateTimeOffset.UtcNow.ToString("O"): 2026-11-08T17:04:18.7576802+00:00.
pub fn round_trip((seconds, ticks): (i64, u32)) -> String {
    let (y, mo, d, h, mi, s) = parts(seconds);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ticks:07}+00:00")
}

/// yyyyMMdd'T'HHmmss'Z'.
pub fn compact_stamp(seconds: i64) -> String {
    let (y, mo, d, h, mi, s) = parts(seconds);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Guid.NewGuid(): a random version 4 GUID, as its 16 bytes in display order.
pub fn new_guid() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system random source is available");
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    bytes
}

/// The "N" format: 32 lower-case hex digits.
pub fn guid_n() -> String {
    hex(&new_guid())
}

/// The "D" format: 8-4-4-4-12 lower-case hex digits.
pub fn guid_d() -> String {
    let n = guid_n();
    format!("{}-{}-{}-{}-{}", &n[..8], &n[8..12], &n[12..16], &n[16..20], &n[20..])
}

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ---- Journal -------------------------------------------------------------------------------------

pub struct Journal {
    pub directory: PathBuf,
}

impl Journal {
    /// FileChangeJournal.RecordAsync. The entry gains an id (when it has none) and the time it was recorded.
    pub fn record(&self, entry: &mut Object) -> Result<(), std::io::Error> {
        std::fs::create_dir_all(&self.directory)?;
        let time = now();
        if entry.get("id").is_none_or(Value::is_null) {
            let id: String = format!("{}-{}", compact_stamp(time.0), guid_n()).chars().take(28).collect();
            entry.insert("id", Value::str(id));
        }
        entry.insert("recordedAtUtc", Value::str(round_trip(time)));
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        let path = self.directory.join(format!("{id}.json"));
        // Errors and server job records can echo a credential Epicor was sent; the journal is a file on disk.
        let clean = redact::redact_strings(&Value::Object(entry.clone()));
        replace_file(&path, clean.to_indented(Encoder::Default).as_bytes())
    }
}

/// Writes beside the file, flushes to disk and renames over it, so a crash leaves the old record or the new one, never a
/// part. When only the rename fails (another program holds the record open), the new record stays in the .tmp file.
fn replace_file(path: &Path, content: &[u8]) -> Result<(), std::io::Error> {
    let temporary = path.with_extension("json.tmp");
    let written = std::fs::File::create(&temporary).and_then(|mut file| file.write_all(content).and_then(|_| file.sync_all()));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    std::fs::rename(&temporary, path)
}

/// Records an entry without letting a journal failure hide the change's own outcome.
pub fn try_record(journal: &Journal, entry: &mut Object) -> String {
    match journal.record(entry) {
        Ok(()) => String::new(),
        Err(error) => format!(" The local journal could not be written ({}).", crate::error::io_message(&error)),
    }
}

/// Tells the caller when a successful change's record could not be written.
pub fn add_note(reply: &mut Object, note: &str) {
    if !note.is_empty() {
        reply.insert("journalNote", Value::str(note.trim()));
    }
}

fn with_journal_note(error: ToolError, note: &str) -> ToolError {
    if note.is_empty() { error } else { ToolError::new(&error.code, format!("{}{note}", error.message)) }
}

/// ChangeSubmitter.SubmitAsync: sends one change and journals its outcome. A refusal from the product, a sign-in
/// refusal and a request that was never sent are known outcomes. An answer in which the product reports the
/// outcome as uncertain keeps the product's code. Any other failure after sending may mean the change happened,
/// so it becomes OUTCOME_UNKNOWN. Nothing is retried here. A success comes with a note when its record could not be
/// written (empty otherwise).
pub async fn submit<T, F>(journal: &Journal, entry: &mut Object, send: F, check_hint: &str) -> Result<(T, String), Fault>
where
    F: Future<Output = Result<T, Fault>>,
{
    submit_with(journal, entry, send, |_, _| {}, check_hint).await
}

/// As submit; done adds what the product returned to the entry before the "submitted" record.
pub async fn submit_with<T, F>(
    journal: &Journal,
    entry: &mut Object,
    send: F,
    done: impl FnOnce(&mut Object, &T),
    check_hint: &str,
) -> Result<(T, String), Fault>
where
    F: Future<Output = Result<T, Fault>>,
{
    // A panic while sending leaves the outcome as unknown as any other failure there.
    let outcome = crate::error::caught(send).await.unwrap_or_else(|| Err(Fault::Other("ferry-mcp failed while sending the request.".to_string())));
    match outcome {
        Ok(result) => {
            done(entry, &result);
            entry.insert("phase", Value::str("submitted"));
            // The change happened; a journal failure must not turn that into an error.
            let note = try_record(journal, entry);
            Ok((result, note))
        }
        Err(Fault::Tool(error)) if error.kind == Kind::NotSent => {
            entry.insert("phase", Value::str("not-sent"));
            entry.insert("errorCode", Value::str(&error.code));
            entry.insert("error", Value::str(&error.message));
            let note = try_record(journal, entry);
            Err(Fault::Tool(with_journal_note(error, &note)))
        }
        // Before the refusals: a product can report an uncertain outcome with the code FORBIDDEN or UNAUTHORIZED.
        Err(Fault::Tool(ToolError { code, message, kind: Kind::Uncertain { product, product_message, .. } })) => {
            // The product answered: keep its code and words. It is still not a refusal, and nothing is retried.
            entry.insert("phase", Value::str("outcome-uncertain"));
            entry.insert("reportedBy", Value::str(&product));
            entry.insert("errorCode", Value::str(&code));
            entry.insert("error", Value::str(&product_message));
            let note = try_record(journal, entry);
            Err(Fault::tool(&code, format!("{message} {check_hint}{note}")))
        }
        Err(Fault::Tool(error)) if error.is_refused() || error.code == "UNAUTHORIZED" || error.code == "FORBIDDEN" => {
            let phase = if error.code == "UNAUTHORIZED" || error.code == "FORBIDDEN" { "denied" } else { "refused" };
            entry.insert("phase", Value::str(phase));
            entry.insert("errorCode", Value::str(&error.code));
            entry.insert("error", Value::str(&error.message));
            let note = try_record(journal, entry);
            Err(Fault::Tool(with_journal_note(error, &note)))
        }
        Err(error) => {
            // No answer arrived, or what arrived could not settle the outcome. A canceled request may still have reached Epicor.
            let detail = match &error {
                Fault::Tool(known) => format!("{}: {}", known.code, known.message),
                other => other.message(),
            };
            entry.insert("phase", Value::str("outcome-unknown"));
            entry.insert("error", Value::str(&detail));
            let note = try_record(journal, entry);
            Err(Fault::tool(
                "OUTCOME_UNKNOWN",
                format!(
                    "The request may have reached Epicor, but no answer arrived that settles its outcome ({detail}). {check_hint} Do not resubmit blindly.{note}"
                ),
            ))
        }
    }
}

/// One change at a time per environment, shared by every product module.
pub type ChangeGate = std::sync::Arc<tokio::sync::Mutex<()>>;

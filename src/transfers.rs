//! Chunked upload and verified download between a local file and a Ferry provider, following the SDK's protocol
//! (src/ferry.mjs upload and download). The server keeps upload state, so an upload interrupted at any point
//! resumes by calling again with the same requestId.

use crate::error::{CLEANUP_PENDING, Fault, Kind, ToolError};
use crate::ferry::{self, BoxFuture, Channel, Progress, Reply, report, sha256_hex};
use crate::journal::{self, Journal};
use crate::json::{self, Object, Value};
use crate::redact;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// Records each host call's operation and elapsed time, so a slow transfer shows which step took the time.
/// Chunk writes and verification passes repeat once per chunk, so they are summed into one row.
struct TimedChannel<'a> {
    inner: &'a dyn Channel,
    rows: Mutex<Vec<(String, i64, i64, i64)>>,
}

impl<'a> Channel for TimedChannel<'a> {
    fn call<'b>(&'b self, operation: &'b str, args: &'b Object, bytes: Option<&'b [u8]>, ct: &'b CancellationToken) -> BoxFuture<'b, Result<Reply, Fault>> {
        Box::pin(async move {
            let started = Instant::now();
            let result = self.inner.call(operation, args, bytes, ct).await;
            let ms = started.elapsed().as_millis() as i64;
            let mut rows = self.rows.lock().unwrap();
            match rows.last_mut() {
                Some(last) if (operation == "upload.write" || operation == "upload.advance") && last.0 == operation => {
                    last.1 += 1;
                    last.2 += ms;
                    last.3 = last.3.max(ms);
                }
                _ => rows.push((operation.to_string(), 1, ms, ms)),
            }
            result
        })
    }
}

impl TimedChannel<'_> {
    fn timings(&self) -> Vec<Value> {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .map(|(operation, count, total, max)| {
                if *count == 1 {
                    json::obj([("operation", Value::str(operation)), ("ms", Value::int(*total))])
                } else {
                    json::obj([
                        ("operation", Value::str(operation)),
                        ("calls", Value::int(*count)),
                        ("ms", Value::int(*total)),
                        ("longestMs", Value::int(*max)),
                    ])
                }
            })
            .collect()
    }

    fn summary(&self) -> String {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .map(|(operation, count, total, _)| {
                format!("{operation} {total} ms{}", if *count == 1 { String::new() } else { format!(" over {count} calls") })
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn integrity(message: &str) -> Fault {
    Fault::tool("INTEGRITY", message)
}

/// FileInfo(path).FullName: the path made absolute against the current folder.
pub fn full_path(path: &str) -> Result<PathBuf, Fault> {
    if path.is_empty() {
        return Err(Fault::Other("The value cannot be an empty string. (Parameter 'path')".into()));
    }
    std::path::absolute(path).map_err(|e| Fault::io(&e))
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[allow(clippy::too_many_arguments)]
pub async fn upload(
    channel: &dyn Channel,
    journal: &Journal,
    plugin: &str,
    location: &Object,
    local_path: &str,
    on_exists: &str,
    requested_chunk_bytes: i64,
    request_id: &str,
    ct: &CancellationToken,
    progress: Progress<'_>,
) -> Result<Object, Fault> {
    let timed = TimedChannel { inner: channel, rows: Mutex::new(Vec::new()) };
    match upload_core(&timed, journal, plugin, location, local_path, on_exists, requested_chunk_bytes, request_id, ct, progress).await {
        Ok(mut receipt) => {
            receipt.insert("timings", Value::Array(timed.timings()));
            Ok(receipt)
        }
        // A failed or uncertain upload still says where its time went; the code is unchanged. Typed refusals
        // (Ferry or Epicor errors) pass through as they are, so callers keep their details.
        Err(Fault::Tool(error)) if error.kind == Kind::Plain && !timed.rows.lock().unwrap().is_empty() => Err(Fault::Tool(ToolError::new(
            &error.code,
            format!("{} Server steps so far: {}.", error.message, timed.summary()),
        ))),
        Err(other) => Err(other),
    }
}

#[allow(clippy::too_many_arguments)]
async fn upload_core(
    channel: &dyn Channel,
    journal: &Journal,
    plugin: &str,
    location: &Object,
    local_path: &str,
    on_exists: &str,
    requested_chunk_bytes: i64,
    request_id: &str,
    ct: &CancellationToken,
    progress: Progress<'_>,
) -> Result<Object, Fault> {
    if requested_chunk_bytes < 1 {
        return Err(Fault::tool("INVALID_REQUEST", "requestedChunkBytes must be positive."));
    }
    let full = full_path(local_path)?;
    if !full.is_file() {
        return Err(Fault::tool("NOT_FOUND", format!("{local_path} does not exist.")));
    }
    let (source_hash, length) = {
        let mut file = open_shared(&full)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1 << 16];
        let mut total = 0i64;
        loop {
            if ct.is_cancelled() {
                return Err(Fault::Canceled);
            }
            let read = file.read(&mut buffer).map_err(|e| Fault::io(&e))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            total += read as i64;
        }
        (journal::hex(&hasher.finalize()), total)
    };
    let file_name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

    let mut entry = Object::new();
    entry.insert("product", Value::str("ferry"));
    entry.insert("kind", Value::str("upload"));
    entry.insert("requestId", Value::str(request_id));
    entry.insert("plugin", Value::str(plugin));
    entry.insert("location", Value::Object(location.clone()));
    entry.insert("localPath", Value::str(display(&full)));
    entry.insert("byteLength", Value::int(length));
    entry.insert("sha256", Value::str(&source_hash));
    entry.insert("phase", Value::str("submitting"));
    journal.record(&mut entry).map_err(|e| Fault::io(&e))?;
    let mut destination = Object::new();
    destination.insert("plugin", Value::str(plugin));
    destination.insert("location", Value::Object(location.clone()));
    let hint = format!("Call ferry_upload again with requestId {request_id}: Ferry resumes or reports the finished receipt.");

    let send = async {
        let mut begin = Object::new();
        begin.insert("requestId", Value::str(request_id));
        begin.insert(
            "source",
            json::obj([("fileName", Value::str(&file_name)), ("byteLength", Value::int(length)), ("sha256", Value::str(&source_hash))]),
        );
        begin.insert("destination", Value::Object(destination.clone()));
        begin.insert("onExists", Value::str(on_exists));
        begin.insert("requestedChunkBytes", Value::int(requested_chunk_bytes));
        let begun = channel.call("upload.begin", &begin, None, ct).await?.value;
        let phase = begun.get("phase").and_then(Value::as_str);
        if phase == Some("complete") || phase == Some("closed") {
            let receipt = begun.get("receipt").and_then(Value::as_object);
            return finish(channel, receipt, request_id, plugin, location, &source_hash, length, phase == Some("closed"), ct).await;
        }
        let accepted = begun.long_or("acceptedBytes");
        let chunk = begun.long_or("chunkBytes");
        if accepted < 0 || accepted > length || chunk < 1 || chunk > requested_chunk_bytes {
            return Err(integrity("Ferry returned invalid upload state."));
        }

        let mut source = open_shared(&full)?;
        let mut buffer = vec![0u8; chunk as usize];
        let mut offset = accepted;
        while offset < length {
            let size = chunk.min(length - offset) as usize;
            source.seek(SeekFrom::Start(offset as u64)).map_err(|e| Fault::io(&e))?;
            source.read_exact(&mut buffer[..size]).map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => Fault::LocalFile("Unable to read beyond the end of the stream.".into()),
                _ => Fault::io(&e),
            })?;
            let bytes = &buffer[..size];
            let write = json::obj([("requestId", Value::str(request_id)), ("offset", Value::int(offset)), ("sha256", Value::str(sha256_hex(bytes)))]);
            let state = channel.call("upload.write", write.as_object().unwrap(), Some(bytes), ct).await?.value;
            let now = state.long_or("acceptedBytes");
            if now < offset + size as i64 || now > length {
                return Err(integrity("Ferry did not acknowledge the written bytes."));
            }
            offset = now;
            report(progress, offset, length, "uploading");
        }

        report(progress, length, length, "publishing");
        let request = json::obj([("requestId", Value::str(request_id))]);
        let request = request.as_object().unwrap();
        let mut published = channel.call("upload.publish", request, None, ct).await?.value;
        while published.get("status").and_then(Value::as_str) == Some("pending") {
            let state = channel.call("upload.advance", request, None, ct).await?.value;
            let verified = state.long_or("verifiedBytes");
            let phase = state.get("phase").and_then(Value::as_str);
            if verified < 0 || verified > length || !matches!(phase, Some("verifying" | "ready")) {
                return Err(integrity("Ferry returned invalid verification progress."));
            }
            report(progress, verified, length, "verifying");
            if phase == Some("ready") {
                published = channel.call("upload.publish", request, None, ct).await?.value;
                if published.get("status").and_then(Value::as_str) == Some("pending") {
                    return Err(integrity("Ferry returned pending publication after verification completed."));
                }
            }
        }
        finish(channel, Some(&published), request_id, plugin, location, &source_hash, length, false, ct).await
    };
    // The record below repeats everything in the "submitted" one, so only its own failure matters.
    let (mut receipt, _) = journal::submit(journal, &mut entry, send, &hint).await?;
    entry.insert("phase", Value::str("complete"));
    entry.insert("receipt", Value::Object(receipt.clone()));
    let note = journal::try_record(journal, &mut entry);
    journal::add_note(&mut receipt, &note);
    Ok(receipt)
}

trait LongOr {
    fn long_or(&self, name: &str) -> i64;
}

impl LongOr for Object {
    fn long_or(&self, name: &str) -> i64 {
        match self.get(name) {
            Some(Value::Number(text)) => json::parse_long(text).unwrap_or(-1),
            _ => -1,
        }
    }
}

fn long(node: Option<&Object>, name: &str) -> Option<i64> {
    match node.and_then(|o| o.get(name)) {
        Some(Value::Number(text)) => json::parse_long(text),
        _ => None,
    }
}

fn text<'a>(node: Option<&'a Object>, name: &str) -> Option<&'a str> {
    node.and_then(|o| o.get(name)).and_then(Value::as_str)
}

// Every receipt, fresh or retained, gets the same checks before its transfer is closed.
#[allow(clippy::too_many_arguments)]
async fn finish(
    channel: &dyn Channel,
    receipt: Option<&Object>,
    request_id: &str,
    plugin: &str,
    location: &Object,
    source_hash: &str,
    length: i64,
    already_closed: bool,
    ct: &CancellationToken,
) -> Result<Object, Fault> {
    let Some(receipt) = receipt else { return Err(integrity("Ferry publication receipt failed verification.")) };
    if receipt.get("destinationVerified").and_then(Value::as_bool) != Some(true)
        || text(Some(receipt), "stagedSha256") != Some(source_hash)
        || text(Some(receipt), "sha256") != Some(source_hash)
        || long(Some(receipt), "byteLength") != Some(length)
    {
        return Err(integrity("Ferry publication receipt failed verification."));
    }
    let destination = receipt.get("destination").cloned();
    let transfer = json::normalize_guid(text(Some(receipt), "transferId"));
    let belongs = transfer.is_some() && transfer == json::normalize_guid(Some(request_id));
    let destination_plugin = if belongs { json::text_of(destination.as_ref(), "plugin")? } else { None };
    let published = if belongs && destination_plugin == Some(plugin) { json::at(destination.as_ref(), "location")?.and_then(Value::as_object).cloned() } else { None };
    let Some(published) = published else {
        return Err(integrity("Ferry publication receipt belongs to another transfer or destination."));
    };

    let mut selected = location.clone();
    selected.remove("expectedRevision"); // A write precondition is not part of the resulting identity.
    // CustomizationStore creation metadata is a publication instruction, not part of the resulting identity.
    if plugin.ends_with("/FerryPlugin_CustomizationStore") {
        selected.remove("create");
    }
    if !same_location(Some(&selected), Some(&published)) {
        // FileStore may allocate an ID for a name selection (names need not be unique): validate that canonical row,
        // not another same-name row. Any other mismatch must stat to the receipt's location from the selection itself.
        let selected_name = text(Some(&selected), "fileName");
        let allocated = plugin.ends_with("/FerryPlugin_FileStore") && selected.get("id").is_none_or(Value::is_null) && selected_name.is_some();
        let args = ferry::file_args(plugin, if allocated { &published } else { &selected });
        let observed = match channel.call("stat", &args, None, ct).await {
            Ok(reply) => reply.value,
            Err(Fault::Tool(_)) => {
                return Err(Fault::tool("PUBLICATION_UNCERTAIN", "Canonical destination verification is unavailable; keep the transfer's requestId."));
            }
            Err(other) => return Err(other),
        };
        let file = observed.get("file").and_then(Value::as_object);
        if observed.get("exists").and_then(Value::as_bool) != Some(true)
            || !same_location(file.and_then(|f| f.get("location")).and_then(Value::as_object), Some(&published))
            || (allocated && text(file, "fileName") != selected_name)
        {
            return Err(integrity("Ferry publication receipt does not match the selected canonical destination."));
        }
        if allocated {
            let provider_node = file.and_then(|f| f.get("provider")).cloned();
            for field in ["fileType", "relatedToSchemaName", "relatedToTable", "foreignSysRowID"] {
                let mut expected = text(Some(&selected), field).unwrap_or("").to_string();
                let mut actual = json::text_of(provider_node.as_ref(), field)?.unwrap_or("").to_string();
                if field == "foreignSysRowID" {
                    expected = empty_if_zero(&expected);
                    actual = empty_if_zero(&actual);
                }
                if expected != actual {
                    return Err(integrity("Ferry FileStore receipt changed the selected file type or association."));
                }
            }
        }
    }
    let mut result = receipt.clone();
    if already_closed {
        return Ok(result);
    }
    let close = json::obj([("requestId", Value::str(request_id))]);
    match channel.call("upload.close", close.as_object().unwrap(), None, ct).await {
        Ok(reply) => {
            if reply.value.get("phase").and_then(Value::as_str) != Some("closed") {
                result.insert("cleanupPending", Value::Bool(true));
                result.insert("cleanupError", Value::str("Ferry did not confirm transfer closure."));
            }
        }
        Err(Fault::Tool(error)) => {
            result.insert("cleanupPending", Value::Bool(true));
            result.insert("cleanupError", Value::str(redact::redact_remembered(&format!("{}: {}", error.code, error.message))));
        }
        Err(other) => return Err(other),
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub async fn download(
    channel: &dyn Channel,
    plugin: &str,
    location: &Object,
    local_path: &str,
    overwrite: bool,
    requested_chunk_bytes: i64,
    request_id: &str,
    ct: &CancellationToken,
    resume: bool,
    progress: Progress<'_>,
) -> Result<Object, Fault> {
    if requested_chunk_bytes < 1 {
        return Err(Fault::tool("INVALID_REQUEST", "requestedChunkBytes must be positive."));
    }
    let target = full_path(local_path)?;
    if target.is_file() && !overwrite {
        return Err(Fault::tool("CONFLICT", format!("{local_path} already exists. Pass overwrite to replace it.")));
    }
    let directory = target.parent().map(Path::to_path_buf).unwrap_or_else(|| target.clone());
    if !directory.is_dir() {
        return Err(Fault::tool("NOT_FOUND", format!("Folder {} does not exist.", display(&directory))));
    }

    let stat = channel.call("stat", &ferry::file_args(plugin, location), None, ct).await?.value;
    if stat.get("exists").and_then(Value::as_bool) != Some(true) {
        return Err(Fault::tool("NOT_FOUND", "The source file was not found."));
    }
    let file = stat.get("file").and_then(Value::as_object).ok_or_else(|| integrity("Source facts are unavailable."))?;
    let source = file.get("location").and_then(Value::as_object).ok_or_else(|| integrity("Source location is unavailable."))?.clone();
    let revision = file.get("revision").filter(|v| !v.is_null()).cloned(); // Opaque: a string, a number or absent.
    let mut length = long(Some(file), "byteLength");

    // A hidden name in the target folder, renamed only after verification. Without resume it is fresh, so never an
    // existing file. With resume it is fixed for this source and target, and an interrupted download keeps it.
    let partial_name = if resume {
        let identity = format!("{plugin}\n{}\n{}", Value::Object(source.clone()).to_text(), display(&target));
        format!(".{}.ferry-partial", &sha256_hex(identity.as_bytes())[..32])
    } else {
        format!(".{}.ferry-partial", journal::guid_n())
    };
    let partial = directory.join(partial_name);
    let mut keep_partial = resume;
    let mut snapshot_attempted = false;

    let mut body = async || -> Result<Object, Fault> {
        let snapshot: Option<Object>;
        let mut expected_content: Option<String> = None;
        snapshot_attempted = true;
        let begin = json::obj([
            ("plugin", Value::str(plugin)),
            ("pluginOperation", Value::str("read.begin")),
            ("arguments", json::obj([("location", Value::Object(source.clone())), ("snapshotId", Value::str(request_id))])),
        ]);
        match channel.call("plugin.call", begin.as_object().unwrap(), None, ct).await {
            Ok(reply) => {
                let snap = reply.value;
                let location_matches = match snap.get("location") {
                    Some(Value::Object(snapped)) => same_location(Some(snapped), Some(&source)),
                    _ => text(Some(&snap), "sourceId") == text(Some(&source), "id"),
                };
                let snap_length = long(Some(&snap), "byteLength");
                let content = text(Some(&snap), "contentSha256").unwrap_or("");
                if json::normalize_guid(text(Some(&snap), "snapshotId")) != json::normalize_guid(Some(request_id))
                    || !location_matches
                    || !json::deep_equals(snap.get("revision"), revision.as_ref())
                    || snap_length.is_none()
                    || length.is_some_and(|known| Some(known) != snap_length)
                    || !is_sha256(content)
                    || (length.is_none() && snap.get("location").is_none_or(Value::is_null))
                {
                    return Err(integrity("Read snapshot does not match the selected file."));
                }
                length = snap_length;
                expected_content = Some(content.to_string());
                snapshot = Some(snap);
            }
            Err(Fault::Tool(error))
                if error.kind == (Kind::Refused { ferry: true })
                    && error.code == "INVALID_REQUEST"
                    && (error.message.contains("Plugin operation is unavailable.") || error.message.contains("Unsupported plugin operation: read.begin")) =>
            {
                // An older provider without snapshots: the source is re-checked after the copy instead.
                snapshot = None;
                snapshot_attempted = false;
            }
            Err(other) => return Err(other),
        }
        let total = match length {
            Some(total) if total >= 0 => total,
            _ => return Err(integrity("Source size is unavailable and no snapshot established it.")),
        };

        let mut whole = Sha256::new();
        let mut retained: i64 = 0;
        // Retained bytes are not re-read from the source: the whole-file SHA-256 against the new snapshot proves them,
        // and a mismatch discards the partial file.
        if resume && partial.is_file() {
            retained = std::fs::metadata(&partial).map_err(|e| Fault::io(&e))?.len() as i64;
            if retained > total || expected_content.is_none() {
                std::fs::remove_file(&partial).map_err(|e| Fault::io(&e))?;
                retained = 0;
            } else {
                let mut kept = exclusive().read(true).open(&partial).map_err(|e| Fault::file(&partial, &e))?;
                let mut buffer = vec![0u8; 1 << 20];
                loop {
                    let read = kept.read(&mut buffer).map_err(|e| Fault::io(&e))?;
                    if read == 0 {
                        break;
                    }
                    whole.update(&buffer[..read]);
                }
            }
        }
        {
            let mut sink = exclusive()
                .write(true)
                .create(true)
                .append(retained > 0)
                .truncate(retained == 0)
                .open(&partial)
                .map_err(|e| Fault::file(&partial, &e))?;
            report(progress, retained, total, "downloading");
            let mut offset = retained;
            while offset < total {
                let size = requested_chunk_bytes.min(total - offset);
                let mut arguments = Object::new();
                arguments.insert("location", Value::Object(source.clone()));
                arguments.insert("offset", Value::int(offset));
                arguments.insert("length", Value::int(size));
                if snapshot.is_some() {
                    arguments.insert("snapshotId", Value::str(request_id));
                }
                let read = json::obj([("plugin", Value::str(plugin)), ("arguments", Value::Object(arguments))]);
                let answer = channel.call("read", read.as_object().unwrap(), None, ct).await?;
                let bytes = answer.bytes.unwrap_or_default();
                let range = &answer.value;
                if bytes.len() as i64 != size
                    || long(Some(range), "offset") != Some(offset)
                    || text(Some(range), "sha256") != Some(sha256_hex(&bytes).as_str())
                    || !json::deep_equals(range.get("revision"), revision.as_ref())
                    || expected_content.as_deref().is_some_and(|expected| text(Some(range), "contentSha256") != Some(expected))
                {
                    return Err(integrity("Ferry returned an invalid range, or the source changed during download."));
                }
                if expected_content.is_none() {
                    expected_content = text(Some(range), "contentSha256").map(str::to_string);
                }
                sink.write_all(&bytes).map_err(|e| Fault::io(&e))?;
                whole.update(&bytes);
                offset += size;
                report(progress, offset, total, "downloading");
            }
            sink.flush().map_err(|e| Fault::io(&e))?;
        }
        let actual = journal::hex(&whole.finalize());
        if let Some(expected) = &expected_content
            && &actual != expected
        {
            keep_partial = false;
            return Err(integrity(if retained > 0 {
                "The resumed file's SHA-256 differs from the source, so the retained part was discarded. Download again."
            } else {
                "Downloaded whole-file SHA-256 mismatch."
            }));
        }
        if snapshot.is_none() {
            let after = channel.call("stat", &ferry::file_args(plugin, &source), None, ct).await?.value;
            let after_file = json::at(Some(&Value::Object(after.clone())), "file")?.cloned();
            if after.get("exists").and_then(Value::as_bool) != Some(true)
                || !json::deep_equals(json::at(after_file.as_ref(), "revision")?, revision.as_ref())
                || json::long_of(after_file.as_ref(), "byteLength")? != Some(total)
            {
                return Err(integrity("Source changed before the download finished."));
            }
        }
        move_into_place(&partial, &target, overwrite)?;
        let mut result = Object::new();
        result.insert("requestId", Value::str(request_id));
        result.insert("plugin", Value::str(plugin));
        result.insert("location", Value::Object(source.clone()));
        result.insert("localPath", Value::str(display(&target)));
        result.insert("byteLength", Value::int(total));
        result.insert("sha256", Value::str(actual));
        result.insert("revision", revision.clone().unwrap_or(Value::Null));
        if retained > 0 {
            result.insert("resumedFromBytes", Value::int(retained));
        }
        Ok(result)
    };
    let outcome = body().await;
    drop(body);
    match outcome {
        Ok(mut result) => {
            if snapshot_attempted && let Some(pending) = close_snapshot(channel, plugin, &source, request_id).await? {
                result.insert("cleanupPending", Value::Bool(true));
                result.insert("cleanupError", Value::str(redact::redact_remembered(&pending)));
            }
            Ok(result)
        }
        Err(Fault::Canceled) => {
            if !keep_partial {
                delete_partial(&partial);
            }
            if snapshot_attempted {
                close_snapshot(channel, plugin, &source, request_id).await?;
            }
            Err(Fault::Canceled)
        }
        Err(error) => {
            if !keep_partial {
                delete_partial(&partial);
            }
            let cleanup = if snapshot_attempted { close_snapshot(channel, plugin, &source, request_id).await? } else { None };
            let Some(cleanup) = cleanup else { return Err(error) };
            let message = format!("{}{CLEANUP_PENDING}{cleanup}", error.message());
            // The kind stays: callers tell a refusal or a passing failure from the rest by it.
            Err(Fault::Tool(match error {
                Fault::Tool(known) => ToolError { message, ..known },
                _ => ToolError::new("DOWNLOAD_FAILED", message),
            }))
        }
    }
}

/// File.Move(partial, target, overwrite).
pub fn move_into_place(partial: &Path, target: &Path, overwrite: bool) -> Result<(), Fault> {
    if overwrite {
        return std::fs::rename(partial, target).map_err(|e| Fault::io(&e));
    }
    rename_new(partial, target).map_err(|e| Fault::io(&e))
}

/// Renames without replacing: the system refuses when the target exists, also when it appeared a moment ago.
#[cfg(windows)]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_COPY_ALLOWED, MoveFileExW};
    let wide = |path: &Path| path.as_os_str().encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both names are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_COPY_ALLOWED) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

/// FileShare.None: nobody else can open the partial file while it is read or written, so two downloads that resume
/// the same file cannot mix their bytes.
pub fn exclusive() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    options
}

/// File.OpenRead: others may read the file meanwhile, not write it.
pub fn open_shared(path: &Path) -> Result<std::fs::File, Fault> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1);
    options.open(path).map_err(|e| Fault::file(path, &e))
}

fn delete_partial(partial: &Path) {
    if partial.is_file() {
        let _ = std::fs::remove_file(partial);
    }
}

// Closes a snapshot even after a lost read.begin reply, as the SDK does. Returns None when closed, otherwise why not.
// It is not canceled with the caller: an open snapshot must still be released.
async fn close_snapshot(channel: &dyn Channel, plugin: &str, source: &Object, request_id: &str) -> Result<Option<String>, Fault> {
    let close = json::obj([
        ("plugin", Value::str(plugin)),
        ("pluginOperation", Value::str("read.close")),
        ("arguments", json::obj([("location", Value::Object(source.clone())), ("snapshotId", Value::str(request_id))])),
    ]);
    let never = CancellationToken::new();
    match channel.call("plugin.call", close.as_object().unwrap(), None, &never).await {
        Ok(reply) => Ok(if reply.value.get("closed").and_then(Value::as_bool) == Some(true) {
            None
        } else {
            Some(format!("the provider did not confirm closure of snapshot {request_id}."))
        }),
        Err(error @ (Fault::Tool(_) | Fault::Unexpected(_))) => Ok(Some(format!("read.close for snapshot {request_id} failed: {}", error.message()))),
        Err(other) => Err(other),
    }
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn same_location(left: Option<&Object>, right: Option<&Object>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.len() == right.len() && left.iter().all(|(key, value)| right.contains_key(key) && json::deep_equals(Some(value), right.get(key)))
        }
        _ => false,
    }
}

fn empty_if_zero(id: &str) -> String {
    if id.is_empty() {
        return String::new();
    }
    match json::normalize_guid(Some(id)) {
        Some(n) if n == "0".repeat(32) => String::new(),
        Some(n) => n,
        None => id.to_string(),
    }
}

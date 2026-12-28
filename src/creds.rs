//! Credentials: resolved when an environment is first used, kept only in memory, never returned.
//! Windows Credential Manager entries are generic credentials for the current user on this computer
//! (CRED_PERSIST_LOCAL_MACHINE), the same entries cmdkey /generic and the Control Panel create, so sign-ins
//! stored by any earlier ferry-mcp keep working.

use crate::config::{self, AuthSpec, AuthType, Credentials};
use crate::error::{Fault, ToolError};
use crate::json::Value;
use tokio_util::sync::CancellationToken;

fn creds_error(message: impl Into<String>) -> Fault {
    Fault::Tool(ToolError::new("CREDENTIALS", message))
}

/// CredentialResolver.ResolveAsync.
pub async fn resolve(
    auth: &AuthSpec,
    environment: &(dyn Fn(&str) -> Option<String> + Sync),
    ct: &CancellationToken,
) -> Result<Credentials, Fault> {
    if auth.kind == AuthType::WindowsCredential {
        let (user, password) = windows::read(auth.target.as_deref().unwrap_or(""))?;
        let api_key = match &auth.api_key_target {
            None => pick(&auth.api_key, &auth.api_key_env, "apiKey", environment)?,
            Some(target) => Some(windows::read(target)?.1),
        };
        return Ok(Credentials { kind: AuthType::Basic, username: Some(user), password: Some(password), token: None, api_key });
    }
    if auth.kind == AuthType::Command {
        let command: Vec<String> = auth.command.clone().unwrap_or_default().into_iter().map(Option::unwrap_or_default).collect();
        let produced = run_command(&command, ct).await?;
        if matches!(produced.kind, AuthType::Command | AuthType::WindowsCredential) {
            return Err(creds_error("The credential command must print type basic, bearer or none."));
        }
        return Box::pin(resolve(&produced, environment, ct)).await;
    }
    let credentials = Credentials {
        kind: auth.kind.clone(),
        username: pick(&auth.username, &auth.username_env, "username", environment)?,
        password: pick(&auth.password, &auth.password_env, "password", environment)?,
        token: pick(&auth.token, &auth.token_env, "token", environment)?,
        api_key: pick(&auth.api_key, &auth.api_key_env, "apiKey", environment)?,
    };
    match credentials.kind {
        AuthType::Basic if credentials.username.as_deref().is_none_or(str::is_empty) || credentials.password.is_none() => {
            Err(creds_error("Basic sign-in needs a username and a password."))
        }
        AuthType::Bearer if credentials.token.as_deref().is_none_or(str::is_empty) => Err(creds_error("Bearer sign-in needs a token.")),
        _ => Ok(credentials),
    }
}

fn pick(
    literal: &Option<String>,
    variable: &Option<String>,
    field: &str,
    environment: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<Option<String>, Fault> {
    if literal.is_some() {
        return Ok(literal.clone());
    }
    let Some(variable) = variable else { return Ok(None) };
    match environment(variable) {
        Some(value) if !value.is_empty() => Ok(Some(value)),
        _ => Err(creds_error(format!("Environment variable {variable} (for {field}) is not set."))),
    }
}

async fn run_command(command: &[String], ct: &CancellationToken) -> Result<AuthSpec, Fault> {
    let mut process = tokio::process::Command::new(&command[0]);
    process
        .args(&command[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // A canceled request stops waiting; the program itself is left to finish, as in 1.0.1.
    let finished = tokio::select! {
        finished = process.output() => finished,
        _ = ct.cancelled() => return Err(Fault::Canceled),
    };
    let output = match finished {
        Ok(output) => output,
        // .NET raised a Win32Exception here, which the tool boundary reported without detail and check reported whole.
        Err(error) => return Err(Fault::Other(start_error(&command[0], &error))),
    };
    // Standard error is drained and never reported: it can contain secrets.
    if !output.status.success() {
        let code = output.status.code().unwrap_or(-1);
        return Err(creds_error(format!("The credential command failed (exit {code}).")));
    }
    let text = config::decode_text(&output.stdout);
    let not_one_object = || creds_error("The credential command must print one JSON object.");
    let document = crate::json::parse(&text).map_err(|_| not_one_object())?;
    match document {
        Value::Null => Err(creds_error("The credential command printed nothing.")),
        other => config::read_auth_document(&other).map_err(|_| not_one_object())?.ok_or_else(not_one_object),
    }
}

/// The text of .NET's Process.Start failure. .NET let CreateProcess resolve the program from the command line, which
/// reports ERROR_FILE_NOT_FOUND also when the folder is missing; Rust resolves the path itself and reports
/// ERROR_PATH_NOT_FOUND, or no code at all when a search of PATH finds nothing.
fn start_error(program: &str, error: &std::io::Error) -> String {
    let directory = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let reason = match error.raw_os_error() {
        Some(193 | 216) => "The specified executable is not a valid application for this OS platform.".to_string(),
        None | Some(3) => crate::error::io_message(&std::io::Error::from_raw_os_error(2)),
        Some(_) => crate::error::io_message(error),
    };
    format!("An error occurred trying to start process '{program}' with working directory '{directory}'. {reason}")
}

/// Where the setup commands keep sign-ins. Tests replace it with an in-memory store.
pub trait CredentialStore: Send + Sync {
    fn exists(&self, target: &str) -> Result<bool, Fault>;
    fn write(&self, target: &str, user_name: &str, secret: &str) -> Result<(), Fault>;
    fn delete(&self, target: &str) -> Result<bool, Fault>;
}

pub struct WindowsCredentialStore;

impl CredentialStore for WindowsCredentialStore {
    fn exists(&self, target: &str) -> Result<bool, Fault> {
        windows::exists(target)
    }

    fn write(&self, target: &str, user_name: &str, secret: &str) -> Result<(), Fault> {
        windows::write(target, user_name, secret)
    }

    fn delete(&self, target: &str) -> Result<bool, Fault> {
        windows::delete(target)
    }
}

#[cfg(windows)]
pub mod windows {
    use super::creds_error;
    use crate::error::Fault;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    const ERROR_NOT_FOUND: u32 = 1168;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn wide_to_string(pointer: *const u16) -> String {
        if pointer.is_null() {
            return String::new();
        }
        let mut length = 0;
        // SAFETY: the pointer is a NUL-terminated string owned by the credential buffer.
        unsafe {
            while *pointer.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length))
        }
    }

    /// The entry's user name and secret. The secret is the blob read as UTF-16, as Credential Manager stores it.
    pub fn read(target: &str) -> Result<(String, String), Fault> {
        let name = wide(target);
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: name is NUL-terminated; credential receives a buffer freed with CredFree below.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if ok == 0 {
            let error = unsafe { GetLastError() };
            return Err(creds_error(format!(
                "Windows Credential Manager has no generic credential named {target} (error {error}). Store it with: ferry-mcp login {target}"
            )));
        }
        // SAFETY: CredReadW succeeded, so credential points to a valid CREDENTIALW until CredFree.
        unsafe {
            let entry = &*credential;
            let size = entry.CredentialBlobSize as usize;
            let secret = if size == 0 || entry.CredentialBlob.is_null() {
                String::new()
            } else {
                let units = std::slice::from_raw_parts(entry.CredentialBlob as *const u16, size / 2);
                String::from_utf16_lossy(units)
            };
            let user = wide_to_string(entry.UserName);
            CredFree(credential as *const core::ffi::c_void);
            Ok((user, secret))
        }
    }

    pub fn exists(target: &str) -> Result<bool, Fault> {
        let name = wide(target);
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: as in read.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if ok == 0 {
            return Ok(false);
        }
        unsafe { CredFree(credential as *const core::ffi::c_void) };
        Ok(true)
    }

    /// Creates the entry or replaces it. The secret is stored as UTF-16, and the copy is cleared after use.
    pub fn write(target: &str, user_name: &str, secret: &str) -> Result<(), Fault> {
        let mut name = wide(target);
        let mut user = wide(user_name);
        let mut blob: Vec<u16> = secret.encode_utf16().collect();
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: unsafe { std::mem::zeroed() },
            CredentialBlobSize: (blob.len() * 2) as u32,
            CredentialBlob: blob.as_mut_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: every pointer refers to a live buffer for the duration of the call.
        let ok = unsafe { CredWriteW(&credential, 0) };
        let error = if ok == 0 { unsafe { GetLastError() } } else { 0 };
        for unit in blob.iter_mut() {
            // SAFETY: a volatile write keeps the clearing from being optimized away.
            unsafe { std::ptr::write_volatile(unit, 0) };
        }
        if ok == 0 {
            return Err(creds_error(format!("Windows Credential Manager could not store {target} (error {error}).")));
        }
        Ok(())
    }

    /// Removes the entry. Returns false when there was none.
    pub fn delete(target: &str) -> Result<bool, Fault> {
        let name = wide(target);
        // SAFETY: name is NUL-terminated.
        if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return Ok(true);
        }
        let error = unsafe { GetLastError() };
        if error == ERROR_NOT_FOUND {
            return Ok(false);
        }
        Err(creds_error(format!("Windows Credential Manager could not remove {target} (error {error}).")))
    }
}

#[cfg(not(windows))]
pub mod windows {
    use super::creds_error;
    use crate::error::Fault;

    fn unavailable() -> Fault {
        creds_error("windowsCredential sign-in is only available on Windows.")
    }

    pub fn read(_: &str) -> Result<(String, String), Fault> {
        Err(unavailable())
    }

    pub fn exists(_: &str) -> Result<bool, Fault> {
        Err(creds_error(
            "Windows Credential Manager is only available on Windows. Give credentials as environment variables (…Env) or a credential command instead.",
        ))
    }

    pub fn write(_: &str, _: &str, _: &str) -> Result<(), Fault> {
        exists("").map(|_| ())
    }

    pub fn delete(_: &str) -> Result<bool, Fault> {
        exists("")
    }
}

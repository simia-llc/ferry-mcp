//! Command-line setup: store sign-ins, add or remove environments, and check them. With no arguments the program runs
//! the MCP server instead. Secrets are read without echo, stored only in the credential store, and never printed.

use crate::config::{self, AuthType, ConnectionSpec};
use crate::creds::CredentialStore;
use crate::error::Fault;
use crate::json::{self, Encoder, Object, Value};
use crate::redact;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

pub const USAGE: &str = "ferry-mcp                       Run the MCP server over stdio (what an MCP client starts).

Sign-ins (Windows Credential Manager, for this Windows user on this computer):
  ferry-mcp login <entry> [--user <name>]   Store a user name and password under <entry>.
  ferry-mcp login <entry> --api-key         Store an Epicor API key under <entry>.
  ferry-mcp login --missing [--env <name>]  Ask only for the entries the config uses that are not stored yet.
  ferry-mcp logout <entry>                  Remove an entry.

Environments (the config file):
  ferry-mcp env list
  ferry-mcp env add <name> --url <address> --company <id> --login <entry>
            [--api-key-login <entry>] [--plant <id>] [--library <id>] [--ferry-library <id>] [--read-only] [--replace]
  ferry-mcp env remove <name>

ferry-mcp check [<name> ...]     Sign in and make one read-only Ferry call per environment.
ferry-mcp version
ferry-mcp help

Secrets are typed without echo. When standard input is redirected, each prompt reads one line from it instead.";

/// Prompts and output for the setup commands.
pub trait SetupConsole {
    fn out(&mut self, line: &str);
    fn err(&mut self, line: &str);
    /// Reads one visible line, for example a user name.
    fn read_line(&mut self, prompt: &str) -> Result<String, Fault>;
    /// Reads a secret without showing it.
    fn read_secret(&mut self, prompt: &str) -> Result<String, Fault>;
}

pub type Probe<'a> = &'a dyn Fn(String, CancellationToken) -> crate::ferry::BoxFuture<'a, Result<String, Fault>>;

pub struct Context<'a> {
    pub config: ConfigEditor,
    pub store: &'a dyn CredentialStore,
    pub console: &'a mut dyn SetupConsole,
    /// Signs in to one environment and makes one read-only Ferry call. Returns a one-line summary.
    pub probe: Probe<'a>,
    pub version: &'a str,
}

enum Failure {
    Usage(String),
    Fault(Fault),
}

impl From<Fault> for Failure {
    fn from(fault: Fault) -> Self {
        Failure::Fault(fault)
    }
}

impl From<crate::error::ToolError> for Failure {
    fn from(error: crate::error::ToolError) -> Self {
        Failure::Fault(Fault::Tool(error))
    }
}

fn usage(message: impl Into<String>) -> Failure {
    Failure::Usage(message.into())
}

pub async fn run(args: &[String], context: &mut Context<'_>, ct: &CancellationToken) -> i32 {
    match dispatch(args, context, ct).await {
        Ok(code) => code,
        Err(Failure::Usage(message)) => {
            context.console.err(&format!("{message} Run ferry-mcp help."));
            2
        }
        Err(Failure::Fault(Fault::Tool(error))) => {
            context.console.err(&redact::redact_remembered(&format!("{}: {}", error.code, error.message)));
            1
        }
        Err(Failure::Fault(Fault::LocalFile(message))) => {
            context.console.err(&redact::redact_remembered(&format!("LOCAL_FILE: {message}")));
            1
        }
        Err(Failure::Fault(Fault::Canceled)) if ct.is_cancelled() => {
            context.console.err("Canceled.");
            1
        }
        Err(Failure::Fault(other)) => {
            // A failure this program did not anticipate still ends with a message and exit code 1, not a stack trace.
            context.console.err(&redact::redact_remembered(&format!("UNEXPECTED: {}: {}", other.type_name(), other.message())));
            1
        }
    }
}

async fn dispatch(args: &[String], context: &mut Context<'_>, ct: &CancellationToken) -> Result<i32, Failure> {
    let mut command = Arguments::parse(args);
    // "ferry-mcp <command> --help" shows the help instead of refusing --help as an unknown option.
    if args.iter().skip(1).any(|arg| matches!(arg.as_str(), "--help" | "-h" | "/?")) {
        context.console.out(USAGE);
        return Ok(0);
    }
    match command.verb.as_str() {
        "help" | "--help" | "-h" | "/?" => {
            context.console.out(USAGE);
            Ok(0)
        }
        "version" | "--version" => {
            context.console.out(&format!("ferry-mcp {}", context.version));
            Ok(0)
        }
        "login" => login(&mut command, context),
        "logout" => {
            command.done(1)?;
            let entry = command.positional(0, "entry")?;
            let removed = context.store.delete(&entry)?;
            context.console.out(&if removed { format!("Removed {entry}.") } else { format!("{entry} was not stored.") });
            Ok(0)
        }
        "env" => environment(&mut command, context),
        "check" => check(&mut command, context, ct).await,
        verb => {
            context.console.err(&format!("Unknown command {verb}. Run ferry-mcp help."));
            Ok(2)
        }
    }
}

// ---- login ---------------------------------------------------------------------------------------

fn login(command: &mut Arguments, context: &mut Context<'_>) -> Result<i32, Failure> {
    if command.flag("missing")? {
        let only = command.values("env")?;
        command.done(0)?;
        return login_missing(&only, context);
    }
    let entry = command.positional(0, "entry")?;
    let api_key = command.flag("api-key")?;
    let user = command.value("user")?;
    command.done(1)?;
    if api_key && user.is_some() {
        return Err(usage("--api-key stores a key, not a user name: leave out --user."));
    }
    if api_key {
        store_api_key(&entry, &[], context)?;
    } else {
        store_login(&entry, user, &[], context)?;
    }
    Ok(0)
}

fn login_missing(only: &[String], context: &mut Context<'_>) -> Result<i32, Failure> {
    let environments = context.config.environments()?;
    for name in only {
        if !environments.iter().any(|(n, _)| n == name) {
            return Err(Fault::tool("UNKNOWN_ENVIRONMENT", format!("{} has no environment {name}.", context.config.path)).into());
        }
    }
    let selected: Vec<&(String, ConnectionSpec)> = environments.iter().filter(|(n, _)| only.is_empty() || only.contains(n)).collect();
    // Shared entries are asked for once, naming every environment that uses them.
    let mut logins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut keys: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, spec) in &selected {
        let auth = spec.authentication();
        if auth.kind != AuthType::WindowsCredential {
            continue;
        }
        let target = auth.target.clone().unwrap_or_default();
        if !context.store.exists(&target)? {
            logins.entry(target).or_default().push(name.clone());
        }
        if let Some(key) = &auth.api_key_target
            && !context.store.exists(key)?
        {
            keys.entry(key.clone()).or_default().push(name.clone());
        }
    }
    if let Some(shared) = logins.keys().find(|k| keys.contains_key(*k)) {
        return Err(Fault::tool("CONNECTION_CONFIG", format!("{shared} is used both as a sign-in and as an API key entry. Give them different names.")).into());
    }
    if logins.is_empty() && keys.is_empty() {
        let any = selected.iter().any(|(_, spec)| spec.authentication().kind == AuthType::WindowsCredential);
        context.console.out(if any {
            "Nothing to store: every Credential Manager entry these environments use is already stored."
        } else {
            "Nothing to store: none of these environments signs in through Credential Manager."
        });
        return Ok(0);
    }
    let mut stored: Vec<String> = Vec::new();
    let mut attempt = || -> Result<(), Failure> {
        for (entry, users) in &logins {
            store_login(entry, None, users, context)?;
            stored.push(entry.clone());
        }
        for (entry, users) in &keys {
            store_api_key(entry, users, context)?;
            stored.push(entry.clone());
        }
        Ok(())
    };
    let outcome = attempt();
    if let Err(error) = outcome {
        if !stored.is_empty() {
            context.console.err(&format!("Already stored in this run: {}. Run ferry-mcp login --missing again for the rest.", stored.join(", ")));
        }
        return Err(error);
    }
    Ok(0)
}

fn used_by(names: &[String]) -> String {
    if names.is_empty() { String::new() } else { format!(" (used by {})", names.join(", ")) }
}

fn store_login(entry: &str, user: Option<String>, used: &[String], context: &mut Context<'_>) -> Result<(), Failure> {
    context.console.err(&format!("Sign-in {entry}{}", used_by(used)));
    let user = match user {
        Some(user) => user,
        None => trim(&context.console.read_line("  User name: ")?).to_string(),
    };
    if user.is_empty() {
        return Err(Fault::tool("INVALID_REQUEST", format!("No user name given. Nothing was stored for {entry}.")).into());
    }
    let password = context.console.read_secret("  Password: ")?;
    if password.is_empty() {
        return Err(Fault::tool("INVALID_REQUEST", format!("No password given. Nothing was stored for {entry}.")).into());
    }
    context.store.write(entry, &user, &password)?;
    context.console.out(&format!("Stored {entry} (user {user})."));
    Ok(())
}

fn store_api_key(entry: &str, used: &[String], context: &mut Context<'_>) -> Result<(), Failure> {
    context.console.err(&format!("Epicor API key {entry}{}", used_by(used)));
    let key = trim(&context.console.read_secret("  API key: ")?).to_string();
    if key.is_empty() {
        return Err(Fault::tool("INVALID_REQUEST", format!("No API key given. Nothing was stored for {entry}.")).into());
    }
    context.store.write(entry, "api-key", &key)?;
    context.console.out(&format!("Stored {entry} (API key)."));
    Ok(())
}

/// string.Trim(): Unicode white space.
fn trim(text: &str) -> &str {
    text.trim_matches(char::is_whitespace)
}

// ---- env -----------------------------------------------------------------------------------------

fn environment(command: &mut Arguments, context: &mut Context<'_>) -> Result<i32, Failure> {
    let action = command.positional(0, "env action (list, add or remove)")?;
    match action.as_str() {
        "list" => {
            command.done(1)?;
            let mut environments = context.config.environments()?;
            if environments.is_empty() {
                context.console.out(&format!("No environments in {}.", context.config.path));
                return Ok(0);
            }
            context.console.out(&context.config.path.clone());
            environments.sort_by(|a, b| ordinal(&a.0, &b.0));
            for (name, spec) in &environments {
                let line = format!(
                    "  {name}  {}  company {}{}  {}",
                    spec.base_url.as_deref().unwrap_or(""),
                    spec.company.as_deref().unwrap_or(""),
                    if spec.read_only { "  read-only" } else { "" },
                    describe(spec, context.store)
                );
                context.console.out(&line);
            }
            Ok(0)
        }
        "add" => {
            let name = command.positional(1, "environment name")?;
            let url = command.required("url")?;
            let company = command.required("company")?;
            let login = command.required("login")?;
            let api_key_login = command.value("api-key-login")?;
            let plant = command.value("plant")?;
            let library = command.value("library")?;
            let ferry_library = command.value("ferry-library")?;
            let read_only = command.flag("read-only")?;
            let replace = command.flag("replace")?;
            command.done(2)?;
            let mut auth = Object::new();
            auth.insert("type", Value::str("windowsCredential"));
            auth.insert("target", Value::str(&login));
            if let Some(key) = &api_key_login {
                auth.insert("apiKeyTarget", Value::str(key));
            }
            let mut entry = Object::new();
            entry.insert("baseUrl", Value::str(&url));
            entry.insert("company", Value::str(&company));
            if let Some(plant) = &plant {
                entry.insert("plant", Value::str(plant));
            }
            if let Some(library) = &library {
                entry.insert("library", Value::str(library));
            }
            if let Some(ferry_library) = &ferry_library {
                entry.insert("ferryLibrary", Value::str(ferry_library));
            }
            if read_only {
                entry.insert("readOnly", Value::Bool(true));
            }
            entry.insert("auth", Value::Object(auth));
            let spec = context.config.add(&name, entry, replace)?;
            context.console.out(&format!(
                "{} {name} in {}: {}, company {}{}.",
                if replace { "Saved" } else { "Added" },
                context.config.path,
                spec.base_url.as_deref().unwrap_or(""),
                spec.company.as_deref().unwrap_or(""),
                if spec.read_only { ", read-only" } else { "" }
            ));
            // Suggested only when the store answers "not stored"; where it cannot answer, login cannot work either.
            let missing = [Some(login), api_key_login].into_iter().flatten().any(|entry| stored_state(context.store, &entry) == Some(false));
            if missing {
                context.console.out(&format!("Store the sign-in with: ferry-mcp login --missing --env {name}"));
            }
            Ok(0)
        }
        "remove" => {
            let name = command.positional(1, "environment name")?;
            command.done(2)?;
            let removed = context.config.remove(&name)?;
            let path = context.config.path.clone();
            context.console.out(&if removed {
                format!("Removed {name} from {path}. Its Credential Manager entries were kept.")
            } else {
                format!("{name} is not in {path}.")
            });
            Ok(0)
        }
        other => Err(usage(format!("Unknown env action {other}."))),
    }
}

/// StringComparer.Ordinal: UTF-16 code unit order.
fn ordinal(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn describe(spec: &ConnectionSpec, store: &dyn CredentialStore) -> String {
    let auth = spec.authentication();
    let stored = |entry: &str| match stored_state(store, entry) {
        Some(true) => "stored",
        Some(false) => "not stored",
        None => "store unavailable",
    };
    match auth.kind {
        AuthType::WindowsCredential => {
            let target = auth.target.clone().unwrap_or_default();
            let mut text = format!("sign-in {target} ({})", stored(&target));
            if let Some(key) = &auth.api_key_target {
                text.push_str(&format!(", API key {key} ({})", stored(key)));
            }
            text
        }
        AuthType::Command => format!("sign-in by command {}", auth.program().unwrap_or_default()),
        other => format!("sign-in {}", other.lower()),
    }
}

/// None when the store cannot be asked (Credential Manager off Windows): listing still works there.
fn stored_state(store: &dyn CredentialStore, entry: &str) -> Option<bool> {
    match store.exists(entry) {
        Ok(exists) => Some(exists),
        Err(_) => None,
    }
}

// ---- check ---------------------------------------------------------------------------------------

async fn check(command: &mut Arguments, context: &mut Context<'_>, ct: &CancellationToken) -> Result<i32, Failure> {
    let names = command.all_positional(0);
    command.done(names.len())?;
    let environments = context.config.environments()?;
    for name in &names {
        if !environments.iter().any(|(n, _)| n == name) {
            return Err(Fault::tool("UNKNOWN_ENVIRONMENT", format!("{} has no environment {name}.", context.config.path)).into());
        }
    }
    let selected: Vec<String> = if names.is_empty() {
        let mut all: Vec<String> = environments.iter().map(|(n, _)| n.clone()).collect();
        all.sort_by(|a, b| ordinal(a, b));
        all
    } else {
        names
    };
    // Nothing to check is not a passing check.
    if selected.is_empty() {
        context.console.err(&format!("No environments in {}. Add one with ferry-mcp env add.", context.config.path));
        return Ok(1);
    }
    let mut failures = 0;
    for name in selected {
        if ct.is_cancelled() {
            return Err(Fault::Canceled.into());
        }
        let clock = Instant::now();
        match (context.probe)(name.clone(), ct.clone()).await {
            Ok(summary) => context.console.out(&format!("ok    {name}  {summary}  {} ms", clock.elapsed().as_millis())),
            Err(Fault::Canceled) if ct.is_cancelled() => return Err(Fault::Canceled.into()),
            Err(error) => {
                // One environment's failure, whatever it is, is reported and the others are still checked.
                failures += 1;
                let message = match &error {
                    Fault::Tool(tool) => format!("{}: {}", tool.code, tool.message),
                    other => format!("{}: {}", other.type_name(), other.message()),
                };
                context.console.out(&format!("fail  {name}  {}", redact::redact_remembered(&message)));
            }
        }
    }
    Ok(if failures == 0 { 0 } else { 1 })
}

// ---- arguments -----------------------------------------------------------------------------------

/// Parsed arguments: the verb, positional values and --options. Every option must be consumed by the command; done
/// reports anything left over, so a mistyped option is refused rather than ignored.
pub struct Arguments {
    verb: String,
    positional: Vec<String>,
    /// Option names in the order first given, with their values.
    options: Vec<(String, Vec<Option<String>>)>,
    consumed: HashSet<String>,
}

impl Arguments {
    pub fn parse(args: &[String]) -> Arguments {
        let mut parsed = Arguments { verb: "help".into(), positional: Vec::new(), options: Vec::new(), consumed: HashSet::new() };
        if args.is_empty() {
            return parsed;
        }
        parsed.verb = args[0].clone();
        let mut index = 1;
        while index < args.len() {
            let arg = &args[index];
            if arg.starts_with("--") && arg.chars().count() > 2 {
                let mut name = arg[2..].to_string();
                let mut value = None;
                if let Some(equals) = name.find('=') {
                    value = Some(name[equals + 1..].to_string());
                    name.truncate(equals);
                } else if index + 1 < args.len() && !args[index + 1].starts_with("--") && !is_flag(&name) {
                    index += 1;
                    value = Some(args[index].clone());
                }
                match parsed.options.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, values)) => values.push(value),
                    None => parsed.options.push((name, vec![value])),
                }
            } else {
                parsed.positional.push(arg.clone());
            }
            index += 1;
        }
        parsed
    }

    fn values_of(&self, name: &str) -> Option<&Vec<Option<String>>> {
        self.options.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    fn positional(&self, index: usize, what: &str) -> Result<String, Failure> {
        self.positional.get(index).cloned().ok_or_else(|| usage(format!("Missing {what}.")))
    }

    fn all_positional(&self, from: usize) -> Vec<String> {
        self.positional.iter().skip(from).cloned().collect()
    }

    fn flag(&mut self, name: &str) -> Result<bool, Failure> {
        self.consumed.insert(name.to_string());
        match self.values_of(name) {
            None => Ok(false),
            Some(values) if values.len() > 1 || values[0].is_some() => Err(usage(format!("--{name} takes no value and is given once."))),
            Some(_) => Ok(true),
        }
    }

    fn value(&mut self, name: &str) -> Result<Option<String>, Failure> {
        self.consumed.insert(name.to_string());
        match self.values_of(name) {
            None => Ok(None),
            Some(values) if values.len() > 1 => Err(usage(format!("--{name} is given more than once."))),
            Some(values) => match &values[0] {
                Some(value) if !value.is_empty() => Ok(Some(value.clone())),
                _ => Err(usage(format!("--{name} needs a value."))),
            },
        }
    }

    fn required(&mut self, name: &str) -> Result<String, Failure> {
        self.value(name)?.ok_or_else(|| usage(format!("--{name} is required.")))
    }

    fn values(&mut self, name: &str) -> Result<Vec<String>, Failure> {
        self.consumed.insert(name.to_string());
        match self.values_of(name) {
            None => Ok(Vec::new()),
            Some(values) => values
                .iter()
                .map(|value| match value {
                    Some(given) if !given.is_empty() => Ok(given.clone()),
                    _ => Err(usage(format!("--{name} needs a value."))),
                })
                .collect(),
        }
    }

    /// Refuses extra positional values and any option the command did not read.
    fn done(&self, positional_count: usize) -> Result<(), Failure> {
        if self.positional.len() > positional_count {
            return Err(usage(format!("Unexpected argument {}.", self.positional[positional_count])));
        }
        if let Some((unknown, _)) = self.options.iter().find(|(name, _)| !self.consumed.contains(name)) {
            return Err(usage(format!("Unknown option --{unknown}.")));
        }
        Ok(())
    }
}

// Options that never take a value, so a following positional argument is not swallowed.
fn is_flag(name: &str) -> bool {
    matches!(name, "api-key" | "missing" | "read-only" | "replace")
}

// ---- the config file -----------------------------------------------------------------------------

/// Reads and edits the config file for the setup commands. Only the named environment changes; every other
/// environment and every other setting is kept exactly as parsed. A file with comments is refused rather than
/// rewritten without them.
pub struct ConfigEditor {
    pub path: String,
}

impl ConfigEditor {
    /// The environments as the server reads them, validated.
    pub fn environments(&self) -> Result<Vec<(String, ConnectionSpec)>, Fault> {
        config::load(&self.path)
    }

    /// Adds an environment, or replaces it when replace is set. Returns the spec as the server will read it.
    pub fn add(&self, name: &str, environment: Object, replace: bool) -> Result<ConnectionSpec, Fault> {
        let mut root = self.load_for_edit()?;
        let key = self.environments_key(&mut root, true)?.expect("created");
        let environments = root.get_mut(&key).and_then(Value::as_object_mut).expect("an object");
        if environments.contains_key(name) && !replace {
            return Err(Fault::tool("CONNECTION_CONFIG", format!("Environment {name} already exists in {}. Use --replace to change it.", self.path)));
        }
        // Checked before anything is written: the new entry must read back as a valid environment.
        let spec = config::read_single_spec(&Value::Object(environment.clone()))
            .map_err(|error| Fault::tool("CONNECTION_CONFIG", format!("Environment {name} is not valid: {}", error.0)))?;
        spec.validate(name)?;
        environments.insert(name, Value::Object(environment));
        self.save(&root)?;
        Ok(spec)
    }

    /// Removes an environment. Returns false when it was not there.
    pub fn remove(&self, name: &str) -> Result<bool, Fault> {
        if !std::path::Path::new(&self.path).is_file() {
            return Ok(false);
        }
        let mut root = self.load_for_edit()?;
        let Some(key) = self.environments_key(&mut root, false)? else { return Ok(false) };
        let environments = root.get_mut(&key).and_then(Value::as_object_mut).expect("an object");
        if environments.remove(name).is_none() {
            return Ok(false);
        }
        self.save(&root)?;
        Ok(true)
    }

    // The server matches property names without regard to case, so a hand-written "Environments" is the same
    // setting: edit that key rather than adding a second one the server would not read.
    fn environments_key(&self, root: &mut Object, create: bool) -> Result<Option<String>, Fault> {
        let keys: Vec<String> = root.keys().filter(|key| key.eq_ignore_ascii_case("environments")).cloned().collect();
        if keys.len() > 1 {
            return Err(Fault::tool("CONNECTION_CONFIG", format!("{} has more than one environments key ({}). Keep one.", self.path, keys.join(", "))));
        }
        let Some(key) = keys.into_iter().next() else {
            if !create {
                return Ok(None);
            }
            root.insert("environments", Value::Object(Object::new()));
            return Ok(Some("environments".into()));
        };
        match root.get(&key) {
            Some(Value::Object(_)) => Ok(Some(key)),
            _ => Err(Fault::tool("CONNECTION_CONFIG", format!("{key} in {} must be an object of named environments.", self.path))),
        }
    }

    fn load_for_edit(&self) -> Result<Object, Fault> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Object::new()),
            Err(error) => return Err(Fault::io(&error)),
        };
        let text = config::decode_text(&bytes);
        match json::parse(&text) {
            Ok(Value::Object(root)) => Ok(root),
            Ok(_) => Err(Fault::tool("CONNECTION_CONFIG", format!("{} must hold one JSON object.", self.path))),
            Err(_) => {
                // Distinguish a file with comments (valid for the server, not rewritable without losing them) from a broken one.
                if let Err(error) = json::parse_lenient(&text) {
                    return Err(Fault::tool("CONNECTION_CONFIG", format!("{} is not valid: {}", self.path, error.0)));
                }
                Err(Fault::tool(
                    "CONNECTION_CONFIG",
                    format!("{} has comments or trailing commas. Edit it by hand, or remove them so the setup commands can edit it.", self.path),
                ))
            }
        }
    }

    // Written to a temporary file in the same folder and moved over the original, so a failed write leaves the old file.
    fn save(&self, root: &Object) -> Result<(), Fault> {
        let full = std::path::absolute(&self.path).map_err(|e| Fault::io(&e))?;
        let folder = full.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        std::fs::create_dir_all(&folder).map_err(|e| Fault::io(&e))?;
        let file_name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let temporary = folder.join(format!("{file_name}.{}.tmp", crate::journal::guid_n()));
        // Relaxed escaping keeps non-ASCII text and characters such as & and ' readable for people who edit the file.
        let text = format!("{}\r\n", Value::Object(root.clone()).to_indented(Encoder::Relaxed));
        let result = std::fs::write(&temporary, text.as_bytes()).and_then(|_| std::fs::rename(&temporary, &full));
        if temporary.exists() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map_err(|e| Fault::io(&e))
    }
}

// ---- the real console ----------------------------------------------------------------------------

/// The real console. A terminal hides secrets as they are typed. When input is redirected (a script piping values
/// in), each prompt reads one line from standard input instead, and the prompt goes to standard error.
pub struct SystemConsole;

impl SetupConsole for SystemConsole {
    fn out(&mut self, line: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(newlines(line).as_bytes());
        let _ = out.flush();
    }

    fn err(&mut self, line: &str) {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(newlines(line).as_bytes());
        let _ = err.flush();
    }

    fn read_line(&mut self, prompt: &str) -> Result<String, Fault> {
        prompt_on_stderr(prompt);
        let ended = || Fault::tool("INPUT_ENDED", format!("Input ended before {} was given.", prompt.trim_end_matches([' ', ':'])));
        if console::input_is_console() {
            let mut line = String::new();
            return match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => Err(ended()),
                Ok(_) => Ok(line.trim_end_matches('\n').trim_end_matches('\r').to_string()),
            };
        }
        let line = read_redirected_line(&mut std::io::stdin().lock(), &AFTER_CR).ok_or_else(ended)?;
        Ok(console::decode_input(&line))
    }

    fn read_secret(&mut self, prompt: &str) -> Result<String, Fault> {
        if !console::input_is_console() {
            return self.read_line(prompt);
        }
        prompt_on_stderr(prompt);
        let typed = console::read_hidden();
        let _ = std::io::stderr().write_all(b"\r\n");
        typed.ok_or_else(|| Fault::tool("CANCELLED", "Canceled. Nothing was stored for this entry."))
    }
}

// Whether the last redirected line ended at CR, so a LF that follows belongs to it.
static AFTER_CR: AtomicBool = AtomicBool::new(false);

/// Console.ReadLine on redirected input: a line ends at CR, LF or CRLF. None when the input ended with nothing on it.
fn read_redirected_line(input: &mut dyn std::io::BufRead, after_cr: &AtomicBool) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let byte = match input.fill_buf() {
            Ok([byte, ..]) => *byte,
            _ => return if line.is_empty() { None } else { Some(line) },
        };
        input.consume(1);
        if byte == b'\n' && after_cr.swap(false, Ordering::Relaxed) && line.is_empty() {
            continue;
        }
        after_cr.store(byte == b'\r', Ordering::Relaxed);
        if matches!(byte, b'\r' | b'\n') {
            return Some(line);
        }
        line.push(byte);
    }
}

/// Console.WriteLine on Windows: the text as it is (the usage text keeps its LF line ends), then CRLF.
fn newlines(text: &str) -> String {
    format!("{text}\r\n")
}

fn prompt_on_stderr(prompt: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(prompt.as_bytes());
    let _ = err.flush();
}

#[cfg(windows)]
mod console {
    use windows_sys::Win32::Globalization::{CP_UTF8, MultiByteToWideChar};
    use windows_sys::Win32::System::Console::GetConsoleCP;

    /// Redirected input is text in the console's input code page (Console.InputEncoding), or UTF-8 without a console.
    pub fn decode_input(bytes: &[u8]) -> String {
        // SAFETY: GetConsoleCP only reads a setting.
        decode(bytes, unsafe { GetConsoleCP() })
    }

    pub fn decode(bytes: &[u8], code_page: u32) -> String {
        if code_page == 0 || code_page == CP_UTF8 || bytes.is_ascii() {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        // One byte never becomes more than two UTF-16 units.
        let mut wide = vec![0u16; bytes.len() * 2];
        // SAFETY: both buffers are live and their lengths are given.
        let length = unsafe { MultiByteToWideChar(code_page, 0, bytes.as_ptr(), bytes.len() as i32, wide.as_mut_ptr(), wide.len() as i32) };
        if length <= 0 { String::from_utf8_lossy(bytes).into_owned() } else { String::from_utf16_lossy(&wide[..length as usize]) }
    }

    use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE};

    pub fn input_is_console() -> bool {
        let mut mode = 0;
        // SAFETY: GetStdHandle and GetConsoleMode only read the process's standard input handle state.
        unsafe { GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut mode) != 0 }
    }

    /// Console.ReadKey(intercept: true) until Enter: Backspace removes a character, Escape cancels (None), and control
    /// characters are ignored. Nothing is echoed.
    pub fn read_hidden() -> Option<String> {
        let mut typed: Vec<u16> = Vec::new();
        // SAFETY: the standard input handle is a console (checked by the caller); each record is read into a local.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            loop {
                let mut record: INPUT_RECORD = std::mem::zeroed();
                let mut read = 0u32;
                if ReadConsoleInputW(handle, &mut record, 1, &mut read) == 0 || read == 0 {
                    return Some(String::from_utf16_lossy(&typed));
                }
                if record.EventType as u32 != KEY_EVENT as u32 {
                    continue;
                }
                let key = record.Event.KeyEvent;
                if key.bKeyDown == 0 {
                    continue;
                }
                let unit = key.uChar.UnicodeChar;
                match key.wVirtualKeyCode {
                    0x0D => return Some(String::from_utf16_lossy(&typed)),
                    0x08 => {
                        typed.pop();
                    }
                    0x1B => return None,
                    _ => {
                        if unit != 0 && !is_control(unit) {
                            typed.push(unit);
                        }
                    }
                }
            }
        }
    }

    /// char.IsControl for one UTF-16 unit.
    fn is_control(unit: u16) -> bool {
        unit < 0x20 || (0x7F..=0x9F).contains(&unit)
    }
}

#[cfg(not(windows))]
mod console {
    pub fn decode_input(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    use std::io::IsTerminal;

    pub fn input_is_console() -> bool {
        std::io::stdin().is_terminal()
    }

    pub fn read_hidden() -> Option<String> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok()?;
        Some(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

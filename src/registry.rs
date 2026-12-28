//! Environments from the config file plus those connected at run time. Credentials are resolved when an environment
//! is first used, kept only in memory, and never returned.

use crate::config::{self, AuthSpec, ConnectionSpec, ServerSettings};
use crate::creds;
use crate::dotnet_dict::OrdinalDict;
use crate::epicor::Epicor;
use crate::error::Fault;
use crate::ferry::{EpicorChannel, FerryService};
use crate::inlay::{EpicorInlayChannel, InlayManager};
use crate::journal::{ChangeGate, Journal};
use crate::json::{Object, Value};
use crate::redact;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

/// One session per environment: one sign-in, one journal and one change gate shared by every product module.
pub struct Session {
    pub manager: Arc<InlayManager>,
    pub ferry: Arc<FerryService>,
}

/// A session, or one being opened, with the entry it was opened from.
struct Opened {
    spec: ConnectionSpec,
    cell: Arc<OnceCell<Arc<Session>>>,
}

type Environment = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct Registry {
    pub settings: ServerSettings,
    environment: Environment,
    /// Connected in this session, listed in the order 1.0.1's ConcurrentDictionary gave.
    connected: Mutex<OrdinalDict<ConnectionSpec>>,
    sessions: Mutex<HashMap<String, Opened>>,
    // Kept per environment name, outside the session, so reconnecting cannot start a second change beside one in flight.
    gates: Mutex<HashMap<String, ChangeGate>>,
}

impl Registry {
    pub fn new(settings: ServerSettings) -> Self {
        Self::with_environment(settings, Arc::new(|name: &str| std::env::var(name).ok()))
    }

    pub fn with_environment(settings: ServerSettings, environment: Environment) -> Self {
        Registry { settings, environment, connected: Mutex::new(OrdinalDict::new()), sessions: Mutex::new(HashMap::new()), gates: Mutex::new(HashMap::new()) }
    }

    pub fn list(&self) -> Result<Vec<Value>, Fault> {
        let from_file = config::load(&self.settings.config_path)?;
        let connected = self.connected.lock().unwrap();
        let mut rows: Vec<Value> = from_file
            .iter()
            .filter(|(name, _)| !connected.contains_key(name))
            .map(|(name, spec)| describe(name, spec, "config"))
            .collect();
        rows.extend(connected.iter().map(|(name, spec)| describe(name, spec, "connected")));
        Ok(rows)
    }

    pub fn connect(&self, name: &str, spec: ConnectionSpec) -> Result<Value, Fault> {
        spec.validate(name)?;
        // Both under the sessions lock, taken first as in current(): a call in between cannot open a session that is then dropped.
        let mut sessions = self.sessions.lock().unwrap();
        self.connected.lock().unwrap().insert(name, spec.clone());
        sessions.remove(name);
        Ok(describe(name, &spec, "connected"))
    }

    pub fn disconnect(&self, name: &str) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        let removed = self.connected.lock().unwrap().remove(name);
        sessions.remove(name);
        removed
    }

    pub async fn manager(&self, name: &str, for_change: bool, ct: &CancellationToken) -> Result<Arc<InlayManager>, Fault> {
        Ok(self.session(name, for_change, ct).await?.manager.clone())
    }

    pub async fn ferry(&self, name: &str, for_change: bool, ct: &CancellationToken) -> Result<Arc<FerryService>, Fault> {
        Ok(self.session(name, for_change, ct).await?.ferry.clone())
    }

    async fn session(&self, name: &str, for_change: bool, ct: &CancellationToken) -> Result<Arc<Session>, Fault> {
        let (spec, cell) = self.current(name)?;
        // Checked before credentials are resolved, so a refused change never touches the network.
        if for_change && (spec.read_only || self.settings.read_only) {
            return Err(Fault::tool(
                "READ_ONLY",
                format!("Environment {name} is read-only{}. Nothing was changed.", if self.settings.read_only { " (FERRY_MCP_READ_ONLY=1)" } else { "" }),
            ));
        }
        // After a failure the cell stays, empty: a call already waiting for it, or the next one, opens the session in it.
        cell.get_or_try_init(|| self.open(name, &spec, ct)).await.cloned()
    }

    /// The entry as it is now, and the session opened from it. After an edit the next call opens a new session with a new
    /// sign-in, so no call uses an address, company or sign-in other than the one listed. Calls already running keep the
    /// session they started with. The entry is read under the lock, so two calls cannot swap an old session back in.
    fn current(&self, name: &str) -> Result<(ConnectionSpec, Arc<OnceCell<Arc<Session>>>), Fault> {
        let mut sessions = self.sessions.lock().unwrap();
        let spec = match self.find(name) {
            Ok(Some(spec)) => spec,
            Ok(None) => {
                sessions.remove(name);
                return Err(Fault::tool("UNKNOWN_ENVIRONMENT", format!("Unknown environment {name}. Call epicor_environments, or epicor_connect to add it.")));
            }
            Err(error) => return Err(error),
        };
        // readOnly is checked on every call and is not part of the connection.
        let connection = ConnectionSpec { read_only: false, ..spec.clone() };
        if sessions.get(name).is_none_or(|opened| opened.spec != connection) {
            sessions.insert(name.to_string(), Opened { spec: connection, cell: Arc::new(OnceCell::new()) });
        }
        Ok((spec, sessions[name].cell.clone()))
    }

    async fn open(&self, name: &str, spec: &ConnectionSpec, ct: &CancellationToken) -> Result<Arc<Session>, Fault> {
        let environment = self.environment.clone();
        let lookup = move |variable: &str| environment(variable);
        let credentials = creds::resolve(&spec.authentication(), &lookup, ct).await?;
        redact::remember(&credentials);
        let epicor = Arc::new(Epicor {
            base: spec.application_base()?,
            company: spec.company.clone().unwrap_or_default(),
            plant: spec.plant.clone(),
            credentials,
        });
        let journal = Arc::new(Journal { directory: std::path::PathBuf::from(&self.settings.state_directory).join("journal").join(safe_name(name)) });
        let gate = self.gates.lock().unwrap().entry(name.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone();
        let ferry = Arc::new(FerryService::new(
            Arc::new(EpicorChannel { epicor: epicor.clone(), library: spec.ferry_library_name() }),
            journal.clone(),
            gate.clone(),
        ));
        let channel = Arc::new(EpicorInlayChannel::new(epicor, spec.library_name(), Some(ferry.clone())));
        let manager = Arc::new(InlayManager::new(channel, journal, gate, Some(ferry.clone())));
        Ok(Arc::new(Session { manager, ferry }))
    }

    fn find(&self, name: &str) -> Result<Option<ConnectionSpec>, Fault> {
        if let Some(spec) = self.connected.lock().unwrap().get(name) {
            return Ok(Some(spec.clone()));
        }
        Ok(config::load(&self.settings.config_path)?.into_iter().find(|(n, _)| n == name).map(|(_, spec)| spec))
    }
}

pub fn describe(name: &str, spec: &ConnectionSpec, source: &str) -> Value {
    let mut row = Object::new();
    row.insert("name", Value::str(name));
    row.insert("source", Value::str(source));
    row.insert("baseUrl", Value::opt_str(spec.base_url.as_deref()));
    row.insert("company", Value::opt_str(spec.company.as_deref()));
    row.insert("plant", Value::opt_str(spec.plant.as_deref()));
    row.insert("library", Value::str(spec.library_name()));
    row.insert("ferryLibrary", Value::str(spec.ferry_library_name()));
    row.insert("readOnly", Value::Bool(spec.read_only));
    row.insert("auth", describe_auth(&spec.authentication()));
    Value::Object(row)
}

fn describe_auth(auth: &AuthSpec) -> Value {
    let mut row = Object::new();
    row.insert("type", Value::str(auth.kind.lower()));
    row.insert("username", Value::opt_str(auth.username.as_deref()));
    row.insert("usernameEnv", Value::opt_str(auth.username_env.as_deref()));
    row.insert("credentialTarget", Value::opt_str(auth.target.as_deref()));
    row.insert("apiKey", Value::Bool(auth.api_key.is_some() || auth.api_key_env.is_some() || auth.api_key_target.is_some()));
    row.insert("program", Value::opt_str(auth.program().as_deref()));
    Value::Object(row)
}

/// Letters, digits, '.', '-' and '_' are kept; anything else becomes '_' per UTF-16 unit, as the C# server did.
pub fn safe_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_alphabetic() || c.is_numeric() || matches!(c, '.' | '-' | '_') {
            out.push(c);
        } else if (c as u32) > 0xFFFF {
            out.push_str("__");
        } else {
            out.push('_');
        }
    }
    out
}

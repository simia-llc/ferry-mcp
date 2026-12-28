//! ferry-mcp: the MCP server for Ferry providers and Inlay apps in Epicor Kinetic, and its setup commands.

mod config;
mod creds;
mod datasets;
mod dotnet_dict;
mod epicor;
mod error;
mod escape_table;
mod ferry;
mod inlay;
mod journal;
mod json;
mod mcp;
mod redact;
mod registry;
mod setup;
mod tools;
mod transfers;

use crate::error::Fault;
use crate::json::Value;
use crate::registry::Registry;
use tokio_util::sync::CancellationToken;

fn main() {
    // A panic's own message can quote the text it failed on, so standard error gets only the place.
    std::panic::set_hook(Box::new(|info| {
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        eprintln!("ferry-mcp: internal error at {place}");
    }));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("the async runtime starts");
    let code = runtime.block_on(async move {
        // With arguments, ferry-mcp is a setup command (login, env, check, ...). With none, it is the MCP server.
        if args.is_empty() {
            mcp::run(Registry::new(config::ServerSettings::from_environment())).await;
            0
        } else {
            setup_command(&args).await
        }
    });
    runtime.shutdown_background();
    std::process::exit(code);
}

async fn setup_command(args: &[String]) -> i32 {
    let settings = config::ServerSettings::from_environment();
    let cancel = CancellationToken::new();
    // Ctrl+C stops check cleanly between network calls. Every other command, including a prompt waiting for a
    // password, ends at once on Ctrl+C as usual: nothing is half-written, because each entry is stored in one call.
    if args[0] == "check" {
        let token = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                token.cancel();
            }
        });
    }
    let registry = Registry::new(settings.clone());
    let probe = |name: String, ct: CancellationToken| -> ferry::BoxFuture<'_, Result<String, Fault>> {
        let registry = &registry;
        Box::pin(async move {
            let ferry = registry.ferry(&name, false, &ct).await?;
            let providers = ferry.providers(false, &ct).await?;
            let count = providers.get("providers").and_then(Value::as_array).map_or(0, Vec::len);
            let errors = providers.get("errors").and_then(Value::as_array).map_or(0, Vec::len);
            Ok(format!(
                "{count} Ferry providers{}",
                if errors == 0 { String::new() } else { format!(", {errors} discovery errors (see ferry_providers)") }
            ))
        })
    };
    let store = creds::WindowsCredentialStore;
    let mut console = setup::SystemConsole;
    let mut context = setup::Context {
        config: setup::ConfigEditor { path: settings.config_path.clone() },
        store: &store,
        console: &mut console,
        probe: &probe,
        version: mcp::VERSION,
    };
    setup::run(args, &mut context, &cancel).await
}

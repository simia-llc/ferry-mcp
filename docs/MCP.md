# Ferry MCP server

`ferry-mcp` lets an AI agent work with Ferry and Inlay in an Epicor Kinetic environment over the Model Context Protocol.
It is one executable that talks to the agent over stdio and to Kinetic over REST v2, with its own sign-in.
It needs no browser.
Source: this repository.

[Inlay](https://github.com/simia-llc/Inlay) is a separate product that hosts web apps inside Kinetic.
The `inlay_*` tools need Inlay installed in the environment.
The Ferry tools work without it.

The [Ferry MCP skill](../skills/ferry-mcp/SKILL.md) teaches an agent to install, configure and operate this server.

## Install from the release package

Each release has a package for 64-bit Windows, `ferry-mcp-<version>-win-x64.zip`, with a `.sha256` file.
Download both from the [Simia download page](https://simia-llc.ai/download/).
The version of this source is in `Cargo.toml`.
It holds `ferry-mcp.exe`, an install guide, this guide as `GUIDE.md`, a sample configuration, the license and notices, the third-party notices, a changelog and `SHA256SUMS.txt`.
The executable is written in Rust and carries what it needs, so nothing else has to be installed.

1. Extract the package to a folder that stays in place.
2. Add an environment with `ferry-mcp env add`, as shown in [Setup commands](#setup-commands).
3. Store the sign-ins with `ferry-mcp login --missing`.
4. Run `ferry-mcp check`.
5. Register `ferry-mcp.exe` with your MCP client as a stdio server, with no arguments. The package guide gives the lines for common MCP clients.

## Build and run

```
publish.cmd <folder>                              one native ferry-mcp.exe for 64-bit Windows
python package.py <folder>                        the release package for 64-bit Windows
```

Run them from the repository root.
Both need the Rust toolchain for `x86_64-pc-windows-msvc`.
They also need the Visual Studio C++ build tools, the "Desktop development with C++" workload.
Those tools bring the linker and the Windows SDK.
`package.py` needs Python 3.11 or later and the `rust-docs` component of the toolchain.
`ferry-mcp` is published only for 64-bit Windows (`win-x64`).
Its sign-in storage (Windows Credential Manager) and setup commands work only on Windows.
Set `CARGO` to a cargo executable when it is not on the path.
Set `CARGO_TARGET_DIR` to keep the build output in another folder.
If the build fails, `publish.cmd` copies nothing.

`package.py` builds the release package from `publish.cmd` output.
It adds the guides, notices and sample configuration from `package/`.
`third_party_notices.py` generates `THIRD-PARTY-NOTICES.md`.
It lists the packages that `Cargo.lock` compiles in and the Rust standard library.
The version comes from `Cargo.toml`.
`--sign-command "<command>"` signs the executable before it is zipped.
`{file}` in the command is replaced with the path of the executable.
Without that option the package is unsigned.

Register the executable with your MCP client as a stdio server.
It logs only to stderr.
Stdout carries the protocol.

## Environments

Environments come from a config file, or from `epicor_connect` for the current session only.

- Config file: `FERRY_MCP_CONFIG`, else `~/.ferry/mcp.json`.
- Local state (the change journal): `FERRY_MCP_STATE`, else `~/.ferry/mcp-state`.
- Server-wide read-only: `FERRY_MCP_READ_ONLY=1`.

The server also accepts a second set of names, listed under [Alternative names](#alternative-names).

```jsonc
{
  "environments": {
    "Test": {
      "baseUrl": "https://erp.example.com/ERP/",
      "company": "ACME",
      "plant": "MfgSys",
      "readOnly": false,
      "auth": { "type": "basic", "username": "agent", "passwordEnv": "ERP_PASSWORD", "apiKeyEnv": "ERP_API_KEY" }
    }
  }
}
```

- `library` (default `Inlay`) and `ferryLibrary` (default `Ferry`) name the Function libraries of the two products.
- REST v2 Function calls need an Epicor API key (`X-API-Key`). An administrator creates it in API Key Maintenance.
- If the API key has an access scope, the scope must allow the `Ferry` library. Add the `Inlay` library for the Inlay tools.
- A secret is given literally or as an environment variable name (`…Env`).
- A secret can also come from a Windows Credential Manager entry (`windowsCredential`), or from a command that prints `{type, username, password, token, apiKey}`.
- Credentials are resolved on first use and kept in memory. They are never returned, logged or journaled.
- Epicor can repeat a credential in an error, such as `Invalid API Key <value>`. Error text is cleaned before you see it. Any password, token or API key the connection sent shows as `<redacted>`. So does the value after `Invalid API Key`.
- An edit to a config entry applies on the next call, with a new sign-in. `epicor_environments` always shows the address the next call uses. A call that started before the edit, including one that was waiting for its turn, finishes on the old address.
- After such an edit, preview again: a plan reviewed before it is refused (`NOT_REVIEWED`), and `inlay_recover` cannot collect an earlier result. A change of `readOnly` alone keeps both.
- A password or key changed only in Windows Credential Manager, or by a credential command, is not noticed. Call `epicor_disconnect` for the environment, or restart the server. An `epicor_connect` environment hides the config entry of the same name until `epicor_disconnect`.
- `baseUrl` must name the server that answers. A redirect to another host or port, or from https to http, is refused (`REDIRECTED`) and nothing is sent there; the message names that server. A redirect on the same server, or from http to https on the same host, is followed. An IPv6 address with a zone (the part after `%`) is refused.

## Setup commands

With arguments, `ferry-mcp` runs a setup command instead of the server.
These commands edit the config file and Windows Credential Manager.
The config file itself then never holds a secret.

```
ferry-mcp env add Test --url https://erp.example.com/ERP/ --company ACME --plant MfgSys --login ferry/Test --api-key-login ferry/Test/api-key
ferry-mcp login --missing
ferry-mcp check
```

| Command | What it does |
|---|---|
| `ferry-mcp` | Runs the MCP server over stdio. An MCP client starts it this way. |
| `login <entry> [--user <name>]` | Stores a user name and password under `<entry>` in Windows Credential Manager. Asks for the user name when it is not given. |
| `login <entry> --api-key` | Stores an Epicor API key under `<entry>`. Do not combine it with `--user`. |
| `login --missing [--env <name>]` | Asks only for the entries the config uses that are not stored yet. An entry that several environments share is asked for once. |
| `logout <entry>` | Removes an entry. |
| `env list` | Lists the environments and whether each entry is stored. Never shows a secret. |
| `env add <name> --url <address> --company <id> --login <entry> [--api-key-login <entry>] [--plant <id>] [--library <id>] [--ferry-library <id>] [--read-only] [--replace]` | Adds an environment that signs in through Credential Manager. Refuses a name already present unless `--replace`. Suggests `login --missing --env <name>` when an entry is not stored. |
| `env remove <name>` | Removes an environment. Its Credential Manager entries are kept. |
| `check [<name> ...]` | Signs in to each environment and lists the Ferry providers, a read-only call. Checks every environment when no name is given. Exits with 1 if any environment fails. |
| `version` | Prints the `ferry-mcp` version. |
| `help` | Prints the command summary. |

- Secrets are typed without echo and are never printed. When standard input is redirected, each prompt reads one line from it, so a script can supply values.
- An empty user name, password or API key stores nothing for that entry.
- Entries are generic credentials for the current Windows user on this computer. They do not roam to other computers. `cmdkey /generic:<entry>` and the Control Panel show the same entries.
- `login --missing` refuses an entry that the config uses both as a sign-in and as an API key. Give them different names.
- If `login --missing` fails partway, it names the entries it already stored. Run it again for the rest.
- `env add` and `env remove` change only the named environment and keep everything else in the file. A config file with comments or trailing commas is valid for the server, but these commands do not rewrite it. Edit such a file by hand.
- `check` reports `ok` or `fail` for each environment, with the time taken. One failure does not stop the other checks.
- Ctrl+C or Esc at a prompt stores nothing for that entry. During `check`, Ctrl+C cancels the environment being checked and stops.
- Exit codes: 0 success, 1 a command failed (including `check` with no environments), 2 a usage mistake. `<command> --help` shows the help.

## Tools

| Group | Tools | What they do |
|---|---|---|
| Environments | `epicor_environments`, `epicor_connect`, `epicor_disconnect` | List, add or forget environments. `inlay_environments`, `inlay_connect` and `inlay_disconnect` remain as aliases. |
| Ferry discovery | `ferry_providers`, `ferry_describe`, `ferry_settings` | Providers visible to the user and the effect of each operation, the full descriptor of a provider, and the effective Ferry settings. |
| Ferry reads | `ferry_read` | Any operation whose effect is `read`: `stat`, `list`, byte ranges and provider reads. |
| Ferry changes | `ferry_change` | Any other operation that is not bound to a preview: owned state, publication, native change or execution. |
| Ferry reviewed changes | `ferry_preview`, `ferry_apply` | Efx and Bpm `copy` and `import`: preview, review the plan, apply it once. |
| Ferry transfers | `ferry_upload`, `ferry_download` | A local file to or from a provider location, in verified chunks, with progress. An interrupted upload resumes with its `requestId`. A download started with `resume` continues from the part it kept. An upload result lists how long each server step took, which shows where a slow upload spent its time. |
| Ferry multi-step work | `ferry_follow` | Repeats one operation, such as `io.advance` or `content.advance`, until a named result field says it finished, or reports a stall. |
| Inlay | `inlay_catalog`, `inlay_inspect`, `inlay_jobs`, `inlay_job`, `inlay_data_read`, `inlay_data_inspect`, `inlay_install`, `inlay_preview`, `inlay_apply`, `inlay_data_update`, `inlay_data_reconcile`, `inlay_recover` | Inlay application management. Packages over 8 MiB install through a Ferry upload. An install reply lists any manifest fields that Inlay ignored in `manifestWarnings`. A `delete` keeps the saved data of the app unless the preview sets `removeData: true`. The plan then shows `dataRemoval`, and the confirmation is `<appId> and its data`. An `activate` preview can set `menuPlacement` to `{"<entryId>": "<folder menu ID>"}` to put a new stable entry's menu item in that folder. Without it, new items go to Inlay's default folder. The plan must echo the placement exactly, or the apply is refused. Results over the direct Inlay budget arrive as encrypted files. `inlay_recover` collects one whose reply was lost. |

The Ferry tools are general.
Each provider publishes its operations and their effects.
The server therefore needs no change when a provider adds an operation.
Provider arguments are in each [provider guide](https://github.com/simia-llc/Ferry/blob/main/docs/PROVIDERS.md).

The Ferry host can build a library bundle itself.
Call `bundle.begin`, then `bundle.advance` until the bundle is ready, then `bundle.close`.
Use `ferry_change` and `ferry_follow` with plugin `host`.

## Safety

- **Reads and changes are separate tools.** `ferry_read` refuses any operation that can change something. The effect follows the same rules as the JavaScript SDK (`src/effects.mjs`). A known change is never treated as a read, whatever a descriptor says.
- **Reviewed plans.** `ferry_apply` and `inlay_apply` accept only a plan previewed in this session, and use it once. The product checks the plan again against current facts before it changes anything.
- **Lost replies.** A change can reach Kinetic while its reply is lost. The result is then `OUTCOME_UNKNOWN`. Nothing is retried automatically, and the message says what to check. A refusal from Ferry or Inlay, a sign-in refusal and a request that could not be encoded are known outcomes. When Ferry or Inlay answers that it cannot tell, the message says so and keeps the product's code. That is not a refusal either, whatever the code is.
- **One change at a time per environment**, across Ferry and Inlay.
- **Read-only switches** are checked before any sign-in, so a refused change never reaches the network.
- **Journal.** Every change is written to `<state>/journal/<environment>/` before it is sent, and again with its outcome. The journal holds no credentials. Each record is replaced as a whole, so a crash leaves the old record or the new one. A `.json.tmp` file beside a record is a newer one that did not take its place. When a successful change could not be recorded, the reply says so in `journalNote`.
- **Error text.** Error messages and details sent to the agent keep only allowed fields. They mask URLs, IP addresses, file paths, tokens, connection-string values and host names that end in a domain suffix. A machine name without a domain suffix is not masked.
- **Transfers.** Uploads check every chunk, the publication receipt and its transfer identity. An interrupted upload resumes with the same `requestId`. Downloads read through a snapshot and check every chunk and the whole-file SHA-256. The local file appears only after verification.

## Large Inlay results

Every Inlay request carries a fresh AES-256 key.
A result can be larger than the direct Inlay response budget.
The Inlay server then encrypts it with that key and stores it as a temporary FileStore file.
`ferry-mcp` downloads it through Ferry with the usual checks, decrypts it, and asks Inlay to delete it.
The encryption keeps the result of a user private while it sits in shared storage.
Keys are held in memory only and never written to disk.
`inlay_recover` therefore works only while the same server process runs and the environment's entry is unchanged.

The Inlay app operations (`query.read`, `report.render` and similar) are not exposed.
Agents read BAQs and reports through the Ferry Baq, Table, Reports and ReportStore providers instead.

## Verify a build

This repository holds the product source only.
`publish.cmd` gives the same bytes in any folder, from a checkout with LF line endings.
Compare the SHA-256 of the published `ferry-mcp.exe` with the unsigned SHA-256 in the README.
Use the same Rust version, Visual Studio C++ linker and Windows SDK that the README names.
A released executable is Authenticode-signed, so its SHA-256 differs from the unsigned build.
Compare a released executable with the signed SHA-256 in the README.

## Alternative names

The server also accepts these names. Use the names given earlier in this guide.

- Config file: `INLAY_MCP_CONFIG` is read when `FERRY_MCP_CONFIG` is not set. When `~/.ferry/mcp.json` does not exist and `~/.inlay/mcp.json` does, the server uses `~/.inlay/mcp.json`.
- Local state: `INLAY_MCP_STATE` is read when `FERRY_MCP_STATE` is not set.
- Server-wide read-only: `INLAY_MCP_READ_ONLY=1` also refuses every change.
- Tools: `inlay_environments`, `inlay_connect` and `inlay_disconnect` are aliases of the `epicor_*` tools. `inlay_connect` takes the same arguments as `epicor_connect`, `ferryLibrary` included.

Epicor is a trademark or registered trademark of Epicor Software Corporation registered in the United States and other countries. Kinetic is a brand of Epicor Software Corporation. Simia is independent and not affiliated with Epicor.

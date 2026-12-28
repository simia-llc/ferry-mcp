---
name: ferry-mcp
description: Use the Ferry MCP server (ferry-mcp) from an AI agent with Ferry providers and Inlay apps in an Epicor Kinetic environment. It covers installing and registering ferry-mcp, environments and sign-ins, and the ferry and inlay tools. It also covers the read, change, preview and apply flow, and what to do after an uncertain result. Use it whenever an agent works with Epicor data through ferry-mcp tools.
---

# Ferry MCP server

`ferry-mcp` lets an AI agent work with Ferry and Inlay in an Epicor Kinetic environment.
It speaks the Model Context Protocol over stdio.
It calls Kinetic over REST v2 with its own sign-in.
It needs no browser.

## Install and register

`ferry-mcp` is one native Windows executable.
It needs nothing else installed.
Each release has a package for 64-bit Windows, `ferry-mcp-<version>-win-x64.zip`.
Check it against its `.sha256` file and extract it to a folder that stays in place.
The package holds the executable, an install guide, a sample configuration and `SHA256SUMS.txt`.
Register it with your MCP client as a stdio server with no arguments.
The command is the full path to `ferry-mcp.exe`. Use the client's own command or settings file to add it.
It writes logs to stderr only, because stdout carries the protocol.

An MCP client starts the server once per session.
After you install a new version, restart the server in each client session that should use it.

## Configure environments and sign-ins

Environments live in a config file.
The default file is `~/.ferry/mcp.json`.
Set `FERRY_MCP_CONFIG` to use another file.

```text
ferry-mcp env add Test --url https://erp.example.com/ERP/ --company ACME --login ferry/Test --api-key-login ferry/Test/api-key
ferry-mcp login ferry/Test --user agent
ferry-mcp login ferry/Test/api-key --api-key
ferry-mcp check Test
```

- `env add` records the server address, company and the names of the stored sign-ins.
- `login` stores a user name and password, or an API key, in Windows Credential Manager for the current Windows user.
- `login --missing` asks only for sign-ins the config names but has not stored yet.
- `check` signs in and makes one read-only Ferry call per environment.
- Add `--read-only` to an environment that must never change.
  Set `FERRY_MCP_READ_ONLY=1` to make the whole server read-only.
- An edit to an environment applies on the next call. Preview again after it, because plans reviewed before the edit are refused.
- After a stored sign-in changes, call `epicor_disconnect` for the environment or restart the server.
- `REDIRECTED` means the address sends requests to another server. Nothing was sent there. Ask the person before you use the server it names.

REST v2 Function calls need an Epicor API key.
If the key has an access scope, the scope must allow the `Ferry` library, and `Inlay` for the Inlay tools.
Secrets are never printed, logged, journaled or returned to the agent.
An agent never asks for a password.
A person runs `ferry-mcp login` themselves.

## Tools

| Group | Tools |
|---|---|
| Environments | `epicor_environments`, `epicor_connect`, `epicor_disconnect` |
| Ferry discovery | `ferry_providers`, `ferry_describe`, `ferry_settings` |
| Ferry reads | `ferry_read` (only operations whose effect is read) |
| Ferry changes | `ferry_change` (any other operation not bound to a preview) |
| Ferry reviewed changes | `ferry_preview`, `ferry_apply` (Function library and BPM copy and import) |
| Ferry transfers | `ferry_upload`, `ferry_download`, `ferry_follow` |
| Inlay | `inlay_catalog`, `inlay_inspect`, `inlay_jobs`, `inlay_job`, `inlay_data_read`, `inlay_data_inspect`, `inlay_install`, `inlay_preview`, `inlay_apply`, `inlay_data_update`, `inlay_data_reconcile`, `inlay_recover` |

Always pass `env`.
Start with `ferry_providers` to see which providers the signed-in user can reach.
Then use `ferry_describe` for the exact operations and arguments of one provider.
Each provider declares what every operation can change.
The server follows that declaration, so new provider operations need no server change.

## Work safely

1. Read before you change.
   Use `ferry_read` to find the exact location, revision and digest that a change needs.
2. Make one change at a time per environment.
3. Pass a fresh `operationId` with each change.
   Keep it until the change is settled.
4. For a reviewed change, call `ferry_preview` or `inlay_preview` first.
   Show the plan to the person.
   Then call `ferry_apply` or `inlay_apply` with the returned plan digest or handle.
   A plan applies once, in the same session, and the product checks it again before it changes anything.
5. When a preview reports `confirmRequired`, ask the person to type the confirmation text.
   Pass exactly that text to the apply call.
   Rolling an Inlay app back to an older version always needs this confirmation.
   Deleting an Inlay app keeps its saved data.
   Set `removeData: true` on the delete preview only when the person asks to remove the data too.
   The confirmation then becomes `<appId> and its data`.
   To put a new app's menu item in a chosen folder, set `menuPlacement` on the activate preview.
   Use the folder the person names, and never guess one.
6. Read the result back.
   A receipt with phase `verified` means the server observed the requested state.

## After an uncertain result

`OUTCOME_UNKNOWN` means the change may have reached Kinetic but the reply was lost.
Nothing is retried automatically.
An error that says the product reported the outcome as uncertain needs the same care, whatever its code is.

1. Do not send the change again.
2. Read the target, or the provider operation status for the same `operationId`.
3. Decide the next step from what you read.

Every change is journaled locally before it is sent and again with its outcome.
The journal lives in `~/.ferry/mcp-state` unless `FERRY_MCP_STATE` names another folder.

## Files

`ferry_upload` and `ferry_download` check every chunk and the whole-file SHA-256.
The local file appears only after verification.
An interrupted upload resumes with the same `requestId`.
A download resumes when you pass `resume`.

## Permissions

Every call runs as the signed-in user.
Native Epicor permissions decide what that user can read or change.
The server adds no rights and bypasses none.
Test with the user who will run the agent, not only with an administrator.

Epicor is a trademark or registered trademark of Epicor Software Corporation registered in the United States and other countries. Kinetic is a brand of Epicor Software Corporation. Simia is independent and not affiliated with Epicor.

# Ferry MCP server

`ferry-mcp.exe` lets an AI agent work with Ferry and Inlay in an Epicor Kinetic environment over the Model Context Protocol (MCP).
It is one native Windows executable for 64-bit Windows, written in Rust.
It needs nothing else installed and no browser.
It talks to the agent over standard input and output, and to Epicor over REST v2 with its own sign-in.

## Download

This package is `ferry-mcp-1.1.2-win-x64.zip`, from the [Simia download page](https://simia-llc.ai/download/).
The page also has `ferry-mcp-1.1.2-win-x64.zip.sha256`.
Check the ZIP against it before you extract it.

## What is in this package

| File | Purpose |
|---|---|
| `ferry-mcp.exe` | The server and its setup commands |
| `mcp.sample.json` | An example configuration with one placeholder environment |
| `README.md` | This install guide |
| `GUIDE.md` | The full guide: configuration, setup commands, tools and safety rules |
| `LICENSE`, `NOTICE.md` | Apache License 2.0 and the notice |
| `THIRD-PARTY-NOTICES.md` | The Rust standard library and packages compiled into the executable, with their licenses |
| `CHANGELOG.md` | Changes between releases |
| `SHA256SUMS.txt` | SHA-256 of each file in the package |

## Install

1. Extract the package to a folder that stays in place, for example `%LOCALAPPDATA%\Programs\ferry-mcp`.
2. Check the files against `SHA256SUMS.txt`.
3. Add an environment.
   The setup commands store sign-ins in Windows Credential Manager, so the configuration file never holds a secret.

   ```
   ferry-mcp env add Test --url https://erp.example.com/ERP --company ACME --login ferry/Test --api-key-login ferry/Test/api-key
   ferry-mcp login --missing
   ferry-mcp check
   ```

   `login --missing` asks for each sign-in that is not stored yet.
   `check` signs in and lists the Ferry providers, which is a read-only call.
4. Register the server with your MCP client as a standard input and output (stdio) server.
   The command is the full path to `ferry-mcp.exe` in the folder from step 1, with no arguments.
   Use the client's own command or settings file to add it. Name the server `ferry`.
5. Restart the client so it starts the server.

## Configuration

The configuration file is `~/.ferry/mcp.json`, or the file named by `FERRY_MCP_CONFIG`.
`ferry-mcp env add` and `env remove` edit it.
`mcp.sample.json` shows the shape that `env add` writes.
Replace the placeholder values before you use it.

The change journal is in `~/.ferry/mcp-state`, or the folder named by `FERRY_MCP_STATE`.
Set `FERRY_MCP_READ_ONLY=1` to refuse every change for all environments.

## Requirements

- 64-bit Windows.
- An Epicor Kinetic environment with Ferry installed, and Inlay for the Inlay tools.
- An Epicor user and an Epicor API key for REST v2 Function calls.

## More information

Run `ferry-mcp help` for the setup commands.
`GUIDE.md` in this package is the full guide.

Epicor is a trademark or registered trademark of Epicor Software Corporation registered in the United States and other countries. Kinetic is a brand of Epicor Software Corporation. Simia is independent and not affiliated with Epicor.

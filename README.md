# Ferry MCP server

`ferry-mcp` lets an AI agent work with Ferry and Inlay in an Epicor Kinetic environment over the Model Context Protocol (MCP).
It is one native executable for 64-bit Windows, written in Rust.
It needs nothing else installed and no browser.
It talks to the agent over standard input and output, and to Epicor over REST v2 with its own sign-in.

## What it does

- Lists and describes the Ferry providers installed in an environment.
- Reads, uploads and downloads files through Ferry, in verified chunks that resume after an interruption.
- Previews an Efx or Bpm copy or import, and applies only the plan that was reviewed.
- Installs, activates, repairs and deletes Inlay apps through Inlay's own reviewed plans.
- Journals every change locally and never retries one automatically.

The [guide](docs/MCP.md) explains every tool, the configuration and the safety rules.
The [agent skill](skills/ferry-mcp/SKILL.md) teaches an AI agent to install, configure and operate the server.

## Install a release

Download `ferry-mcp-1.1.2-win-x64.zip` from the [Simia download page](https://simia-llc.ai/download/). Check it against its `.sha256` file, and follow its `README.md`.
In short:

```text
ferry-mcp env add Test --url https://erp.example.com/ERP --company ACME --login ferry/Test --api-key-login ferry/Test/api-key
ferry-mcp login --missing
ferry-mcp check
```

Then register `ferry-mcp.exe` with your MCP client as a standard input and output (stdio) server.
The command is the full path to the executable, with no arguments.

## Build from source

You need 64-bit Windows, the Rust toolchain for `x86_64-pc-windows-msvc`, and the Visual Studio C++ build tools ("Desktop development with C++"), which bring the linker and the Windows SDK.
`package.py` also needs Python 3.11 or later and the `rust-docs` component, which holds the notices of the Rust standard library.

```text
publish.cmd <output folder>
python package.py <output folder>
```

- `publish.cmd` builds one native `ferry-mcp.exe` for win-x64. To verify it, compare its SHA-256 with the unsigned SHA-256 below. [The guide](docs/MCP.md#verify-a-build) explains the check.
- `package.py` builds the executable and the release package with its guides, notices and checksums.
- Set `CARGO` to a cargo executable when it is not on the path.

The version is in `Cargo.toml`. `Cargo.lock` fixes the version of every package.
`publish.cmd` gives the same bytes in any folder. It replaces the name of the folder that holds the downloaded packages, and the linker option `/Brepro` replaces the link time with a hash of the output.
`.gitattributes` gives every checkout LF line endings.

### How the 1.1.2 executable was built

The released `ferry-mcp.exe` 1.1.2 was built with `publish.cmd` from the commit that added this section, with the same tools as 1.1.1 below, and then Authenticode-signed by Simia LLC.
Its source is that of 1.1.1 with a new version number.

- Unsigned SHA-256: `853ab7234596c2309bfed3adc5551ad8d97c15991ceb9ece8cad7037a82725a7`.
- Signed SHA-256, as released: `2de918acb43f6b3ec9d60fbcf0a13df76aae9acca9a468bf8cb1d1bdf9a4d6b4`.

### How the 1.1.1 executable was built

The released `ferry-mcp.exe` 1.1.1 was built with `publish.cmd` from an earlier commit, with Rust 1.99.1, the Visual Studio 2022 C++ linker 14.44.35207 and the Windows SDK 10.0.26100.0, and then Authenticode-signed.
It is a new implementation in Rust of the C# server that 1.0.2 and earlier were. Its tools, setup commands, settings and stored sign-ins are the same. It is about 3 MB instead of 15 MB. Version 1.1.0 was never released.

- Unsigned SHA-256: `0ac252b8a4abb4f40c46bbe148de57d46df9c9e88110e3c46053fd11f67dd0e5`.
- Signed SHA-256, as released: `0dba006ac062f42df95c9c8bb4f5c234211b809bc9ad63defca11b69f27c9cc4`.

### How the 1.0.2 executable was built

The released `ferry-mcp.exe` 1.0.2 was built with `publish.cmd` from an earlier commit, with the .NET SDK 10.0.405, the .NET 10.0.16 Native AOT runtime pack and the Visual Studio 2022 C++ linker 14.44.35207, and then Authenticode-signed.
It behaves as 1.0.1 does. It is compiled ahead of time instead of being a self-contained single file, so it is about 15 MB instead of 78 MB, and it carries the newer .NET runtime.

- Unsigned SHA-256: `b4dafcd5e2f6a06615b004cc4d1f1a61786275acb651abb016d41e323847472a`.
- Signed SHA-256, as released: `24f11d847372af1233db8d26ab853279880d309bdd9385efe1862aba0cd6bd8b`.
- A build from that commit gives the unsigned bytes in any folder, from a checkout with LF line endings.

### How the 1.0.1 executable was built

The released `ferry-mcp.exe` 1.0.1 was built with `publish.cmd` from an earlier commit, as a self-contained single file, with the .NET SDK 10.0.400 and the .NET 10.0.11 runtime pack, and then Authenticode-signed.

- Unsigned SHA-256: `56067d147e0d0d3192748c7e59aa63c516a58be07a49da8a439b1131f46f4caf`.
- Signed SHA-256, as released: `1f8ccf965f4b0cdcc234c8ba2736c486e27b9820fbb28d1f1c4f658b35e8a678`.
- A build from that commit gives the unsigned bytes in any folder, from a checkout with LF line endings.

### How the 1.0.0 executable was built

The released `ferry-mcp.exe` 1.0.0 was built with `publish.cmd` from an earlier commit, with the .NET SDK 10.0.400 and the .NET 10.0.11 runtime pack, and then Authenticode-signed.

- Unsigned SHA-256: `a3f6ac35453495e22c2b8dcc3908962404fca93d301130e0f96abd12010d9214`.
- Signed SHA-256, as released: `b5b2628256f5faf94ddd0584079a3a390a84d6b1148fc59c4825c7fb1346fe81`.
- A build from that commit gives the unsigned bytes in any folder, from a checkout with LF line endings.
- The file properties name Simia LLC as the company, `ferry-mcp` as the product and "Copyright 2026 Simia LLC". The original file name reads `ferry-mcp.dll`, because the single-file executable copies the version resource of the managed file.
- An earlier signed build, from commit 04685ab, had no company or copyright in its file properties. Its signed SHA-256 was `6a282187aa386e61af48ab7d75aa5bc30adf1ca4ec4bc882edfe79885d9d25c5`.

## Requirements

- 64-bit Windows.
- An Epicor Kinetic environment with [Ferry](https://github.com/simia-llc/Ferry) installed, and [Inlay](https://github.com/simia-llc/Inlay) for the Inlay tools.
- An Epicor user and an Epicor API key for REST v2 Function calls.

## Security

Read [SECURITY.md](SECURITY.md) to report a vulnerability.

## License

Copyright 2026 Simia LLC. Licensed under the Apache License, Version 2.0.
Read [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md).
Dependencies keep their own licenses.

Epicor is a trademark or registered trademark of Epicor Software Corporation registered in the United States and other countries. Kinetic is a brand of Epicor Software Corporation. Simia is independent and not affiliated with Epicor.

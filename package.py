"""Build the ferry-mcp release package: a ZIP with the executable, its guides, notices and a sample configuration.

Usage: python package.py <output folder> [--sign-command "<command with {file}>"] [--cargo <path>]

The version comes from Cargo.toml beside this script, so a version change is one edit there (and Cargo.lock, which
cargo updates). The executable is built by publish.cmd (win-x64). --sign-command runs once on the staged executable
before it is hashed and zipped; {file} is replaced with the executable's path. Without it the package is built
unsigned and says so. THIRD-PARTY-NOTICES.md is generated from the crates that Cargo.lock compiles in
(third_party_notices.py); every other file in the package comes from package/ and LICENSE.
Outputs: ferry-mcp-<version>-win-x64.zip and the same name with .sha256, in the output folder.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tomllib
import zipfile
from pathlib import Path

MCP = Path(__file__).resolve().parent
sys.path.insert(0, str(MCP))
import third_party_notices  # noqa: E402  (beside this script)

# The repository root holds LICENSE. When this script's folder has no LICENSE, the root is the folder above it.
ROOT = MCP if (MCP / "LICENSE").is_file() else MCP.parent
RUNTIME = "win-x64"
# A fixed timestamp keeps the ZIP identical for identical inputs.
ZIP_TIME = (2026, 1, 1, 0, 0, 0)
# The package's own text files, all in package/. NOTICE.md and CHANGELOG.md here describe the binary package, which
# redistributes the Rust standard library and crates; the repository's NOTICE.md and CHANGELOG.md describe the source.
PACKAGE_TEXT = ("README.md", "GUIDE.md", "NOTICE.md", "CHANGELOG.md", "mcp.sample.json")


def version():
    return tomllib.loads((MCP / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]


def first_existing(*names):
    # The first of the given paths that exists under the repository root.
    for name in names:
        path = ROOT / name
        if path.is_file():
            return path
    raise SystemExit("Missing release file: " + " or ".join(names))


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("output")
    parser.add_argument("--sign-command")
    parser.add_argument("--cargo")
    args = parser.parse_args()

    ver = version()
    out = Path(args.output).resolve()
    out.mkdir(parents=True, exist_ok=True)
    stage = out / f"ferry-mcp-{ver}.stage"
    if stage.exists():
        shutil.rmtree(stage)

    env = dict(os.environ)
    if args.cargo:
        env["CARGO"] = args.cargo
    published = stage / "publish"
    subprocess.run(["cmd", "/c", str(MCP / "publish.cmd"), str(published)], env=env, check=True)
    exe = published / "ferry-mcp.exe"
    if not exe.is_file():
        raise SystemExit("publish.cmd did not produce ferry-mcp.exe.")
    extra = sorted(p.name for p in published.iterdir() if p.name != "ferry-mcp.exe")
    if extra:
        raise SystemExit("Unexpected files beside ferry-mcp.exe: " + ", ".join(extra))
    unsigned = sha256(exe)
    # Everything that can fail without a signature runs before the signing command, which is never repeated blindly.
    notices = stage / "THIRD-PARTY-NOTICES.md"
    third_party_notices.write(notices, env.get("CARGO", "cargo"))
    files = {name: MCP / "package" / name for name in PACKAGE_TEXT}
    files.update({"ferry-mcp.exe": exe, "LICENSE": first_existing("LICENSE", "release/LICENSE"),
                  "THIRD-PARTY-NOTICES.md": notices})
    missing = [name for name, path in files.items() if not path.is_file()]
    if missing:
        raise SystemExit("Missing package files: " + ", ".join(missing))
    json.loads(files["mcp.sample.json"].read_text(encoding="utf-8"))

    if args.sign_command:
        # The command is the signer's own command line, run by the Windows command shell.
        subprocess.run(args.sign_command.replace("{file}", f'"{exe}"'), shell=True, check=True)

    sums = "".join(f"{sha256(path)}  {name}\n" for name, path in sorted(files.items()))
    name = f"ferry-mcp-{ver}-{RUNTIME}.zip"
    target = out / name
    with zipfile.ZipFile(target, "w", zipfile.ZIP_DEFLATED) as archive:
        for entry, path in sorted(files.items()):
            info = zipfile.ZipInfo(entry, ZIP_TIME)
            info.compress_type = zipfile.ZIP_DEFLATED
            archive.writestr(info, path.read_bytes())
        info = zipfile.ZipInfo("SHA256SUMS.txt", ZIP_TIME)
        info.compress_type = zipfile.ZIP_DEFLATED
        archive.writestr(info, sums)
    # LF line ending, so `sha256sum -c` reads the name exactly on every platform.
    (out / (name + ".sha256")).write_text(f"{sha256(target)}  {name}\n", encoding="ascii", newline="\n")
    signed = sha256(exe)
    shutil.rmtree(stage)
    print(json.dumps({"package": str(target), "version": ver, "runtime": RUNTIME, "signed": bool(args.sign_command),
                      "unsignedSha256": unsigned, "executableSha256": signed, "packageSha256": sha256(target)}))


if __name__ == "__main__":
    main()

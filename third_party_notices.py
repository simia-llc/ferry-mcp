"""Write THIRD-PARTY-NOTICES.md for a built ferry-mcp.exe.

Usage: python third_party_notices.py <output file>

The list is the set of crates that Cargo.lock compiles into ferry-mcp for 64-bit Windows. Build tools, test packages
and procedural macros are left out, because none of their code reaches the executable. Each crate's license files come
from the crate itself, in the folder that Cargo downloaded it to. The Rust standard library is linked in too. Its
notices come from the toolchain's own COPYRIGHT-library.html, so the toolchain needs its documentation component
(rust-docs). That page covers every platform. Only the part about the library itself and the crates that the Windows
library is built with are taken from it. Set CARGO to a cargo executable, or use cargo from PATH.

The script stops when a crate has no license this script knows, or no license file. A dependency change that needs new
notice text cannot pass unnoticed.
"""

import html
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

MCP = Path(__file__).resolve().parent
TARGET = "x86_64-pc-windows-msvc"
# A crate offered under several licenses is used under the first of these that it offers.
PREFERRED = ("MIT", "BSD-3-Clause", "Apache-2.0")


def run(*command):
    return subprocess.run(command, cwd=MCP, capture_output=True, text=True, encoding="utf-8", check=True).stdout


def chosen_license(expression):
    offered = {part.strip("() ") for part in re.split(r"\s+OR\s+|/", expression or "")}
    return next((name for name in PREFERRED if name in offered), None)


def linked_crates(cargo):
    """The crates compiled into the executable: normal dependencies for win-x64, followed from ferry-mcp itself."""
    metadata = json.loads(run(cargo, "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET))
    # cargo tree applies each crate's features as the build does. metadata alone can name optional crates not built.
    tree = run(cargo, "tree", "--locked", "--target", TARGET, "-e", "normal", "--prefix", "none", "--no-dedupe", "-f", "{p}")
    built = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    found, pending = {}, [root]
    while pending:
        key = pending.pop()
        package = packages[key]
        if key in found or (package["name"], "v" + package["version"]) not in built:
            continue
        if any("proc-macro" in target["kind"] for target in package["targets"]):
            continue
        found[key] = package
        pending += [dep["pkg"] for dep in nodes[key]["deps"] if any(kind["kind"] is None for kind in dep["dep_kinds"])]
    del found[root]
    return sorted(found.values(), key=lambda package: (package["name"], package["version"]))


def read(path):
    return path.read_text(encoding="utf-8-sig").replace("\r\n", "\n").strip()


def license_texts(package, license_):
    """The license files that apply: the chosen license's own file, and any extra notice the crate carries."""
    folder = Path(package["manifest_path"]).parent
    licenses = [path for path in sorted(folder.iterdir()) if path.is_file() and path.name.upper().startswith("LICENSE")]
    tag = license_.split("-")[0]
    main = next((path for path in licenses if tag in path.name.upper()), None) or next(
        (path for path in licenses if path.name.upper() in ("LICENSE", "LICENSE.MD", "LICENSE.TXT")), None)
    if main is None:
        raise SystemExit(f"{package['name']} {package['version']} has no {license_} license file.")
    extra = [path for path in folder.rglob("*") if path.is_file() and (
        path.name.upper().startswith("NOTICE") or path.name.upper() in ("LICENSE-UNICODE", "LICENSE-THIRD-PARTY"))]
    return read(main), [read(path) for path in sorted(extra)]


def plain(fragment):
    """The text of a piece of the toolchain's notice page."""
    text = html.unescape(re.sub(r"<[^>]+>", "", fragment)).replace("\r\n", "\n")
    return "\n".join(line.rstrip() for line in text.split("\n")).strip("\n")


def standard_library(cargo):
    """The Rust version, the standard library's own notice, and the crates built into it as {name, version, texts}."""
    located = Path(shutil.which(cargo) or cargo)
    rustc = str(located.with_name("rustc" + located.suffix))
    version = run(rustc, "--version").split()[1]
    toolchain = Path(run(rustc, "--print", "sysroot").strip())
    documents = toolchain / "share/doc/rust"
    page, unicode = documents / "COPYRIGHT-library.html", documents / "licenses/Unicode-3.0.txt"
    for needed in (page, unicode):
        if not needed.is_file():
            raise SystemExit(f"{needed.name} is missing from the Rust toolchain; add its rust-docs component.")
    text = page.read_text(encoding="utf-8")
    own = re.search(r'<h2[^>]*>In-tree files</h2>(.*?)<h2[^>]*>Out-of-tree dependencies</h2>', text, re.S)
    sections = re.findall(r"<h3>[^<]*?([A-Za-z0-9_-]+)-(\d[^<]*)</h3>(.*?)(?=<h3>|</body>)", text, re.S)
    if not own or not sections:
        raise SystemExit("COPYRIGHT-library.html has a new layout; update this script.")
    # The crates this platform's library is built with, by the library files beside it (lib<crate>-<hash>.rlib).
    built = {path.name[3:].rsplit("-", 1)[0] for path in (toolchain / "lib/rustlib" / TARGET / "lib").glob("lib*.rlib")}
    crates = []
    for name, release, body in sections:
        if name.replace("-", "_") not in built:
            continue
        files = {plain(title).upper(): plain(notice) for title, notice in
                 re.findall(r"<summary>(.*?)</summary>\s*<pre>(.*?)</pre>", body, re.S)}
        license_ = chosen_license(plain(re.search(r"<b>License:</b>(.*?)</p>", body, re.S).group(1)).strip())
        notice = next((value for title, value in files.items() if license_ and license_.split("-")[0] in title), None)
        if notice is None:
            raise SystemExit(f"{name} {release}, in the Rust standard library, needs its own handling in this script.")
        crates.append({"name": name, "version": release, "license": license_, "text": notice})
    own_text = re.sub(r"\n\s*\n+", "\n", plain(own.group(1))).strip("\n")
    return version, own_text, read(unicode), crates


def fenced(text):
    return ["```text", text.replace("```", "'''"), "```", ""]


def render(rows, texts, extras, version, library, unicode):
    lines = [
        "# Third-party notices",
        "",
        "`ferry-mcp.exe` is a native Windows executable written in Rust.",
        "It contains the parts it uses of the Rust standard library, the Microsoft C runtime and the crates listed below.",
        "Each component is used under its own license, reproduced or referenced in this file.",
        "Simia LLC's own code is under the Apache License 2.0 in `LICENSE`.",
        "",
        "## Bundled components",
        "",
        "The License column names the license that applies here. A crate that offers several is used under that one.",
        "",
        "| Component | Version | License | Source |",
        "|---|---|---|---|",
        f"| Rust standard library | {version} | MIT or Apache-2.0 | https://github.com/rust-lang/rust |",
    ]
    lines += [f"| {r['name']} | {r['version']} | {r['license']} | {r['source']} |" for r in rows]
    lines += [""]
    for license_ in PREFERRED:
        groups = sorted((owners, text) for (kind, text), owners in texts.items() if kind == license_)
        if not groups:
            continue
        lines += [f"## {license_}", ""]
        if license_ == "Apache-2.0":
            lines += ["Applies to: " + ", ".join(sorted(name for owners, _ in groups for name in owners)) + ".", "",
                      "The full text of the Apache License 2.0 is in `LICENSE` in this package.", ""]
            continue
        for owners, text in groups:
            lines += ["Applies to: " + ", ".join(owners) + ".", ""] + fenced(text)
    if extras:
        lines += ["## Additional notices", ""]
        for text, owners in sorted(extras.items(), key=lambda item: item[1]):
            lines += ["Carried by: " + ", ".join(owners) + ".", ""] + fenced(text)
    lines += ["## Rust standard library", "",
              f"Reproduced from `COPYRIGHT-library.html` in the Rust {version} toolchain. It is used under the MIT license above.",
              ""] + fenced(library) + ["The Unicode license, for the library's Unicode tables:", ""] + fenced(unicode)
    return "\n".join(lines)


def write(output, cargo):
    rows, texts, extras = [], {}, {}
    for package in linked_crates(cargo):
        name, license_ = package["name"], chosen_license(package["license"])
        if license_ is None:
            raise SystemExit(f"{name} {package['version']}: license {package['license']!r} needs its own handling in this script.")
        text, more = license_texts(package, license_)
        texts.setdefault((license_, text), []).append(name)
        for item in more:
            extras.setdefault(item, []).append(name)
        rows.append({"name": name, "version": package["version"], "license": license_,
                     "source": package["repository"] or f"https://crates.io/crates/{name}"})
    version, library, unicode, inner = standard_library(cargo)
    for crate in inner:
        label = f"{crate['name']} {crate['version']} (in the Rust standard library)"
        texts.setdefault((crate["license"], crate["text"]), []).append(label)
        rows.append({"name": f"{crate['name']}, in the Rust standard library", "version": crate["version"],
                     "license": crate["license"], "source": f"https://crates.io/crates/{crate['name']}"})
    Path(output).write_text(render(rows, texts, extras, version, library, unicode), encoding="utf-8", newline="\n")
    return {"components": len(rows) + 1, "rust": version,
            "licenses": {name: sum(1 for r in rows if r["license"] == name) for name in PREFERRED}}


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    print(json.dumps(write(sys.argv[1], os.environ.get("CARGO", "cargo"))))

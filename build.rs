//! Writes the executable's Windows file properties, shown next to its signature. The version is Cargo.toml's.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    winresource::WindowsResource::new()
        .set("CompanyName", "Simia LLC")
        .set("ProductName", "ferry-mcp")
        .set("FileDescription", "ferry-mcp")
        .set("LegalCopyright", "Copyright 2026 Simia LLC")
        .set("InternalName", "ferry-mcp.exe")
        .set("OriginalFilename", "ferry-mcp.exe")
        .compile()
        .expect("the Windows resource compiler (rc.exe, Windows SDK) is needed");
}

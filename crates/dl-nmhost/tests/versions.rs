//! Every place a version is written down must match the workspace version,
//! so the popup's "ext vX · host vY" can only differ on a stale install.

use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn package_version(toml: &str) -> String {
    toml.lines()
        .find_map(|l| l.strip_prefix("version = \""))
        .and_then(|v| v.split('"').next())
        .expect("version line")
        .to_string()
}

#[test]
fn versions_agree() {
    let ws = env!("CARGO_PKG_VERSION");
    assert_eq!(package_version(&read("Cargo.toml")), ws);

    let manifest: serde_json::Value =
        serde_json::from_str(&read("extension/manifest.json")).unwrap();
    assert_eq!(manifest["version"], ws, "extension/manifest.json");

    assert_eq!(
        package_version(&read("gui/src-tauri/Cargo.toml")),
        ws,
        "gui/src-tauri/Cargo.toml"
    );

    // tauri.conf.json takes the GUI crate's version when it has none
    let tauri: serde_json::Value =
        serde_json::from_str(&read("gui/src-tauri/tauri.conf.json")).unwrap();
    match tauri.get("version") {
        None => {}
        Some(v) => assert_eq!(v, ws, "gui/src-tauri/tauri.conf.json"),
    }
}

//! `cargo xtask flatpak-sources`: write `packaging/flatpak/cargo-sources.json`
//! (every crates.io package of `Cargo.lock`, vendored offline by
//! flatpak-builder) in the format of flatpak-cargo-generator.

use std::path::Path;

use serde_json::{json, Value};

struct Package {
    name: String,
    version: String,
    checksum: String,
}

/// The crates.io packages of a lockfile, in lockfile order.
fn registry_packages(lock: &str) -> Vec<Package> {
    let mut out = Vec::new();
    for block in lock.split("[[package]]").skip(1) {
        let field = |key: &str| {
            block.lines().find_map(|l| {
                let v = l.strip_prefix(key)?.trim_start().strip_prefix('=')?;
                Some(v.trim().trim_matches('"').to_string())
            })
        };
        let from_registry = field("source").is_some_and(|s| s.starts_with("registry+"));
        if let (true, Some(name), Some(version), Some(checksum)) = (
            from_registry,
            field("name"),
            field("version"),
            field("checksum"),
        ) {
            out.push(Package {
                name,
                version,
                checksum,
            });
        }
    }
    out
}

pub fn generate(root: &Path) {
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
    let mut sources: Vec<Value> = Vec::new();
    for p in registry_packages(&lock) {
        let dest = format!("cargo/vendor/{}-{}", p.name, p.version);
        sources.push(json!({
            "type": "archive",
            "archive-type": "tar-gzip",
            "url": format!("https://static.crates.io/crates/{0}/{0}-{1}.crate", p.name, p.version),
            "sha256": p.checksum,
            "dest": dest,
        }));
        sources.push(json!({
            "type": "inline",
            "contents": format!("{{\"package\": \"{}\", \"files\": {{}}}}", p.checksum),
            "dest": dest,
            "dest-filename": ".cargo-checksum.json",
        }));
    }
    sources.push(json!({
        "type": "inline",
        "contents": "[source.vendored-sources]\ndirectory = \"cargo/vendor\"\n\n[source.crates-io]\nreplace-with = \"vendored-sources\"\n",
        "dest": "cargo",
        "dest-filename": "config",
    }));
    let out = root.join("packaging/flatpak/cargo-sources.json");
    let mut text = serde_json::to_string_pretty(&sources).expect("json");
    text.push('\n');
    std::fs::write(&out, text).expect("write cargo-sources.json");
    eprintln!(
        "==> {} crates written to {}",
        (sources.len() - 1) / 2,
        out.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_registry_packages_only() {
        let lock = r#"
[[package]]
name = "a"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abc"

[[package]]
name = "local"
version = "0.1.0"
"#;
        let p = registry_packages(lock);
        assert_eq!(p.len(), 1);
        assert_eq!(
            (
                p[0].name.as_str(),
                p[0].version.as_str(),
                p[0].checksum.as_str()
            ),
            ("a", "1.0.0", "abc")
        );
    }
}

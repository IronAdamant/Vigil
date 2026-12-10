//! The npm packages carry the crate's version, so a release tag publishes one
//! version everywhere. `npm/pack-check.sh` checks the same with node and also
//! packs; this test runs with `cargo test` alone.
use std::fs;
use std::path::Path;

const PLATFORMS: &[&str] = &["darwin-x64", "darwin-arm64", "windows-x64"];

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn has(text: &str, rel: &str, line: &str) {
    assert!(
        text.lines().any(|l| l.trim().trim_end_matches(',') == line),
        "{rel} has no line {line}"
    );
}

#[test]
fn npm_packages_match_the_crate_version() {
    let ver = env!("CARGO_PKG_VERSION");
    let version = format!("\"version\": \"{ver}\"");
    let rel = "npm/vigil/package.json";
    let main = read(rel);
    has(&main, rel, "\"name\": \"@iron_adamant/vigil\"");
    has(&main, rel, &version);
    has(&main, rel, "\"vigil\": \"bin/vigil.js\"");
    has(&main, rel, "\"vigil-mcp\": \"bin/vigil-mcp.js\"");
    for p in PLATFORMS {
        has(
            &main,
            rel,
            &format!("\"@iron_adamant/vigil-{p}\": \"{ver}\""),
        );
        let plat_rel = format!("npm/vigil-{p}/package.json");
        let plat = read(&plat_rel);
        has(
            &plat,
            &plat_rel,
            &format!("\"name\": \"@iron_adamant/vigil-{p}\""),
        );
        has(&plat, &plat_rel, &version);
    }
}

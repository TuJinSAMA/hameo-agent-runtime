use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;

use serde_json::Value;

const FORBIDDEN_CORE_DEPS: &[&str] = &[
    "reqwest",
    "hyper",
    "axum",
    "tonic",
    "rusqlite",
    "sqlx",
    "libsqlite3-sys",
    "tokio-tungstenite",
    "tungstenite",
    "ignore",
    "globset",
    "regex",
    "portable-pty",
    "nix",
];

const FORBIDDEN_TOKIO_FEATURES: &[&str] = &["fs", "process", "net", "io-std", "signal", "full"];

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask verification failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let subcommand = args.next().unwrap_or_else(|| "verify".to_owned());
    match subcommand.as_str() {
        "check-deps" => check_core_host_deps(),
        "check-git" => check_git_isolation(),
        "check-standalone" => check_standalone(),
        "schemas" => {
            let flag = args.next().unwrap_or_else(|| "--check".to_owned());
            if args.next().is_some() {
                return Err("unexpected extra argument for `schemas`".to_owned());
            }
            match flag.as_str() {
                "--generate" => generate_v1_schemas(),
                "--check" => check_v1_schemas(),
                other => Err(format!(
                    "unknown flag `{other}` for `schemas` (expected `--generate` or `--check`)"
                )),
            }
        }
        "verify" => {
            check_core_host_deps()?;
            check_git_isolation()?;
            println!(
                "xtask verify passed: core/host/apps boundaries and git isolation are intact."
            );
            Ok(())
        }
        other => Err(format!(
            "unknown subcommand `{other}` (expected `verify`, `check-deps`, `check-git`, `check-standalone`, or `schemas`)"
        )),
    }
}

fn normalize_path(raw: &str) -> String {
    raw.replace('\\', "/")
}

fn workspace_schemas_v1_dir() -> Result<PathBuf, String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .ok_or_else(|| "xtask manifest directory has no workspace parent".to_owned())?;
    Ok(root.join("schemas").join("v1"))
}

fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, canonicalize_json(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn render_v1_schemas() -> Result<BTreeMap<&'static str, String>, String> {
    let raw = hameo_protocol::schema::export_v1_schemas();
    let mut rendered = BTreeMap::new();
    for (filename, value) in raw {
        let canonical = canonicalize_json(value);
        let mut text = serde_json::to_string_pretty(&canonical)
            .map_err(|err| format!("failed to serialize `{filename}`: {err}"))?;
        text.push('\n');
        rendered.insert(filename, text);
    }
    Ok(rendered)
}

fn generate_v1_schemas() -> Result<(), String> {
    let dir = workspace_schemas_v1_dir()?;
    fs::create_dir_all(&dir).map_err(|err| format!("failed to create {}: {err}", dir.display()))?;

    let rendered = render_v1_schemas()?;
    for entry in
        fs::read_dir(&dir).map_err(|err| format!("failed to read {}: {err}", dir.display()))?
    {
        let entry = entry.map_err(|err| format!("failed to read dir entry: {err}"))?;
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && !rendered.contains_key(name)
        {
            fs::remove_file(&path).map_err(|err| {
                format!("failed to remove stale schema {}: {err}", path.display())
            })?;
        }
    }

    for (filename, content) in &rendered {
        let target = dir.join(filename);
        fs::write(&target, content)
            .map_err(|err| format!("failed to write {}: {err}", target.display()))?;
        println!("wrote {}", target.display());
    }
    Ok(())
}

fn check_v1_schemas() -> Result<(), String> {
    let dir = workspace_schemas_v1_dir()?;
    if !dir.is_dir() {
        return Err(format!(
            "missing schema directory {}; run `cargo run -p xtask -- schemas --generate`",
            dir.display()
        ));
    }

    let rendered = render_v1_schemas()?;
    let mut mismatches = Vec::new();

    for entry in
        fs::read_dir(&dir).map_err(|err| format!("failed to read {}: {err}", dir.display()))?
    {
        let entry = entry.map_err(|err| format!("failed to read dir entry: {err}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !rendered.contains_key(name.as_str()) {
            mismatches.push(format!("unexpected extra file `schemas/v1/{name}`"));
        }
    }

    for (filename, expected) in &rendered {
        let target = dir.join(filename);
        match fs::read_to_string(&target) {
            Ok(actual) if actual == *expected => {}
            Ok(_) => mismatches.push(format!(
                "`schemas/v1/{filename}` is out of date; run `cargo run -p xtask -- schemas --generate`"
            )),
            Err(err) => mismatches.push(format!(
                "missing or unreadable `schemas/v1/{filename}` ({err}); run `cargo run -p xtask -- schemas --generate`"
            )),
        }
    }

    if !mismatches.is_empty() {
        return Err(format!(
            "Protocol v1 schema drift detected:\n  - {}",
            mismatches.join("\n  - ")
        ));
    }

    println!(
        "xtask schemas check passed: {} schema file(s) up to date.",
        rendered.len()
    );
    Ok(())
}

fn check_core_host_deps() -> Result<(), String> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|err| format!("failed to run `cargo metadata`: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`cargo metadata` failed: {stderr}"));
    }

    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("failed to parse cargo metadata JSON: {err}"))?;

    validate_workspace_deps(&metadata)
}

fn validate_workspace_deps(metadata: &Value) -> Result<(), String> {
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata missing `packages` array".to_owned())?;

    let mut manifest_by_name = BTreeMap::new();
    for pkg in packages {
        if let (Some(name), Some(manifest)) = (
            pkg.get("name").and_then(Value::as_str),
            pkg.get("manifest_path").and_then(Value::as_str),
        ) {
            manifest_by_name.insert(name.to_owned(), normalize_path(manifest));
        }
    }

    let mut violations = Vec::new();
    for pkg in packages {
        let Some(pkg_name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest_path) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let normalized_manifest = normalize_path(manifest_path);
        let is_core = normalized_manifest.contains("/crates/core/");
        let is_host = normalized_manifest.contains("/crates/host/");

        if pkg_name == "hameo-e2e" {
            let is_unpublishable = pkg
                .get("publish")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            if !is_unpublishable {
                violations.push("`hameo-e2e` must set `publish = false`".to_owned());
            }
        }

        let Some(deps) = pkg.get("dependencies").and_then(Value::as_array) else {
            continue;
        };

        for dep in deps {
            let Some(dep_name) = dep.get("name").and_then(Value::as_str) else {
                continue;
            };
            let dep_manifest = manifest_by_name.get(dep_name);

            if is_core {
                if let Some(m) = dep_manifest
                    && (m.contains("/crates/host/") || m.contains("/crates/apps/"))
                {
                    violations.push(format!(
                        "{pkg_name} depends on non-core workspace crate `{dep_name}` ({m})"
                    ));
                }

                if FORBIDDEN_CORE_DEPS.contains(&dep_name) {
                    violations.push(format!(
                        "{pkg_name} depends on forbidden host/IO crate `{dep_name}`"
                    ));
                }

                if dep_name == "tokio" {
                    if dep.get("uses_default_features").and_then(Value::as_bool) == Some(true) {
                        violations.push(format!("{pkg_name} enables default features on `tokio`"));
                    }
                    if let Some(features) = dep.get("features").and_then(Value::as_array) {
                        for feat in features.iter().filter_map(Value::as_str) {
                            if FORBIDDEN_TOKIO_FEATURES.contains(&feat) {
                                violations.push(format!(
                                    "{pkg_name} enables forbidden tokio feature `{feat}`"
                                ));
                            }
                        }
                    }
                }
            }

            if is_host
                && let Some(m) = dep_manifest
                && m.contains("/crates/apps/")
            {
                violations.push(format!(
                    "{pkg_name} (host crate) depends on apps crate `{dep_name}` ({m})"
                ));
            }

            if pkg_name == "hameo-cli" && dep_manifest.is_some() && dep_name != "hameo-protocol" {
                let kind = dep.get("kind").and_then(Value::as_str).unwrap_or("normal");
                violations.push(format!(
                    "hameo-cli has forbidden workspace {kind} dependency `{dep_name}` (only `hameo-protocol` is permitted)"
                ));
            }
        }
    }

    if !violations.is_empty() {
        return Err(format!(
            "Workspace architectural boundary violations:\n  - {}",
            violations.join("\n  - ")
        ));
    }

    Ok(())
}

fn check_git_isolation() -> Result<(), String> {
    let output = Command::new("git")
        .args(["ls-files", "AGENTS.md", "AGENTS.local.md", ".env"])
        .output()
        .map_err(|err| format!("failed to run `git ls-files`: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git ls-files` failed: {stderr}"));
    }

    let tracked = String::from_utf8_lossy(&output.stdout);
    if !tracked.trim().is_empty() {
        return Err(format!(
            "local-only or secret file is tracked by git: {}",
            tracked.trim()
        ));
    }

    Ok(())
}

/// Checks each publishable workspace package independently without enabling `dev-dependencies`.
fn check_standalone() -> Result<(), String> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|err| format!("failed to run `cargo metadata`: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`cargo metadata` failed: {stderr}"));
    }

    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("failed to parse cargo metadata JSON: {err}"))?;

    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata missing `packages` array".to_owned())?;

    let mut failures = Vec::new();
    for pkg in packages {
        let is_unpublishable = pkg
            .get("publish")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if is_unpublishable {
            continue;
        }

        let Some(pkg_name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };

        let check_out = Command::new("cargo")
            .args(["check", "-p", pkg_name])
            .output()
            .map_err(|err| format!("failed to run `cargo check -p {pkg_name}`: {err}"))?;

        if check_out.status.success() {
            println!("ok   {pkg_name}");
        } else {
            eprintln!("FAIL {pkg_name}");
            let stderr = String::from_utf8_lossy(&check_out.stderr);
            if !stderr.trim().is_empty() {
                eprintln!("{stderr}");
            }
            failures.push(pkg_name.to_owned());
        }
    }

    if !failures.is_empty() {
        return Err(format!(
            "standalone check failed for packages: {}",
            failures.join(", ")
        ));
    }

    println!("xtask check-standalone passed for all publishable packages.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate_workspace_deps;

    fn base_metadata() -> serde_json::Value {
        json!({
            "packages": [
                {
                    "name": "hameo-protocol",
                    "manifest_path": "/repo/crates/core/protocol/Cargo.toml",
                    "publish": null,
                    "dependencies": []
                },
                {
                    "name": "hameo-core",
                    "manifest_path": "/repo/crates/core/engine/Cargo.toml",
                    "publish": null,
                    "dependencies": [
                        { "name": "hameo-protocol", "kind": null }
                    ]
                },
                {
                    "name": "hameo-server",
                    "manifest_path": "/repo/crates/host/server/Cargo.toml",
                    "publish": null,
                    "dependencies": [
                        { "name": "hameo-core", "kind": null },
                        { "name": "hameo-protocol", "kind": null }
                    ]
                },
                {
                    "name": "hameo-cli",
                    "manifest_path": "/repo/crates/apps/cli/Cargo.toml",
                    "publish": null,
                    "dependencies": [
                        { "name": "hameo-protocol", "kind": null },
                        { "name": "serde_json", "kind": null }
                    ]
                },
                {
                    "name": "hameo-e2e",
                    "manifest_path": "/repo/crates/apps/e2e/Cargo.toml",
                    "publish": [],
                    "dependencies": [
                        { "name": "hameo-protocol", "kind": null }
                    ]
                }
            ]
        })
    }

    #[test]
    fn accepts_valid_core_host_apps_boundaries() {
        validate_workspace_deps(&base_metadata()).expect("valid metadata passes");
    }

    #[test]
    fn rejects_cli_depending_on_non_protocol_workspace_crate_in_any_section() {
        for kind in [serde_json::Value::Null, json!("dev"), json!("build")] {
            let mut meta = base_metadata();
            meta["packages"][3]["dependencies"] = json!([
                { "name": "hameo-protocol", "kind": null },
                { "name": "hameo-core", "kind": kind }
            ]);
            let err = validate_workspace_deps(&meta).expect_err("cli -> core must fail");
            assert!(err.contains("hameo-cli"), "unexpected err: {err}");
        }
    }

    #[test]
    fn rejects_core_or_host_depending_on_apps_crate() {
        let mut core_bad = base_metadata();
        core_bad["packages"][1]["dependencies"] = json!([
            { "name": "hameo-cli", "kind": null }
        ]);
        assert!(validate_workspace_deps(&core_bad).is_err());

        let mut host_bad = base_metadata();
        host_bad["packages"][2]["dependencies"] = json!([
            { "name": "hameo-e2e", "kind": "dev" }
        ]);
        let err = validate_workspace_deps(&host_bad).expect_err("host -> apps must fail");
        assert!(err.contains("hameo-e2e"), "unexpected err: {err}");
    }

    #[test]
    fn rejects_publishable_hameo_e2e() {
        let mut meta = base_metadata();
        meta["packages"][4]["publish"] = serde_json::Value::Null;
        let err = validate_workspace_deps(&meta).expect_err("publishable e2e must fail");
        assert!(err.contains("publish = false"), "unexpected err: {err}");
    }
}

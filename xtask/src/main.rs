use std::collections::BTreeMap;
use std::env;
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
        "verify" => {
            check_core_host_deps()?;
            check_git_isolation()?;
            println!("xtask verify passed: core/host boundaries and git isolation are intact.");
            Ok(())
        }
        other => Err(format!(
            "unknown subcommand `{other}` (expected `verify`, `check-deps`, `check-git`, or `check-standalone`)"
        )),
    }
}

fn normalize_path(raw: &str) -> String {
    raw.replace('\\', "/")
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
        if !normalized_manifest.contains("/crates/core/") {
            continue;
        }

        let Some(deps) = pkg.get("dependencies").and_then(Value::as_array) else {
            continue;
        };

        for dep in deps {
            let Some(dep_name) = dep.get("name").and_then(Value::as_str) else {
                continue;
            };

            if let Some(dep_manifest) = manifest_by_name.get(dep_name)
                && dep_manifest.contains("/crates/host/")
            {
                violations.push(format!(
                    "{pkg_name} depends on host crate `{dep_name}` ({dep_manifest})"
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
    }

    if !violations.is_empty() {
        return Err(format!(
            "Core/Host dependency violations:\n  - {}",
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

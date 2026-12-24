use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

fn main() {
    glib_build_tools::compile_resources(
        &["data"],
        "data/gleem-crossfade.gresource.xml",
        "gleem-crossfade.gresource",
    );

    write_crate_licenses();

    // Windows: embed the app icon and version information into the .exe.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }
}

fn embed_windows_resources() {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let template = manifest_dir.join("packaging/windows/gleem-crossfade.rc");
    let icon = manifest_dir.join("packaging/windows/gleem-crossfade.ico");
    println!("cargo:rerun-if-changed={}", template.display());
    println!("cargo:rerun-if-changed={}", icon.display());

    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<String> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse::<u16>().unwrap_or(0).to_string())
        .collect();
    parts.resize(4, "0".to_string());

    let rc = std::fs::read_to_string(&template)
        .unwrap()
        .replace("@ICON@", &icon.display().to_string().replace('\\', "\\\\"))
        .replace("@VERSION_COMMA@", &parts.join(","))
        .replace("@VERSION@", &version);
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("gleem-crossfade.rc");
    std::fs::write(&out, rc).unwrap();
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}

/// Write the licenses of all crates that are compiled in (not those of build
/// scripts and tests) to `crate-licenses.json`, for the About dialog: a list
/// of `[crates, text]`, every text once. packaging/windows/notices.ps1 picks
/// them for the installer by the same rules.
fn write_crate_licenses() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=Cargo.lock");
    let target = std::env::var("TARGET").unwrap();
    let metadata = cargo(&["metadata", "--format-version", "1", "--filter-platform", &target]);
    let metadata: Value = serde_json::from_str(&metadata).unwrap();
    // The metadata doesn't tell a crate used on another platform and by our
    // tests from one that is compiled in; the tree does. Its lines are
    // "name v1.2.3", with more behind it for some.
    let tree = cargo(&["tree", "-e", "normal", "--prefix", "none", "--target", &target]);
    let compiled_in: HashSet<(&str, &str)> = tree
        .lines()
        .skip(1) // Crossfade itself
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            Some((words.next()?, words.next()?.strip_prefix('v')?))
        })
        .collect();

    let mut crates: Vec<&Value> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| compiled_in.contains(&(text(c, "name"), text(c, "version"))))
        .collect();
    assert_eq!(crates.len(), compiled_in.len(), "crates missing from cargo metadata");
    crates.sort_by_key(|c| (text(c, "name"), text(c, "version")));
    // Texts that only differ in their line breaks are the same.
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut licenses: Vec<(Vec<String>, String)> = Vec::new();
    for krate in crates {
        let name = format!("{} {}", text(krate, "name"), text(krate, "version"));
        let expression = krate["license"].as_str().unwrap_or("unknown license");
        let mut texts: Vec<String> = license_files(krate, expression)
            .iter()
            .map(|f| String::from_utf8_lossy(&std::fs::read(f).unwrap()).replace("\r\n", "\n"))
            .collect();
        if texts.is_empty() {
            texts.push(format!("Licensed under: {expression}"));
        }
        for license in texts {
            let key = license.split_whitespace().collect::<Vec<_>>().join(" ");
            let i = *index.entry(key).or_insert_with(|| {
                licenses.push((Vec::new(), license.trim_matches('\n').trim_end().to_string()));
                licenses.len() - 1
            });
            licenses[i].0.push(name.clone());
        }
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("crate-licenses.json");
    std::fs::write(out, serde_json::to_string(&licenses).unwrap()).unwrap();
}

fn cargo(args: &[&str]) -> String {
    let output = std::process::Command::new(std::env::var("CARGO").unwrap())
        .args(args)
        .arg("--locked")
        .output()
        .expect("cargo did not start");
    assert!(
        output.status.success(),
        "cargo {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

/// The crate's license files. Of "MIT OR something", we take MIT.
fn license_files(krate: &Value, expression: &str) -> Vec<PathBuf> {
    let manifest = text(krate, "manifest_path");
    let name = |p: &Path| p.file_name().unwrap().to_string_lossy().to_uppercase();
    let starts = |p: &Path, with: &[&str]| with.iter().any(|w| name(p).starts_with(w));
    let mut files: Vec<PathBuf> = std::fs::read_dir(Path::new(manifest).parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let known = ["LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE"];
            p.is_file() && starts(p, &known)
        })
        .collect();
    files.sort();
    let choice = expression.contains(" OR ") || expression.contains('/');
    if choice
        && expression.contains("MIT")
        && !expression.contains(" AND ")
        && files.iter().any(|p| name(p).contains("MIT"))
    {
        files.retain(|p| name(p).contains("MIT") || starts(p, &["NOTICE", "COPYRIGHT"]));
    }
    files
}

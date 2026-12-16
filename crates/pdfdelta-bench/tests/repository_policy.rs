//! Repository rules that are checked mechanically instead of being stated as
//! prose for contributors and agents.
//!
//! Each test names the rule it enforces in its failure message, so a violation
//! explains itself without a separate instructions file.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the bench crate lives two levels below the workspace root")
        .to_path_buf()
}

/// Directories that hold build output, caches, local benchmark captures, or
/// fuzzing state rather than authored sources.
const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "target",
    "fuzz/target",
    "fuzz/corpus",
    "fuzz/artifacts",
    "benchmark/realworld/cache",
    "benchmark/realworld/results",
];

const AUTHORED_EXTENSIONS: &[&str] = &["rs", "md", "toml", "yml", "yaml", "py", "sh"];

fn authored_files() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut pending = vec![root.clone()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("cannot list {}: {error}", directory.display()));
        for entry in entries {
            let path = entry.expect("directory entry is readable").path();
            let relative = path.strip_prefix(&root).expect("walk stays below the root");
            if path.is_dir() {
                if !SKIPPED_DIRECTORIES
                    .iter()
                    .any(|skipped| relative == Path::new(skipped))
                {
                    pending.push(path);
                }
            } else if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| AUTHORED_EXTENSIONS.contains(&extension))
            {
                files.push(relative.to_path_buf());
            }
        }
    }
    files.sort();
    files
}

fn read(relative: &Path) -> String {
    fs::read_to_string(workspace_root().join(relative))
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", relative.display()))
}

fn production_dependencies(package: &serde_json::Value) -> impl Iterator<Item = &str> {
    // Cargo flattens target tables and subtables and reports the original package
    // name even for renamed dependencies. Tests may use otherwise forbidden crates.
    package["dependencies"]
        .as_array()
        .expect("package dependencies")
        .iter()
        .filter(|dependency| dependency["kind"] != "dev")
        .map(|dependency| dependency["name"].as_str().expect("dependency name"))
}

#[test]
fn policy_includes_target_dependencies_but_not_dev_dependencies() {
    let package = serde_json::json!({"dependencies": [
        {"name": "lopdf", "kind": null, "target": "cfg(unix)"},
        {"name": "clap", "kind": "dev", "target": "cfg(unix)"}
    ]});
    assert_eq!(
        production_dependencies(&package).collect::<Vec<_>>(),
        ["lopdf"]
    );
}

#[test]
fn crates_depend_only_downward() {
    // core <- diff <- {cli, bench}; only the CLI owns argument parsing, and
    // only the core crate talks to PDF parser libraries.
    let rules: &[(&str, &[&str], &[&str])] = &[
        (
            "pdfdelta-core",
            &[],
            &["clap", "clap_complete", "pdfdelta-diff", "pdfdelta-cli"],
        ),
        (
            "pdfdelta-diff",
            &["pdfdelta-core"],
            &["clap", "clap_complete", "lopdf", "hayro", "hayro-cmap"],
        ),
        (
            "pdfdelta-cli",
            &["pdfdelta-core", "pdfdelta-diff"],
            &["lopdf"],
        ),
        ("pdfdelta-bench", &["pdfdelta-core", "pdfdelta-diff"], &[]),
    ];
    let output = Command::new(env!("CARGO"))
        .current_dir(workspace_root())
        .args([
            "metadata",
            "--no-deps",
            "--format-version=1",
            "--locked",
            "--offline",
        ])
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("Cargo metadata");
    for &(krate, allowed_workspace, forbidden) in rules {
        let package = metadata["packages"]
            .as_array()
            .expect("workspace packages")
            .iter()
            .find(|package| package["name"] == krate)
            .expect("workspace crate");
        for dependency in production_dependencies(package) {
            assert!(
                !dependency.starts_with("pdfdelta-") || allowed_workspace.contains(&dependency),
                "{krate} must not depend on {dependency}: workspace crates depend only \
                 downward (core <- diff <- cli/bench)"
            );
            assert!(
                !forbidden.contains(&dependency),
                "{krate} must not depend on {dependency}"
            );
        }
    }
}

#[test]
fn parser_library_types_stay_behind_the_pdf_facade() {
    // `PdfParser`/`ParsedPdf` are the only parser surface; `lopdf` belongs to
    // the backend module, and the fuzzing entry points synthesize inputs with it.
    let allowed = |path: &Path| {
        path.starts_with("crates/pdfdelta-core/src/pdf/backend")
            || path == Path::new("crates/pdfdelta-core/src/fuzzing.rs")
    };
    for path in authored_files() {
        if !path.starts_with("crates/pdfdelta-core/src")
            && !path.starts_with("crates/pdfdelta-diff/src")
        {
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") || allowed(&path) {
            continue;
        }
        for (number, line) in read(&path).lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            assert!(
                !code.contains("lopdf::") && !code.contains("use lopdf"),
                "{}:{}: lopdf types must stay inside pdfdelta-core's pdf::backend; \
                 use the PdfParser/ParsedPdf facade",
                path.display(),
                number + 1
            );
        }
    }
}

#[test]
fn nothing_cites_the_removed_specification() {
    // The separate specification was removed: comments and documents state
    // their contracts themselves, so a citation would dangle.
    // Assembled at runtime so this file does not match its own patterns.
    let specification = concat!("SPEC", ".md");
    let section_sign = '\u{a7}';
    for path in authored_files() {
        for (number, line) in read(&path).lines().enumerate() {
            let cites_section = line.char_indices().any(|(index, character)| {
                character == section_sign
                    && line[index + character.len_utf8()..]
                        .trim_start()
                        .starts_with(|next: char| next.is_ascii_digit())
            });
            assert!(
                !line.contains(specification) && !cites_section,
                "{}:{}: the specification was removed; describe the contract here \
                 instead of citing it",
                path.display(),
                number + 1
            );
        }
    }
}

#[test]
fn no_tracked_plans_or_benchmark_captures() {
    // Plans, investigation notes, and dated captures belong outside the
    // repository; git history is the archive.
    let Ok(output) = Command::new("git")
        .arg("ls-files")
        .current_dir(workspace_root())
        .output()
    else {
        return;
    };
    if !output.status.success() {
        // Exported snapshots without git metadata have nothing tracked.
        return;
    }
    let tracked = String::from_utf8(output.stdout).expect("git paths are UTF-8");
    let forbidden_directories = ["plans", "plan", "notes", "archive", "investigations"];
    for path in tracked.lines() {
        assert!(
            !path.starts_with("benchmark/realworld/results/"),
            "{path}: benchmark captures stay in the gitignored results directory"
        );
        let directories: Vec<&str> = path.split('/').collect();
        let parents = &directories[..directories.len().saturating_sub(1)];
        assert!(
            !parents
                .iter()
                .any(|directory| forbidden_directories.contains(directory)),
            "{path}: plan and note folders are not tracked; keep them outside the repository"
        );
    }
}

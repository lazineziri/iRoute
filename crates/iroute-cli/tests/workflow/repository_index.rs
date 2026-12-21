use std::{fs, os::unix::fs::symlink, path::Path};

use serde_json::{Value, json};

use super::{count, db, invoke, records, repository::git, structured};

fn setup(root: &Path) {
    git(root, &["init", "-q"]);
    fs::create_dir_all(root.join("web/src")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"), "[package]\nname = \"fixture\"\n").unwrap();
    fs::write(root.join("src/lib.rs"), "const VALUE: u8 = 1;\n").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("web/package.json"),
        r#"{"name":"@fixture/web","scripts":{"test":"private command"}}"#,
    )
    .unwrap();
    fs::write(root.join("web/src/app.ts"), "export const value = 1;\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
    fs::write(root.join("src/ignored.rs"), "fn ignored() {}\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["add", "-f", "src/ignored.rs"]);
    git(
        root,
        &[
            "-c",
            "user.name=iRoute",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Fixture",
        ],
    );
}

fn repo(root: &Path, command: &str, extra: &[&str]) -> Value {
    let mut arguments = vec!["repo", command, "--json"];
    arguments.extend(extra);
    structured(&invoke(root, &arguments), 0)["data"].clone()
}

#[test]
fn discovers_the_project_and_updates_only_changed_entries() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    setup(root);
    let status = repo(&root.join("src"), "status", &[]);
    assert_eq!(status["state"], "missing");
    assert_eq!(status["dirty"], false);
    assert_eq!(
        status["project"],
        root.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(!root.join(".iroute").exists());
    let scoped = repo(root, "status", &["--project", "src"]);
    assert_eq!(scoped["files"], 2);
    assert_eq!(scoped["head"], status["head"]);
    assert!(!root.join("src/.iroute").exists());

    let first = repo(&root.join("src"), "index", &[]);
    assert_eq!(
        first["changes"],
        json!({"written": 5, "reused": 0, "removed": 0})
    );
    assert_eq!(
        fs::read_to_string(root.join(".gitignore")).unwrap(),
        "ignored.rs\n"
    );
    assert_eq!(repo(root, "status", &[])["state"], "fresh");
    let saved = repo(root, "map", &["--depth", "1"]);
    assert_eq!(saved["directories"], json!({".": 1, "src": 2, "web": 2}));
    assert_eq!(
        saved["manifests"]["web/package.json"]["package"],
        "@fixture/web"
    );
    assert_eq!(saved["toolchains"], json!(["cargo", "typescript"]));
    assert!(!saved.to_string().contains("private command"));
    let again = repo(root, "index", &[]);
    assert_eq!(again["indexed_fingerprint"], first["indexed_fingerprint"]);
    assert_eq!(
        again["changes"],
        json!({"written": 0, "reused": 5, "removed": 0})
    );

    fs::write(root.join("src/lib.rs"), "const VALUE: u8 = 2;\n").unwrap();
    fs::rename(root.join("src/main.rs"), root.join("src/app.rs")).unwrap();
    fs::remove_file(root.join("web/src/app.ts")).unwrap();
    let status = repo(root, "status", &[]);
    assert_eq!(status["state"], "stale");
    assert_eq!(status["dirty"], true);
    let stale = structured(&invoke(root, &["repo", "map", "--json"]), 7);
    assert_eq!(stale["error"]["code"], "index_stale");
    let updated = repo(root, "index", &[]);
    assert_eq!(
        updated["changes"],
        json!({"written": 2, "reused": 2, "removed": 2})
    );
    assert_ne!(updated["indexed_fingerprint"], first["indexed_fingerprint"]);
    let forced = repo(root, "index", &["--refresh"]);
    assert_eq!(
        forced["changes"],
        json!({"written": 4, "reused": 0, "removed": 0})
    );
    assert_eq!(
        forced["indexed_fingerprint"],
        updated["indexed_fingerprint"]
    );
    assert_eq!(
        records(
            &db(root),
            "SELECT path FROM repository_index_files ORDER BY path"
        ),
        ["Cargo.toml", "src/app.rs", "src/lib.rs", "web/package.json"]
    );
}

#[test]
fn excludes_protected_files_and_honors_current_scope() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = project.path();
    setup(root);
    fs::write(outside.path().join("outside.rs"), "fn outside() {}\n").unwrap();
    symlink(outside.path().join("outside.rs"), root.join("src/link.rs")).unwrap();
    fs::hard_link(outside.path().join("outside.rs"), root.join("src/hard.rs")).unwrap();
    fs::write(root.join("src/.env.ts"), "export const key = 'fixture';\n").unwrap();
    fs::write(
        root.join("src/secret.ts"),
        "export const key = 'sk-proj-fixture-only';\n",
    )
    .unwrap();
    fs::write(root.join("src/secret.rs\tmain.rs"), "fn ignored_tab() {}\n").unwrap();
    fs::create_dir(root.join("target")).unwrap();
    fs::write(root.join("target/generated.rs"), "fn generated() {}\n").unwrap();
    fs::write(root.join(".gitattributes"), "*.rs filter=fixture\n").unwrap();
    git(
        root,
        &[
            "config",
            "filter.fixture.clean",
            "touch git-filter-ran && cat",
        ],
    );
    assert_eq!(repo(root, "index", &[])["files"], 5);
    assert!(!root.join("git-filter-ran").exists());
    let database = db(root);
    assert_eq!(count(&database, "repository_index_files"), 5);
    let stored = records(&database, "SELECT file_json FROM repository_index_files");
    assert!(
        stored
            .iter()
            .all(|file| !file.contains("fixture-only") && !file.contains("const VALUE"))
    );

    fs::write(
        root.join(".iroute/config.toml"),
        "schema_version = 1\n[security]\nallowed_paths = [\"src\"]\n",
    )
    .unwrap();
    assert_eq!(repo(root, "status", &[])["state"], "stale");
    let stale = structured(&invoke(root, &["repo", "map", "--json"]), 7);
    assert_eq!(stale["error"]["code"], "index_stale");
    assert_eq!(repo(root, "index", &[])["files"], 2);
    assert_eq!(
        records(
            &database,
            "SELECT path FROM repository_index_files ORDER BY path"
        ),
        ["src/lib.rs", "src/main.rs"]
    );
}

#[test]
fn migrates_existing_journal_and_isolates_copied_state() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let root = first.path().join("project");
    let other = second.path().join("project");
    for path in [&root, &other] {
        fs::create_dir(path).unwrap();
        setup(path);
    }
    structured(&invoke(&root, &["init", "--json"]), 0);
    structured(&invoke(&root, &["plan", "Keep this plan", "--json"]), 0);
    let database = db(&root);
    let schema = || {
        database
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(schema(), 3);
    let original = repo(&root, "index", &[]);
    assert_eq!(schema(), 4);
    assert_eq!(count(&database, "plans"), 1);
    drop(database);

    fs::create_dir(other.join(".iroute")).unwrap();
    fs::copy(
        root.join(".iroute/state.db"),
        other.join(".iroute/state.db"),
    )
    .unwrap();
    assert_eq!(repo(&other, "status", &[])["state"], "missing");
    assert_eq!(repo(&other, "index", &[])["changes"]["written"], 5);
    assert_eq!(
        repo(&root, "status", &[])["indexed_fingerprint"],
        original["indexed_fingerprint"]
    );
}

#[test]
fn rejects_oversized_input_without_replacing_the_index() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    setup(root);
    let previous = repo(root, "index", &[]);
    fs::write(root.join("src/large.rs"), vec![b'x'; 2 * 1024 * 1024 + 1]).unwrap();
    let refused = structured(&invoke(root, &["repo", "index", "--json"]), 6);
    assert_eq!(refused["error"]["code"], "budget_exceeded");
    fs::remove_file(root.join("src/large.rs")).unwrap();
    assert_eq!(
        repo(root, "status", &[])["indexed_fingerprint"],
        previous["indexed_fingerprint"]
    );
}

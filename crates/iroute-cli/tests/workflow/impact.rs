use std::{fs, path::Path};

use serde_json::Value;

use super::{invoke, repository::git, structured};

fn run(root: &Path, target: &str, flags: &[&str]) -> Value {
    let mut args = vec!["impact", target, "--json"];
    args.extend(flags);
    structured(&invoke(root, &args), 0)["data"].clone()
}

fn has_edge(report: &Value, direction: &str, relation: &str, from: &str, to: &str) -> bool {
    report[direction].as_array().unwrap().iter().any(|edge| {
        edge["relation"] == relation
            && edge["from"]["name"] == from
            && edge["to"]["name"] == to
            && edge["evidence"]["sha256"]
                .as_str()
                .is_some_and(|digest| digest.len() == 64)
            && edge["evidence"]["start_line"]
                .as_u64()
                .is_some_and(|line| line > 0)
    })
}

#[test]
fn rust_impact_follows_aliased_imports_calls_and_trait_implementations() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"), "[package]\nname = \"fixture\"\n").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        concat!(
            "mod auth;\nuse crate::auth::{validate as check, Guard};\n",
            "pub fn access() -> bool { check() }\n",
            "#[test]\nfn access_test() { assert!(true); access(); }\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/auth.rs"),
        concat!(
            "pub trait Guard { fn gate(&self); }\n",
            "pub struct Token;\n",
            "impl Guard for Token { fn gate(&self) {} }\n",
            "pub fn validate() -> bool { std::env::var(\"FEATURE\").is_ok() }\n",
        ),
    )
    .unwrap();
    let report = run(&root.join("src"), "validate", &["--depth", "2"]);
    assert!(has_edge(&report, "incoming", "calls", "access", "validate"));
    assert!(has_edge(
        &report,
        "incoming",
        "tests",
        "access_test",
        "access"
    ));
    assert!(
        report["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["relation"] == "configuration")
    );
    assert!(!root.join(".iroute").exists());
    let contract = run(root, "Guard", &["--direction", "incoming"]);
    assert!(has_edge(
        &contract,
        "incoming",
        "implements",
        "impl Token",
        "Guard"
    ));
    assert!(contract["outgoing"].as_array().unwrap().is_empty());
    let before = report["index_revision"].clone();

    fs::write(
        root.join("src/auth.rs"),
        "pub fn validate_new(limit: usize) -> bool { limit > 0 }\n",
    )
    .unwrap();
    let stale = structured(&invoke(root, &["impact", "validate", "--json"]), 2);
    assert_eq!(stale["error"]["code"], "target_not_found");
    let renamed = run(root, "src/auth.rs:1", &[]);
    assert_eq!(renamed["target"]["name"], "validate_new");
    assert_ne!(renamed["index_revision"], before);
    let caller = run(root, "access", &["--direction", "outgoing"]);
    assert!(
        caller["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["relation"] == "calls")
    );
}

#[test]
fn typescript_impact_distinguishes_local_imports_and_dynamic_dependencies() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    git(root, &["init", "-q"]);
    fs::write(
        root.join("api.ts"),
        "export function send() {}\nexport interface Contract {}\nexport default function boot() {}\n",
    )
    .unwrap();
    fs::write(root.join("feature.ts"), concat!(
        "import { send as dispatch, Contract } from './api.ts';\n",
            "import * as api from './api.ts';\n",
            "import start from './api.ts';\n",
        "export class Worker implements Contract {}\n",
            "export function entry(name: string) { dispatch(); api.send(); start(); import(name); return process.env.MODULE; }\n",
    )).unwrap();
    fs::write(
        root.join("feature.test.ts"),
        "import { entry } from './feature';\nentry('fixture');\n",
    )
    .unwrap();

    let module = run(root, "api.ts", &["--direction", "incoming"]);
    assert!(
        module["incoming"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["relation"] == "imports"
                && edge["confidence"] == "verified"
                && edge["from"]["path"] == "feature.ts"
                && edge["to"]["path"] == "api.ts")
    );
    let contract = run(root, "Contract", &["--direction", "incoming"]);
    assert!(has_edge(
        &contract,
        "incoming",
        "implements",
        "Worker",
        "Contract"
    ));
    let entry = run(root, "entry", &[]);
    assert!(has_edge(&entry, "outgoing", "calls", "entry", "send"));
    assert!(has_edge(&entry, "outgoing", "calls", "entry", "boot"));
    assert_eq!(
        entry["outgoing"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|edge| edge["relation"] == "calls" && edge["to"]["name"] == "send")
            .count(),
        2
    );
    assert!(has_edge(
        &entry,
        "incoming",
        "tests",
        "feature.test.ts",
        "entry"
    ));
    for relation in ["imports", "configuration"] {
        assert!(
            entry["unknown"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["relation"] == relation && item["confidence"] == "unknown")
        );
    }
    assert!(
        entry["outgoing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["confidence"] == "possible")
    );
    assert!(
        entry["coverage"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note.as_str().unwrap().contains("External consumers"))
    );
}

#[test]
fn impact_respects_project_scope_and_rejects_ambiguous_symbols() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("public")).unwrap();
    fs::write(root.join("public/a.ts"), "function repeated() {}\n").unwrap();
    fs::write(root.join("private.ts"), "function repeated() {}\n").unwrap();
    let ambiguous = structured(&invoke(root, &["impact", "repeated", "--json"]), 2);
    assert_eq!(ambiguous["error"]["code"], "ambiguous_symbol");
    assert_eq!(
        run(root, "public/a.ts:1", &[])["target"]["name"],
        "repeated"
    );
    structured(&invoke(root, &["init", "--json"]), 0);
    fs::write(
        root.join(".iroute/config.toml"),
        "schema_version = 1\n[security]\nallowed_paths = [\"public\"]\n",
    )
    .unwrap();
    let denied = structured(&invoke(root, &["impact", "private.ts", "--json"]), 2);
    assert_eq!(denied["error"]["code"], "target_not_found");
    assert_eq!(run(root, "repeated", &[])["target"]["path"], "public/a.ts");
    let lsp = structured(
        &invoke(
            root,
            &[
                "impact",
                "repeated",
                "--language-server",
                "/bin/sh",
                "--profile",
                "local-only",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(lsp["error"]["code"], "policy_denied");
}

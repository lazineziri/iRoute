CREATE TABLE run_recovery (
    run_id TEXT PRIMARY KEY REFERENCES runs(id),
    request_json TEXT NOT NULL
);
CREATE TABLE step_intents (
    run_id TEXT NOT NULL REFERENCES runs(id),
    step_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    action_digest TEXT NOT NULL,
    approval TEXT NOT NULL,
    before_digest TEXT,
    expected_path TEXT,
    expected_digest TEXT,
    state TEXT NOT NULL CHECK(state IN ('pending', 'applied', 'uncertain')),
    result_digest TEXT,
    PRIMARY KEY(run_id, step_id),
    FOREIGN KEY(run_id, task_id) REFERENCES tasks(run_id, id)
);
CREATE TABLE report_checkpoints (
    run_id TEXT PRIMARY KEY REFERENCES runs(id),
    draft_json TEXT NOT NULL,
    result_json TEXT NOT NULL,
    report_sha256 TEXT NOT NULL
);
PRAGMA user_version = 2;

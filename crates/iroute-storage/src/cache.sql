CREATE TABLE cache_entries (
    project_id TEXT NOT NULL REFERENCES projects(id),
    cache_key TEXT NOT NULL,
    run_id TEXT NOT NULL REFERENCES runs(id),
    created_ms INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    artifact_bytes INTEGER NOT NULL CHECK(artifact_bytes > 0),
    PRIMARY KEY (project_id, cache_key)
);
CREATE INDEX cache_by_age ON cache_entries(project_id, created_ms);
ALTER TABLE report_checkpoints ADD COLUMN cache_admission_json TEXT;
PRAGMA user_version = 3;

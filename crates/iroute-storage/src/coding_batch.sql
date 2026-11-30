CREATE TABLE IF NOT EXISTS coding_batches (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id),
    approval_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN (
        'running', 'cancelling', 'cancelled', 'failed', 'verified', 'publishing',
        'exported', 'interrupted'
    )),
    events_json TEXT NOT NULL DEFAULT '[]',
    error_code TEXT
);
CREATE INDEX IF NOT EXISTS coding_batches_project ON coding_batches (project_id);

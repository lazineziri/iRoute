CREATE TABLE repository_indexes (
    project_id TEXT PRIMARY KEY REFERENCES projects(id),
    fingerprint TEXT NOT NULL,
    metadata_json TEXT NOT NULL
);

CREATE TABLE repository_index_files (
    project_id TEXT NOT NULL REFERENCES repository_indexes(project_id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    file_json TEXT NOT NULL,
    PRIMARY KEY (project_id, path)
);

PRAGMA user_version = 4;

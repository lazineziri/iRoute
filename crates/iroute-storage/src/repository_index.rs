use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{Store, StoreError};

const INDEX_SCHEMA_VERSION: u32 = 4;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexFileKind {
    RustSource,
    CargoManifest,
    TypeScriptSource,
    PackageManifest,
    TypeScriptConfig,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IndexFile {
    pub sha256: String,
    pub bytes: usize,
    pub kind: IndexFileKind,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub package: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IndexMetadata {
    pub scanner_version: u32,
    pub head: Option<String>,
    pub dirty: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RepositoryIndex {
    pub fingerprint: String,
    pub metadata: IndexMetadata,
    pub files: BTreeMap<String, IndexFile>,
}

#[derive(Debug, Serialize)]
pub struct IndexChanges {
    pub written: usize,
    pub reused: usize,
    pub removed: usize,
}

impl Store {
    pub fn repository_index(
        &mut self,
        project_id: &str,
    ) -> Result<Option<RepositoryIndex>, StoreError> {
        let tx = self.0.transaction()?;
        read_index(&tx, project_id)
    }

    pub fn update_repository_index(
        &mut self,
        project_id: &str,
        root: &str,
        expected: Option<&str>,
        index: &RepositoryIndex,
        refresh: bool,
    ) -> Result<Option<IndexChanges>, StoreError> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_index(&tx, project_id)?;
        if current.as_ref().map(|index| index.fingerprint.as_str()) != expected
            && current.as_ref() != Some(index)
        {
            return Ok(None);
        }
        if !refresh && current.as_ref() == Some(index) {
            return Ok(Some(IndexChanges {
                written: 0,
                reused: index.files.len(),
                removed: 0,
            }));
        }
        if schema_version(&tx)? < INDEX_SCHEMA_VERSION {
            tx.execute_batch(include_str!("repository_index.sql"))?;
        }
        tx.execute(
            "INSERT INTO projects (id, canonical_root) VALUES (?1, ?2) ON CONFLICT(id) DO NOTHING",
            params![project_id, root],
        )?;
        tx.execute(
            "INSERT INTO repository_indexes (project_id, fingerprint, metadata_json)
             VALUES (?1, ?2, ?3) ON CONFLICT(project_id) DO UPDATE SET
                fingerprint = excluded.fingerprint, metadata_json = excluded.metadata_json",
            params![
                project_id,
                index.fingerprint,
                serde_json::to_string(&index.metadata)?
            ],
        )?;
        let mut changes = IndexChanges {
            written: 0,
            reused: 0,
            removed: 0,
        };
        if let Some(current) = &current {
            let mut delete = tx.prepare_cached(
                "DELETE FROM repository_index_files WHERE project_id = ?1 AND path = ?2",
            )?;
            for name in current
                .files
                .keys()
                .filter(|name| !index.files.contains_key(*name))
            {
                changes.removed += delete.execute(params![project_id, name])?;
            }
        }
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO repository_index_files (project_id, path, file_json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(project_id, path) DO UPDATE SET file_json = excluded.file_json",
            )?;
            for (name, file) in &index.files {
                let old = current.as_ref().and_then(|current| current.files.get(name));
                if !refresh && old == Some(file) {
                    changes.reused += 1;
                } else {
                    upsert.execute(params![project_id, name, serde_json::to_string(file)?])?;
                    changes.written += 1;
                }
            }
        }
        tx.commit()?;
        Ok(Some(changes))
    }
}

fn schema_version(connection: &Connection) -> Result<u32, StoreError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn read_index(
    connection: &Connection,
    project_id: &str,
) -> Result<Option<RepositoryIndex>, StoreError> {
    if schema_version(connection)? < INDEX_SCHEMA_VERSION {
        return Ok(None);
    }
    let header: Option<(String, String)> = connection
        .query_row(
            "SELECT fingerprint, metadata_json FROM repository_indexes WHERE project_id = ?1",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((fingerprint, metadata)) = header else {
        return Ok(None);
    };
    let mut statement = connection.prepare_cached(
        "SELECT path, file_json FROM repository_index_files WHERE project_id = ?1",
    )?;
    let mut rows = statement.query([project_id])?;
    let mut files = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let json: String = row.get(1)?;
        files.insert(row.get(0)?, serde_json::from_str(&json)?);
    }
    Ok(Some(RepositoryIndex {
        fingerprint,
        metadata: serde_json::from_str(&metadata)?,
        files,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(fingerprint: &str) -> RepositoryIndex {
        RepositoryIndex {
            fingerprint: fingerprint.into(),
            metadata: IndexMetadata {
                scanner_version: 1,
                head: None,
                dirty: true,
            },
            files: BTreeMap::from([(
                "src/lib.rs".into(),
                IndexFile {
                    sha256: fingerprint.into(),
                    bytes: 12,
                    kind: IndexFileKind::RustSource,
                    package: None,
                },
            )]),
        }
    }

    #[test]
    fn older_scan_cannot_replace_a_concurrently_committed_index() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("schema.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!("recovery.sql"))
            .unwrap();
        connection.execute_batch(include_str!("cache.sql")).unwrap();
        let mut store = Store(connection);
        let first = snapshot("first");
        let newer = snapshot("newer");
        assert!(
            store
                .update_repository_index("project", "/workspace", None, &first, false)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .update_repository_index("project", "/workspace", Some("first"), &newer, false)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .update_repository_index("project", "/workspace", Some("first"), &first, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.repository_index("project").unwrap(), Some(newer));
    }
}

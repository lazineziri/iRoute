use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use crate::{Store, StoreError};

#[derive(Serialize)]
pub struct CodingBatchRecord {
    pub id: String,
    pub status: String,
    pub approval: Value,
    pub events: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl Store {
    pub fn begin_coding_batch(
        &mut self,
        project: &str,
        id: &str,
        approval: &Value,
    ) -> Result<(), StoreError> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // This optional journal is independent of the shared report and index schemas.
        tx.execute_batch(include_str!("coding_batch.sql"))?;
        tx.execute(
            "INSERT INTO coding_batches (project_id, id, approval_json, status)
             VALUES (?1, ?2, ?3, 'running')",
            params![project, id, approval.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn coding_batch(
        &self,
        project: &str,
        id: Option<&str>,
    ) -> Result<Option<CodingBatchRecord>, StoreError> {
        let exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'coding_batches')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let row = self
            .0
            .query_row(
                "SELECT id, status, approval_json, events_json, error_code FROM coding_batches
             WHERE project_id = ?1 AND (?2 IS NULL OR id = ?2)
             ORDER BY rowid DESC LIMIT 1",
                params![project, id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(id, status, approval, events, error_code)| {
            Ok(CodingBatchRecord {
                id,
                status,
                approval: serde_json::from_str(&approval)?,
                events: serde_json::from_str(&events)?,
                error_code,
            })
        })
        .transpose()
    }

    pub fn coding_batch_event(&self, id: &str, event: Value) -> Result<(), StoreError> {
        let changed = self.0.execute(
            "UPDATE coding_batches SET events_json = json_insert(events_json, '$[#]', json(?2))
             WHERE id = ?1 AND status IN ('running', 'cancelling')",
            params![id, event.to_string()],
        )?;
        if changed != 1 {
            return Err(StoreError::InvalidTransition);
        }
        Ok(())
    }

    pub fn coding_batch_cancelled(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.0.query_row(
            "SELECT status = 'cancelling' FROM coding_batches WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn transition_coding_batch(
        &self,
        id: &str,
        expected: &str,
        next: &str,
        error_code: Option<&str>,
    ) -> Result<bool, StoreError> {
        Ok(self.0.execute(
            "UPDATE coding_batches SET status = ?3, error_code = ?4
             WHERE id = ?1 AND status = ?2",
            params![id, expected, next, error_code],
        )? == 1)
    }
}

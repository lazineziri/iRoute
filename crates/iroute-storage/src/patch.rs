use iroute_core::{
    Budget,
    report::{CodingVerification, PATCH_TASK, PatchFile, TaskPlan},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::json;

use super::{
    RecoverySpec, Store, StoreError, event, insert_plan, insert_run, recovery::finish_step,
    transition_task,
};

impl Store {
    pub fn begin_patch_run(
        &mut self,
        run_id: &str,
        plan: &TaskPlan,
        file: &PatchFile,
        budget: &Budget,
        recovery: &RecoverySpec,
        root_for_new_plan: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prior = tx
            .query_row(
                "SELECT r.id FROM runs r
             JOIN plans p ON p.id = r.plan_id
             JOIN step_intents s ON s.run_id = r.id AND s.step_id = ?1
             WHERE p.project_id = ?2 AND ((r.plan_id = ?3 AND r.status = 'completed')
                OR (r.status = 'running' AND s.expected_path = ?4))
             ORDER BY r.rowid DESC LIMIT 1",
                params![PATCH_TASK, plan.project_id, plan.id, file.path],
                |row| row.get(0),
            )
            .optional()?;
        if prior.is_some() {
            return Ok(prior);
        }
        if let Some(root) = root_for_new_plan {
            let proof = plan
                .patch
                .as_ref()
                .and_then(|patch| patch.coding_verification.as_ref())
                .ok_or(StoreError::InvalidTransition)?;
            validate_coding_verification(&tx, &plan.project_id, file, proof)?;
            insert_plan(&tx, plan, root)?;
        }
        let saved: String = tx.query_row(
            "SELECT plan_json FROM plans WHERE id = ?1 AND project_id = ?2 AND source_digest = ?3",
            params![plan.id, plan.project_id, plan.source_digest],
            |row| row.get(0),
        )?;
        if serde_json::from_str::<serde_json::Value>(&saved)? != serde_json::to_value(plan)? {
            return Err(StoreError::InvalidTransition);
        }
        insert_run(&tx, run_id, plan, budget, recovery)?;
        transition_task(&tx, run_id, PATCH_TASK, "pending", "running")?;
        tx.execute(
            "INSERT INTO step_intents (run_id, step_id, task_id, action_digest, approval, before_digest,
                        expected_path, expected_digest, state)
             VALUES (?1, ?2, ?2, ?3, 'interactive', ?4, ?5, ?6, 'pending')",
            params![run_id, PATCH_TASK, recovery.route_digest, file.before_sha256, file.path, file.after_sha256],
        )?;
        event(
            &tx,
            run_id,
            Some(PATCH_TASK),
            "step.intent",
            json!({"step_id": PATCH_TASK, "approval": "interactive"}),
        )?;
        tx.commit()?;
        Ok(None)
    }

    pub fn verify_patch_effect(
        &self,
        run_id: &str,
        file: &PatchFile,
        action: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .0
            .query_row(
                "SELECT state FROM step_intents WHERE run_id = ?1 AND step_id = ?2 AND task_id = ?2
               AND approval = 'interactive' AND action_digest = ?3 AND before_digest = ?4
               AND expected_path = ?5 AND expected_digest = ?6
               AND (state <> 'applied' OR result_digest = expected_digest)",
                params![
                    run_id,
                    PATCH_TASK,
                    action,
                    file.before_sha256,
                    file.path,
                    file.after_sha256
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn finish_patch_effect(&mut self, run_id: &str, sha256: &str) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        finish_step(&tx, run_id, PATCH_TASK, PATCH_TASK, sha256)?;
        transition_task(&tx, run_id, PATCH_TASK, "running", "completed")?;
        tx.commit()?;
        Ok(())
    }

    pub fn stop_patch_before_effect(
        &mut self,
        run_id: &str,
        reason: &str,
    ) -> Result<(), StoreError> {
        let tx = self.0.transaction()?;
        transition_task(&tx, run_id, PATCH_TASK, "running", "failed")?;
        transition_task(
            &tx,
            run_id,
            iroute_core::report::REPORT_TASK,
            "pending",
            "blocked",
        )?;
        if tx.execute(
            "UPDATE runs SET status = 'failed', error_code = ?2,
             finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1 AND status = 'running'",
            params![run_id, reason],
        )? != 1 {
            return Err(StoreError::InvalidTransition);
        }
        event(
            &tx,
            run_id,
            Some(PATCH_TASK),
            "step.stopped_before_effect",
            json!({"error": reason}),
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn validate_coding_verification(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    file: &PatchFile,
    proof: &CodingVerification,
) -> Result<(), StoreError> {
    let scoped: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM plans p
            WHERE p.id = ?1 AND p.project_id = ?2 AND p.source_digest = ?3
              AND json_extract(p.plan_json, '$.kind') = 'coding_plan'
              AND EXISTS (SELECT 1 FROM json_each(p.plan_json, '$.task.scope.write_paths') w WHERE w.value = ?4)
              AND EXISTS (SELECT 1 FROM json_each(p.plan_json, '$.context.ranges') c
                  WHERE json_extract(c.value, '$.path') = ?4 AND json_extract(c.value, '$.sha256') = ?5)
        )",
        params![proof.coding_plan_id, project_id, proof.coding_plan_sha256, file.path, file.before_sha256],
        |row| row.get(0),
    )?;
    if !scoped
        || !matches!(proof.baseline_exit_code, 0 | 101)
        || proof.baseline_run_id == proof.staged_run_id
    {
        return Err(StoreError::InvalidTransition);
    }
    for (run_id, snapshot, exit, expected_file) in [
        (
            &proof.baseline_run_id,
            &proof.baseline_snapshot_sha256,
            proof.baseline_exit_code,
            &file.before_sha256,
        ),
        (
            &proof.staged_run_id,
            &proof.staged_snapshot_sha256,
            0,
            &file.after_sha256,
        ),
    ] {
        let status = if exit == 0 { "completed" } else { "failed" };
        let valid: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM runs r JOIN plans p ON p.id = r.plan_id
                JOIN journal_events e ON e.run_id = r.id AND e.event_type = 'sandbox.exited'
                WHERE r.id = ?1 AND p.project_id = ?2 AND r.status = ?3
                  AND json_extract(p.plan_json, '$.cargo_test.image') = ?4
                  AND json_extract(p.plan_json, '$.cargo_test.snapshot_sha256') = ?5
                  AND json_extract(e.payload_json, '$.exit_code') = ?6
                  AND EXISTS (SELECT 1 FROM json_each(p.plan_json, '$.tasks[0].inputs') i
                    WHERE json_extract(i.value, '$.path') = ?7 AND json_extract(i.value, '$.sha256') = ?8)
            )",
            params![run_id, project_id, status, proof.image, snapshot, exit, file.path, expected_file],
            |row| row.get(0),
        )?;
        if !valid {
            return Err(StoreError::InvalidTransition);
        }
    }
    Ok(())
}

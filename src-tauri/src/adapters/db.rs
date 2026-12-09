//! SQLite is confined to one OS thread. Async callers only exchange messages.
use std::{path::PathBuf, sync::Mutex, thread, time::Duration};

use rusqlite::OptionalExtension;
use rusqlite::{params, Connection};
use tokio::sync::{mpsc, oneshot};

use crate::domain::{
    ActivityDay, ActivitySnapshot, AppResult, ConnectorKind, ConnectorStatus, ConnectorView,
    ContextCompaction, Mode, ModelTrendDay, ModelUsage, PlanCard, PlanDecision, PlanDraft,
    PlanStatus, ProjectView, RunChangeSummary, RunFileChange, RunMessage, RunMetrics, RunStatus,
    RunView, SessionDetail, SessionView, SubagentStatus, SubagentView, ToolCallView,
};

/// Seed id for the project that owns sessions migrated from pre-v4 databases.
/// The row is a normal project: it can be archived or deleted like any other.
pub const DEFAULT_PROJECT_ID: i64 = 1;

type Operation = Box<dyn FnOnce(&mut Connection) + Send>;

/// (seq, kind, text, tool_index, started_at, ended_at) for a run_parts insert.
type RunPartRow = (i64, String, String, Option<i64>, i64, Option<i64>);

enum Request {
    Execute(Operation),
    Shutdown(oneshot::Sender<AppResult<()>>),
}

pub struct Database {
    sender: mpsc::Sender<Request>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Database {
    pub async fn open(path: PathBuf) -> AppResult<Self> {
        let (sender, mut receiver) = mpsc::channel::<Request>(64);
        let (ready_tx, ready_rx) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("maestro-sqlite".into())
            .spawn(move || {
                let mut connection = match initialize(path) {
                    Ok(connection) => {
                        let _ = ready_tx.send(Ok(()));
                        connection
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                while let Some(request) = receiver.blocking_recv() {
                    match request {
                        Request::Execute(operation) => operation(&mut connection),
                        Request::Shutdown(reply) => {
                            let result = connection.close().map_err(|(_, error)| error.to_string());
                            let _ = reply.send(result);
                            return;
                        }
                    }
                }
            })
            .map_err(|error| error.to_string())?;

        let database = Self {
            sender,
            thread: Mutex::new(Some(worker)),
        };
        ready_rx
            .await
            .map_err(|_| "Database initialization stopped".to_string())??;
        Ok(database)
    }

    async fn call<T, F>(&self, operation: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> AppResult<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender
            .send(Request::Execute(Box::new(move |connection| {
                let _ = reply_tx.send(operation(connection));
            })))
            .await
            .map_err(|_| "Database worker is closed".to_string())?;
        reply_rx
            .await
            .map_err(|_| "Database worker stopped before replying".to_string())?
    }

    #[cfg(test)]
    pub async fn create_run(&self, prompt: String, mode: Mode) -> AppResult<i64> {
        let session = self.create_session().await?;
        self.create_run_in_session(session.id, prompt, mode, Vec::new())
            .await
    }

    #[cfg(test)]
    pub async fn create_session(&self) -> AppResult<SessionView> {
        self.create_session_in_project(DEFAULT_PROJECT_ID).await
    }

    pub async fn create_session_in_project(&self, project_id: i64) -> AppResult<SessionView> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let changed = transaction
                .execute(
                    "INSERT INTO sessions (title, project_id)
                     SELECT '新会话', ?1 WHERE EXISTS
                     (SELECT 1 FROM projects WHERE id = ?1 AND archived_at IS NULL)",
                    [project_id],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Project is missing or archived".into());
            }
            let session_id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "INSERT INTO session_branches (session_id, name) VALUES (?1, 'main')",
                    [session_id],
                )
                .map_err(db_error)?;
            let branch_id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "UPDATE sessions SET active_branch_id = ?2 WHERE id = ?1",
                    params![session_id, branch_id],
                )
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            read_session_view(connection, session_id)
        })
        .await
    }

    pub async fn set_session_archived(
        &self,
        session_id: i64,
        archived: bool,
    ) -> AppResult<SessionView> {
        self.call(move |connection| {
            let running: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id = ?1 AND status = 'running')",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if archived && running {
                return Err("Cannot archive a session with an active run".into());
            }
            let changed = connection
                .execute(
                    "UPDATE sessions SET archived_at = CASE WHEN ?2 THEN unixepoch() ELSE NULL END
                     WHERE id = ?1",
                    params![session_id, archived],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Session not found".into());
            }
            read_session_view(connection, session_id)
        })
        .await
    }

    pub async fn rename_session(&self, session_id: i64, title: String) -> AppResult<SessionView> {
        let title = title.trim().to_string();
        if title.is_empty() || title.chars().count() > 200 {
            return Err("Session title must contain 1–200 characters".into());
        }
        self.call(move |connection| {
            let changed = connection
                .execute(
                    "UPDATE sessions SET title = ?2, updated_at = unixepoch() WHERE id = ?1",
                    params![session_id, title],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Session not found".into());
            }
            read_session_view(connection, session_id)
        })
        .await
    }

    pub async fn list_projects(&self) -> AppResult<Vec<ProjectView>> {
        self.call(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, name, path, (archived_at IS NOT NULL), created_at
                     FROM projects ORDER BY created_at, id",
                )
                .map_err(db_error)?;
            let rows = statement.query_map([], project_row).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    /// First unarchived project in creation order; the fallback home for a new
    /// session when the caller did not pin a project.
    pub async fn first_active_project_id(&self) -> AppResult<Option<i64>> {
        self.call(|connection| {
            connection
                .query_row(
                    "SELECT id FROM projects WHERE archived_at IS NULL ORDER BY created_at, id LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)
        })
        .await
    }

    pub async fn create_project(
        &self,
        name: String,
        path: Option<String>,
    ) -> AppResult<ProjectView> {
        let name = name.trim().to_string();
        if name.is_empty() || name.chars().count() > 128 {
            return Err("Project name must contain 1–128 characters".into());
        }
        let path = path
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if let Some(value) = &path {
            if value.chars().count() > 1024 {
                return Err("Project path is too long".into());
            }
            if !std::path::Path::new(value).is_dir() {
                return Err("Project path is not an existing directory".into());
            }
        }
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO projects (name, path) VALUES (?1, ?2)",
                    params![name, path],
                )
                .map_err(db_error)?;
            connection
                .query_row(
                    "SELECT id, name, path, (archived_at IS NOT NULL), created_at
                     FROM projects WHERE id = ?1",
                    [connection.last_insert_rowid()],
                    project_row,
                )
                .map_err(db_error)
        })
        .await
    }

    pub async fn set_project_archived(
        &self,
        project_id: i64,
        archived: bool,
    ) -> AppResult<ProjectView> {
        self.call(move |connection| {
            let changed = connection
                .execute(
                    "UPDATE projects SET archived_at = CASE WHEN ?2 THEN unixepoch() ELSE NULL END
                     WHERE id = ?1",
                    params![project_id, archived],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Project not found".into());
            }
            connection
                .query_row(
                    "SELECT id, name, path, (archived_at IS NOT NULL), created_at
                     FROM projects WHERE id = ?1",
                    [project_id],
                    project_row,
                )
                .map_err(db_error)
        })
        .await
    }

    pub async fn delete_session(&self, session_id: i64) -> AppResult<()> {
        self.call(move |connection| {
            let running: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE status = 'running' AND session_id = ?1)",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if running {
                return Err("Cannot delete a session with an active run".into());
            }
            let transaction = connection.transaction().map_err(db_error)?;
            transaction
                .execute(
                    "DELETE FROM audit WHERE run_id IN (SELECT id FROM runs WHERE session_id = ?1)",
                    [session_id],
                )
                .map_err(db_error)?;
            for statement in [
                "DELETE FROM run_metrics WHERE session_id = ?1",
                "DELETE FROM plan_cards WHERE session_id = ?1",
                "DELETE FROM run_file_changes WHERE session_id = ?1",
                "DELETE FROM subagent_traces WHERE session_id = ?1",
                "DELETE FROM session_compactions WHERE session_id = ?1",
                "DELETE FROM run_messages WHERE session_id = ?1",
                "DELETE FROM runs WHERE session_id = ?1",
            ] {
                transaction.execute(statement, [session_id]).map_err(db_error)?;
            }
            let changed = transaction
                .execute("DELETE FROM sessions WHERE id = ?1", [session_id])
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Session not found".into());
            }
            transaction.commit().map_err(db_error)
        })
        .await
    }

    pub async fn update_project_name(&self, project_id: i64, name: String) -> AppResult<()> {
        let name = name.trim().to_string();
        if name.is_empty() || name.len() > 128 {
            return Err("项目名称为空或过长".into());
        }
        self.call(move |connection| {
            let changed = connection
                .execute(
                    "UPDATE projects SET name = ?1 WHERE id = ?2",
                    params![name, project_id],
                )
                .map_err(db_error)?;
            if changed == 0 {
                return Err("项目不存在".into());
            }
            Ok(())
        })
        .await
    }

    pub async fn update_project_path(&self, project_id: i64, path: String) -> AppResult<()> {
        let path = path.trim().to_string();
        if path.is_empty() || path.len() > 512 {
            return Err("项目路径为空或过长".into());
        }
        self.call(move |connection| {
            let changed = connection
                .execute(
                    "UPDATE projects SET path = ?1 WHERE id = ?2",
                    params![path, project_id],
                )
                .map_err(db_error)?;
            if changed == 0 {
                return Err("项目不存在".into());
            }
            Ok(())
        })
        .await
    }

    pub async fn delete_project(&self, project_id: i64) -> AppResult<()> {
        self.call(move |connection| {
            let running: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE status = 'running'
                     AND session_id IN (SELECT id FROM sessions WHERE project_id = ?1))",
                    [project_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if running {
                return Err("Cannot delete a project with an active run".into());
            }
            let transaction = connection.transaction().map_err(db_error)?;
            transaction
                .execute(
                    "DELETE FROM audit WHERE run_id IN
                     (SELECT id FROM runs WHERE session_id IN
                     (SELECT id FROM sessions WHERE project_id = ?1))",
                    [project_id],
                )
                .map_err(db_error)?;
            for statement in [
                "DELETE FROM run_metrics WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM plan_cards WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM run_file_changes WHERE project_id = ?1 OR session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM subagent_traces WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM session_compactions WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM run_messages WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM runs WHERE session_id IN
                 (SELECT id FROM sessions WHERE project_id = ?1)",
                "DELETE FROM sessions WHERE project_id = ?1",
            ] {
                transaction
                    .execute(statement, [project_id])
                    .map_err(db_error)?;
            }
            let changed = transaction
                .execute("DELETE FROM projects WHERE id = ?1", [project_id])
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Project not found".into());
            }
            transaction.commit().map_err(db_error)
        })
        .await
    }

    pub async fn create_run_in_session(
        &self,
        session_id: i64,
        prompt: String,
        mode: Mode,
        images: Vec<String>,
    ) -> AppResult<i64> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let changed = transaction.execute(
                "UPDATE sessions SET updated_at = unixepoch(), title = CASE
                 WHEN NOT EXISTS (SELECT 1 FROM runs WHERE session_id = ?1) THEN substr(?2, 1, 40)
                 ELSE title END WHERE id = ?1", params![session_id, prompt],
            ).map_err(db_error)?;
            if changed != 1 { return Err("Session not found".into()); }
            let images_json = if images.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&images).map_err(|error| error.to_string())?)
            };
            let branch_id: Option<i64> = transaction
                .query_row(
                    "SELECT active_branch_id FROM sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            let parent_run_id: Option<i64> = match branch_id {
                Some(branch) => transaction
                    .query_row(
                        "SELECT COALESCE(
                           (SELECT MAX(id) FROM runs WHERE session_id = ?1 AND branch_id = ?2 AND status != 'running'),
                           (SELECT fork_run_id FROM session_branches WHERE id = ?2)
                         )",
                        params![session_id, branch],
                        |row| row.get(0),
                    )
                    .map_err(db_error)?,
                None => None,
            };
            transaction
                .execute(
                    "INSERT INTO runs (prompt, mode, status, session_id, images, branch_id, parent_run_id) VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6)",
                    params![prompt, mode.as_str(), session_id, images_json, branch_id, parent_run_id],
                )
                .map_err(db_error)?;
            let id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, 'run_started', ?2)",
                    params![id, mode.as_str()],
                )
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            Ok(id)
        })
        .await
    }

    pub async fn finish_run(&self, run: RunView) -> AppResult<()> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let changed = transaction
                .execute(
                    "UPDATE runs SET status = ?1, output = ?2, error = ?3,
                     finished_at = unixepoch() WHERE id = ?4 AND status = 'running'",
                    params![run.status.as_str(), run.output, run.error, run.id],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Run is missing or already finished".into());
            }
            transaction.execute("UPDATE sessions SET updated_at = unixepoch() WHERE id = ?1", [run.session_id]).map_err(db_error)?;
            if matches!(run.status, RunStatus::Cancelled | RunStatus::Failed) {
                transaction.execute("UPDATE plan_cards SET status = 'invalidated' WHERE run_id = ?1 AND status = 'pending'", [run.id]).map_err(db_error)?;
            }
            transaction
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, 'run_finished', ?2)",
                    params![run.id, run.status.as_str()],
                )
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)
        })
        .await
    }

    /// Whether the canonical workspace path was explicitly trusted for
    /// loading project `.maestro/` assets.
    pub async fn is_workspace_trusted(&self, path: String) -> AppResult<bool> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT 1 FROM trusted_workspaces WHERE path = ?1",
                    [&path],
                    |_| Ok(()),
                )
                .map(|_| true)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(false),
                    other => Err(db_error(other)),
                })
        })
        .await
    }

    /// trusted_workspaces 全表——启动时载入内存副本，读路径不再逐次打 DB。
    pub async fn list_trusted_workspaces(&self) -> AppResult<Vec<String>> {
        self.call(move |connection| {
            let mut stmt = connection
                .prepare("SELECT path FROM trusted_workspaces")
                .map_err(db_error)?;
            let rows = stmt
                .query_map([], |row| row.get(0))
                .map_err(db_error)?
                .collect::<Result<Vec<String>, _>>()
                .map_err(db_error)?;
            Ok(rows)
        })
        .await
    }

    pub async fn trust_workspace(&self, path: String) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR IGNORE INTO trusted_workspaces (path) VALUES (?1)",
                    [&path],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// Persisted "always allow" rules for one project — seeded into a
    /// session's rule set on first use.
    pub async fn approval_rules_for_project(
        &self,
        project_id: i64,
    ) -> AppResult<Vec<crate::domain::ApprovalRule>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare("SELECT tool, pattern, prefix FROM approval_rules WHERE project_id = ?1 ORDER BY created_at")
                .map_err(db_error)?;
            let rows = statement
                .query_map([project_id], |row| {
                    Ok(crate::domain::ApprovalRule {
                        tool: row.get(0)?,
                        pattern: row.get(1)?,
                        prefix: row.get::<_, i64>(2)? != 0,
                    })
                })
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn save_approval_rule(
        &self,
        project_id: i64,
        rule: &crate::domain::ApprovalRule,
    ) -> AppResult<()> {
        let rule = rule.clone();
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT OR IGNORE INTO approval_rules (project_id, tool, pattern, prefix) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![project_id, rule.tool, rule.pattern, rule.prefix as i64],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn delete_approval_rule(
        &self,
        project_id: i64,
        rule: &crate::domain::ApprovalRule,
    ) -> AppResult<()> {
        let rule = rule.clone();
        self.call(move |connection| {
            connection
                .execute(
                    "DELETE FROM approval_rules WHERE project_id = ?1 AND tool = ?2 AND pattern = ?3 AND prefix = ?4",
                    rusqlite::params![project_id, rule.tool, rule.pattern, rule.prefix as i64],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn project_id_for_session(&self, session_id: i64) -> AppResult<Option<i64>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT project_id FROM sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(db_error(other)),
                })
        })
        .await
    }

    pub async fn record_mode(&self, mode: Mode) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO audit (action, detail) VALUES ('mode_changed', ?1)",
                    [mode.as_str()],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn list_runs(&self) -> AppResult<Vec<RunView>> {
        self.call(|connection| read_runs(connection, None)).await
    }

    pub async fn run_branch_info(&self, run_id: i64) -> AppResult<(Option<i64>, Option<i64>)> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT branch_id, parent_run_id FROM runs WHERE id = ?1",
                    [run_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(db_error)
        })
        .await
    }

    pub async fn list_session_branches(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::SessionBranch>> {
        self.call(move |connection| read_session_branches(connection, session_id))
            .await
    }

    pub async fn fork_session_from_run(
        &self,
        session_id: i64,
        run_id: i64,
        name: Option<String>,
    ) -> AppResult<crate::domain::SessionBranch> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let session = read_session_view(&transaction, session_id)?;
            if session.archived {
                return Err("Cannot fork an archived session".into());
            }
            let running: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id = ?1 AND status = 'running')",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if running {
                return Err("Cannot fork while a run is active".into());
            }
            let active_branch_id = session
                .active_branch_id
                .ok_or_else(|| "Session has no active branch".to_string())?;
            let (run_session, run_status, run_branch, run_prompt): (i64, String, Option<i64>, String) = transaction
                .query_row(
                    "SELECT session_id, status, branch_id, prompt FROM runs WHERE id = ?1",
                    [run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .map_err(db_error)?;
            if run_session != session_id {
                return Err("Run does not belong to this session".into());
            }
            if run_status == "running" {
                return Err("Cannot fork from a running run".into());
            }
            let branches = read_session_branches(&transaction, session_id)?;
            let runs = read_runs(&transaction, Some(session_id))?;
            let visible = crate::domain::visible_run_ids(active_branch_id, &branches, &runs);
            if !visible.contains(&run_id) {
                return Err("Run is not visible from the active branch".into());
            }
            let name = name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| derived_branch_name(&run_prompt, run_id));
            if name.chars().count() > 64 {
                return Err("Branch name must contain at most 64 characters".into());
            }
            let parent_branch_id = run_branch.or(Some(active_branch_id));
            transaction
                .execute(
                    "INSERT INTO session_branches (session_id,name,parent_branch_id,fork_run_id)
                     VALUES (?1,?2,?3,?4)",
                    params![session_id, name, parent_branch_id, run_id],
                )
                .map_err(db_error)?;
            let branch_id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, 'branch_forked', ?2)",
                    params![run_id, branch_id.to_string()],
                )
                .map_err(db_error)?;
            let branch = read_session_branch(&transaction, branch_id)?;
            transaction.commit().map_err(db_error)?;
            Ok(branch)
        })
        .await
    }

    pub async fn save_branch_summary(
        &self,
        branch_id: i64,
        through_run_id: i64,
        summary: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE session_branches SET summary = ?2, summary_through_run_id = ?3 WHERE id = ?1",
                    params![branch_id, summary, through_run_id],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn switch_session_branch(
        &self,
        session_id: i64,
        branch_id: i64,
    ) -> AppResult<SessionView> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            read_session_view(&transaction, session_id)?;
            let branch = read_session_branch(&transaction, branch_id)?;
            if branch.session_id != session_id {
                return Err("Branch does not belong to this session".into());
            }
            if branch.archived {
                return Err("Cannot switch to an archived branch".into());
            }
            let running: bool = transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id = ?1 AND status = 'running')",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if running {
                return Err("Cannot switch branches while a run is active".into());
            }
            transaction
                .execute(
                    "UPDATE sessions SET active_branch_id = ?2, updated_at = unixepoch() WHERE id = ?1",
                    params![session_id, branch_id],
                )
                .map_err(db_error)?;
            transaction
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (NULL, 'branch_switched', ?1)",
                    [branch_id.to_string()],
                )
                .map_err(db_error)?;
            let session = read_session_view(&transaction, session_id)?;
            transaction.commit().map_err(db_error)?;
            Ok(session)
        })
        .await
    }

    pub async fn list_sessions(&self) -> AppResult<Vec<SessionView>> {
        self.call(|connection| {
            let mut statement = connection
                .prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM sessions s
                     ORDER BY s.updated_at DESC, s.id DESC"
                ))
                .map_err(db_error)?;
            let rows = statement.query_map([], session_row).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn project_path_for_session(&self, session_id: i64) -> AppResult<Option<String>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT p.path FROM sessions s JOIN projects p ON p.id = s.project_id WHERE s.id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)
        })
        .await
    }

    pub async fn get_project(&self, id: i64) -> AppResult<Option<ProjectView>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT id, name, path, (archived_at IS NOT NULL), created_at FROM projects WHERE id = ?1",
                    [id],
                    project_row,
                )
                .optional()
                .map_err(db_error)
        })
        .await
    }

    /// 已消耗的调度触发次数（skipped 不算、manual 不算——max_runs 额度语义）。
    pub async fn count_scheduled_runs(&self, automation_id: i64) -> AppResult<i64> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM automation_runs WHERE automation_id = ?1 AND trigger_kind = 'scheduled' AND status != 'skipped'",
                    [automation_id],
                    |row| row.get(0),
                )
                .map_err(db_error)
        })
        .await
    }

    // ---- 自动任务（automations）----

    /// 创建任务。`next_run_at` 由调用方（IPC/调度器）按创建时刻预先算好。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_automation(
        &self,
        title: &str,
        prompt: &str,
        project_id: Option<i64>,
        schedule_json: &str,
        mode: &str,
        model_json: &str,
        end_date: Option<i64>,
        max_runs: Option<u32>,
        next_run_at: Option<i64>,
    ) -> AppResult<i64> {
        let title = title.to_string();
        let prompt = prompt.to_string();
        let schedule_json = schedule_json.to_string();
        let mode = mode.to_string();
        let model_json = model_json.to_string();
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO automations
                     (title, prompt, project_id, schedule_json, mode, model_json, end_date, max_runs, next_run_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        title, prompt, project_id, schedule_json, mode, model_json,
                        end_date, max_runs.map(i64::from), next_run_at,
                    ],
                )
                .map_err(db_error)?;
            Ok(connection.last_insert_rowid())
        })
        .await
    }

    /// 全字段更新（编辑器整表单保存）；`next_run_at` 由调用方按变更时刻重算。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_automation(
        &self,
        id: i64,
        title: &str,
        prompt: &str,
        schedule_json: &str,
        mode: &str,
        model_json: &str,
        end_date: Option<i64>,
        max_runs: Option<u32>,
        next_run_at: Option<i64>,
    ) -> AppResult<()> {
        let title = title.to_string();
        let prompt = prompt.to_string();
        let schedule_json = schedule_json.to_string();
        let mode = mode.to_string();
        let model_json = model_json.to_string();
        self.call(move |connection| {
            let changed = connection
                .execute(
                    "UPDATE automations SET title = ?2, prompt = ?3, schedule_json = ?4, mode = ?5,
                     model_json = ?6, end_date = ?7, max_runs = ?8, next_run_at = ?9,
                     consecutive_start_failures = 0, updated_at = unixepoch()
                     WHERE id = ?1",
                    rusqlite::params![
                        id, title, prompt, schedule_json, mode, model_json,
                        end_date, max_runs.map(i64::from), next_run_at,
                    ],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Automation not found".into());
            }
            Ok(())
        })
        .await
    }

    pub async fn delete_automation(&self, id: i64) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute("DELETE FROM automations WHERE id = ?1", [id])
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn get_automation(&self, id: i64) -> AppResult<Option<crate::domain::Automation>> {
        self.call(move |connection| read_automation(connection, id)).await
    }

    /// 全部任务（跨项目列表），附项目名与进行中标记。
    pub async fn list_automations(&self) -> AppResult<Vec<crate::domain::Automation>> {
        self.call(|connection| {
            let mut statement = connection
                .prepare("SELECT id FROM automations ORDER BY created_at, id")
                .map_err(db_error)?;
            let ids = statement
                .query_map([], |row| row.get::<_, i64>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            ids.into_iter()
                .map(|id| read_automation(connection, id)?.ok_or("Automation vanished".into()))
                .collect()
        })
        .await
    }

    /// 到点待触发任务：active 且 next_run_at ≤ now。
    pub async fn due_automations(&self, now: i64) -> AppResult<Vec<crate::domain::Automation>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id FROM automations WHERE status = 'active' AND next_run_at IS NOT NULL AND next_run_at <= ?1
                     ORDER BY next_run_at, id",
                )
                .map_err(db_error)?;
            let ids = statement
                .query_map([now], |row| row.get::<_, i64>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            ids.into_iter()
                .map(|id| read_automation(connection, id)?.ok_or("Automation vanished".into()))
                .collect()
        })
        .await
    }

    /// active 且 next_run_at 显著过期（启动补记 skipped 扫描）。
    pub async fn stale_automations(&self, before: i64) -> AppResult<Vec<crate::domain::Automation>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id FROM automations WHERE status = 'active' AND next_run_at IS NOT NULL AND next_run_at < ?1
                     ORDER BY next_run_at, id",
                )
                .map_err(db_error)?;
            let ids = statement
                .query_map([before], |row| row.get::<_, i64>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            ids.into_iter()
                .map(|id| read_automation(connection, id)?.ok_or("Automation vanished".into()))
                .collect()
        })
        .await
    }

    /// 状态机迁移（pause/resume/complete/failure）；resume 时由调用方重算 next_run_at。
    pub async fn set_automation_status(
        &self,
        id: i64,
        status: &str,
        next_run_at: Option<i64>,
    ) -> AppResult<()> {
        let status = status.to_string();
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE automations SET status = ?2, next_run_at = ?3, updated_at = unixepoch() WHERE id = ?1",
                    rusqlite::params![id, status, next_run_at],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 触发后调度状态推进：重排 next / 计数 / 清零启动失败。
    /// 刻意不触碰 updated_at——它是调度相位锚点（Interval 起算点），
    /// 只能随用户编辑变更，否则间隔触发逐次漂移。
    pub async fn advance_automation_schedule(
        &self,
        id: i64,
        next_run_at: Option<i64>,
        increment_run_count: bool,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE automations SET next_run_at = ?2,
                     run_count = run_count + ?3,
                     consecutive_start_failures = 0
                     WHERE id = ?1",
                    rusqlite::params![id, next_run_at, if increment_run_count { 1 } else { 0 }],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 启动失败退避：重排 next（退避时刻）并累加连续失败；达上限由调用方置 failure。
    pub async fn record_start_failure(&self, id: i64, retry_at: Option<i64>) -> AppResult<i64> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE automations SET next_run_at = ?2,
                     consecutive_start_failures = consecutive_start_failures + 1
                     WHERE id = ?1",
                    rusqlite::params![id, retry_at],
                )
                .map_err(db_error)?;
            connection
                .query_row(
                    "SELECT consecutive_start_failures FROM automations WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(db_error)
        })
        .await
    }

    /// 触发时插入 running 历史行。
    pub async fn insert_automation_run(
        &self,
        automation_id: i64,
        run_id: Option<i64>,
        session_id: Option<i64>,
        trigger_kind: &str,
        triggered_at: i64,
    ) -> AppResult<i64> {
        let trigger_kind = trigger_kind.to_string();
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO automation_runs (automation_id, run_id, session_id, trigger_kind, status, triggered_at)
                     VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
                    rusqlite::params![automation_id, run_id, session_id, trigger_kind, triggered_at],
                )
                .map_err(db_error)?;
            Ok(connection.last_insert_rowid())
        })
        .await
    }

    /// 插入立即终态的历史行（skipped/启动即失败）。
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_finished_automation_run(
        &self,
        automation_id: i64,
        trigger_kind: &str,
        status: &str,
        error: Option<&str>,
        triggered_at: i64,
    ) -> AppResult<i64> {
        let trigger_kind = trigger_kind.to_string();
        let status = status.to_string();
        let error = error.map(str::to_string);
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO automation_runs (automation_id, trigger_kind, status, error, triggered_at, finished_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    rusqlite::params![automation_id, trigger_kind, status, error, triggered_at],
                )
                .map_err(db_error)?;
            Ok(connection.last_insert_rowid())
        })
        .await
    }

    /// finish 联动：按 run_id 终结进行中的历史行。返回受影响行数。
    pub async fn finalize_automation_run_by_run_id(
        &self,
        run_id: i64,
        status: &str,
        error: Option<&str>,
        finished_at: i64,
    ) -> AppResult<usize> {
        let status = status.to_string();
        let error = error.map(str::to_string);
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE automation_runs SET status = ?2, error = COALESCE(?3, error), finished_at = ?4
                     WHERE run_id = ?1 AND status = 'running'",
                    rusqlite::params![run_id, status, error, finished_at],
                )
                .map_err(db_error)
        })
        .await
    }

    /// 任务是否存在进行中的运行（并发闸）。
    pub async fn active_automation_run(&self, automation_id: i64) -> AppResult<bool> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM automation_runs WHERE automation_id = ?1 AND status = 'running')",
                    [automation_id],
                    |row| row.get(0),
                )
                .map_err(db_error)
        })
        .await
    }

    /// 任务历史（新到旧）。
    pub async fn automation_history(
        &self,
        automation_id: i64,
    ) -> AppResult<Vec<crate::domain::AutomationRun>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, automation_id, run_id, session_id, trigger_kind, status, error, triggered_at, finished_at
                     FROM automation_runs WHERE automation_id = ?1 ORDER BY id DESC LIMIT 200",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map([automation_id], automation_run_row)
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            Ok(rows)
        })
        .await
    }

    pub async fn delete_automation_run_record(&self, id: i64) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute("DELETE FROM automation_runs WHERE id = ?1", [id])
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 自动化会话打标：创建时写入 automation_id。
    pub async fn create_automation_session(
        &self,
        project_id: i64,
        automation_id: i64,
        title: &str,
    ) -> AppResult<SessionView> {
        let title = title.to_string();
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let changed = transaction
                .execute(
                    "INSERT INTO sessions (title, project_id, automation_id)
                     SELECT ?2, ?1, ?3 WHERE EXISTS
                     (SELECT 1 FROM projects WHERE id = ?1 AND archived_at IS NULL)",
                    rusqlite::params![project_id, title, automation_id],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Project is missing or archived".into());
            }
            let session_id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "INSERT INTO session_branches (session_id, name) VALUES (?1, 'main')",
                    [session_id],
                )
                .map_err(db_error)?;
            let branch_id = transaction.last_insert_rowid();
            transaction
                .execute(
                    "UPDATE sessions SET active_branch_id = ?2 WHERE id = ?1",
                    rusqlite::params![session_id, branch_id],
                )
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            read_session_view(connection, session_id)
        })
        .await
    }

    /// 侧栏过滤/徽标用：会话的 automation 归属。
    pub async fn automation_id_for_session(&self, session_id: i64) -> AppResult<Option<i64>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT automation_id FROM sessions WHERE id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)
                .map(|value| value.flatten())
        })
        .await
    }

    pub async fn session_detail(&self, session_id: i64) -> AppResult<SessionDetail> {
        self.call(move |connection| {
            let session = read_session_view(connection, session_id)?;
            let runs = read_runs(connection, Some(session_id))?;
            let mut statement = connection.prepare(
                "SELECT id, session_id, run_id, status, draft FROM plan_cards WHERE session_id = ?1 ORDER BY id"
            ).map_err(db_error)?;
            let rows = statement.query_map([session_id], plan_row).map_err(db_error)?;
            let plans = rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?;
            let metrics = read_metrics(connection, session_id)?;
            let mut parts: std::collections::HashMap<i64, Vec<crate::domain::RunPart>> = std::collections::HashMap::new();
            let mut parts_statement = connection.prepare(
                "SELECT run_id, kind, text, tool_index, started_at, ended_at FROM run_parts
                 WHERE run_id IN (SELECT id FROM runs WHERE session_id = ?1) ORDER BY run_id, seq"
            ).map_err(db_error)?;
            let parts_rows = parts_statement
                .query_map([session_id], |row| {
                    let run_id: i64 = row.get(0)?;
                    Ok((run_id, crate::domain::RunPart {
                        kind: row.get(1)?,
                        text: row.get(2)?,
                        index: row.get::<_, Option<i64>>(3)?.map(|value| value as usize),
                        started_at: row.get(4)?,
                        ended_at: row.get(5)?,
                    }))
                })
                .map_err(db_error)?;
            for row in parts_rows {
                let (run_id, part) = row.map_err(db_error)?;
                parts.entry(run_id).or_default().push(part);
            }
            let mut reasoning: std::collections::HashMap<i64, Vec<crate::domain::ReasoningSegment>> = std::collections::HashMap::new();
            let mut reasoning_statement = connection.prepare(
                "SELECT id, reasoning_json FROM runs WHERE session_id = ?1 AND reasoning_json != '[]'"
            ).map_err(db_error)?;
            let reasoning_rows = reasoning_statement
                .query_map([session_id], |row| {
                    let run_id: i64 = row.get(0)?;
                    let json: String = row.get(1)?;
                    Ok((run_id, serde_json::from_str::<Vec<crate::domain::ReasoningSegment>>(&json).unwrap_or_default()))
                })
                .map_err(db_error)?;
            for row in reasoning_rows {
                let (run_id, segments) = row.map_err(db_error)?;
                if !segments.is_empty() { reasoning.insert(run_id, segments); }
            }
            let mut tool_statement = connection.prepare(
                "SELECT run_id, action, detail FROM audit WHERE action IN ('tool_allowed','tool_blocked')
                 AND run_id IN (SELECT id FROM runs WHERE session_id = ?1) ORDER BY id"
            ).map_err(db_error)?;
            let tools = tool_statement
                .query_map([session_id], |row| {
                    let detail: String = row.get(2)?;
                    let (tool, reason) = detail.split_once(": ").unwrap_or((detail.as_str(), ""));
                    let (subagent_id, reason) = if tool == "spawn_subagent" {
                        match reason.split_once(" · ") {
                            Some((id, rest)) if id.starts_with("sa-") => {
                                (Some(id.to_string()), rest.to_string())
                            }
                            _ => (None, reason.to_string()),
                        }
                    } else {
                        (None, reason.to_string())
                    };
                    Ok(crate::domain::ToolCallView {
                        run_id: row.get(0)?,
                        tool: tool.to_string(),
                        detail: reason,
                        allowed: row.get::<_, String>(1)? == "tool_allowed",
                        blocked: (row.get::<_, String>(1)? == "tool_blocked").then_some(true),
                        subagent_id,
                        pending: None,
                        target: None,
                    })
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            let compactions = {
                let mut statement = connection
                    .prepare("SELECT operation_id, session_id, through_run_id, summary, trigger, status, pre_tokens, post_tokens, created_at FROM session_compactions WHERE session_id=?1 ORDER BY created_at")
                    .map_err(db_error)?;
                let rows = statement.query_map([session_id], compaction_row).map_err(db_error)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?
            };
            let run_messages = {
                let mut statement = connection
                    .prepare("SELECT run_id, session_id, seq, role, content, tool_calls, tool_call_id, name, thinking, is_error FROM run_messages WHERE session_id=?1 ORDER BY run_id, seq")
                    .map_err(db_error)?;
                let rows = statement.query_map([session_id], run_message_row).map_err(db_error)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?
            };
            let mut run_images: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
            {
                let mut statement = connection
                    .prepare("SELECT id, images FROM runs WHERE session_id=?1 AND images IS NOT NULL")
                    .map_err(db_error)?;
                let rows = statement
                    .query_map([session_id], |row| {
                        let json: String = row.get(1)?;
                        Ok((row.get::<_, i64>(0)?, serde_json::from_str::<Vec<String>>(&json).unwrap_or_default()))
                    })
                    .map_err(db_error)?;
                for row in rows {
                    let (run_id, images) = row.map_err(db_error)?;
                    if !images.is_empty() {
                        run_images.insert(run_id, images);
                    }
                }
            }
            let branches = read_session_branches(connection, session_id)?;
            let detail = SessionDetail { session: session.clone(), runs, plans, metrics, tools, compactions, run_messages, reasoning, parts, run_images };
            Ok(crate::domain::filter_detail_to_branch(
                detail,
                &branches,
                session.active_branch_id,
            ))
        }).await
    }

    pub async fn insert_subagent_trace(&self, trace: SubagentView) -> AppResult<()> {
        self.call(move |connection| {
            let tools = serde_json::to_string(&trace.tools).map_err(|error| error.to_string())?;
            connection
                .execute(
                    "INSERT INTO subagent_traces
                     (id, run_id, session_id, agent, description, prompt, model, status, summary,
                      error, content, tool_count, input_tokens, output_tokens,
                      reasoning_tokens, first_token_ms, elapsed_ms, decode_ms, decode_tokens,
                      last_input_tokens, started_at, finished_at, tools)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                             ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
                    params![
                        trace.id,
                        trace.run_id,
                        trace.session_id,
                        trace.agent,
                        trace.description,
                        trace.prompt,
                        trace.model,
                        trace.status.as_str(),
                        trace.summary,
                        trace.error,
                        trace.content,
                        trace.tool_count as i64,
                        trace.input_tokens.map(|value| value as i64),
                        trace.output_tokens.map(|value| value as i64),
                        trace.reasoning_tokens.map(|value| value as i64),
                        trace.first_token_ms.map(|value| value as i64),
                        trace.elapsed_ms as i64,
                        trace.decode_ms as i64,
                        trace.decode_tokens as i64,
                        trace.last_input_tokens.map(|value| value as i64),
                        trace.started_at,
                        trace.finished_at,
                        tools,
                    ],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish_subagent_trace(
        &self,
        id: String,
        status: SubagentStatus,
        summary: String,
        error: Option<String>,
        content: String,
        tools: Vec<ToolCallView>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        first_token_ms: Option<u64>,
        elapsed_ms: u64,
        decode_ms: u64,
        decode_tokens: u64,
        last_input_tokens: Option<u64>,
        finished_at: i64,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let tool_count = tools.len() as i64;
            let tools = serde_json::to_string(&tools).map_err(|error| error.to_string())?;
            let changed = connection
                .execute(
                    "UPDATE subagent_traces SET status = ?2, summary = ?3, error = ?4, content = ?5,
                     tool_count = ?6, input_tokens = ?7, output_tokens = ?8,
                     reasoning_tokens = ?11, first_token_ms = ?12, elapsed_ms = ?13, decode_ms = ?15,
                     decode_tokens = ?16, last_input_tokens = ?14,
                     finished_at = ?9, tools = ?10
                     WHERE id = ?1",
                    params![
                        id,
                        status.as_str(),
                        summary,
                        error,
                        content,
                        tool_count,
                        input_tokens.map(|value| value as i64),
                        output_tokens.map(|value| value as i64),
                        finished_at,
                        tools,
                        reasoning_tokens.map(|value| value as i64),
                        first_token_ms.map(|value| value as i64),
                        elapsed_ms as i64,
                        last_input_tokens.map(|value| value as i64),
                        decode_ms as i64,
                        decode_tokens as i64,
                    ],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err("Subagent trace not found".into());
            }
            Ok(())
        })
        .await
    }

    pub async fn list_subagent_traces(&self, session_id: i64) -> AppResult<Vec<SubagentView>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, run_id, session_id, agent, description, prompt, model, status, summary,
                            error, content, tool_count, input_tokens, output_tokens,
                            reasoning_tokens, first_token_ms, elapsed_ms, decode_ms, decode_tokens,
                            last_input_tokens,
                            started_at, finished_at, tools
                     FROM subagent_traces WHERE session_id = ?1 ORDER BY started_at, id",
                )
                .map_err(db_error)?;
            let rows = statement.query_map([session_id], subagent_row).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    /// Newest reports first, capped for conversation-context injection.
    pub async fn save_run_messages(&self, messages: Vec<RunMessage>) -> AppResult<()> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            for message in messages {
                let tool_calls = message
                    .tool_calls
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| error.to_string())?;
                let thinking = message
                    .thinking
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| error.to_string())?;
                transaction
                    .execute(
                        "INSERT INTO run_messages (run_id, session_id, seq, role, content, tool_calls, tool_call_id, name, thinking, is_error)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                         ON CONFLICT(run_id, seq) DO UPDATE SET role=excluded.role, content=excluded.content,
                         tool_calls=excluded.tool_calls, tool_call_id=excluded.tool_call_id, name=excluded.name,
                         thinking=excluded.thinking, is_error=excluded.is_error",
                        params![message.run_id, message.session_id, message.seq, message.role,
                            message.content, tool_calls, message.tool_call_id, message.name,
                            thinking, message.is_error as i64],
                    )
                    .map_err(db_error)?;
            }
            transaction.commit().map_err(db_error)
        })
        .await
    }

    pub async fn save_compaction(&self, compaction: ContextCompaction) -> AppResult<()> {
        self.call(move |connection| {
            let pre = i64::try_from(compaction.pre_tokens).map_err(|_| "Invalid compaction tokens")?;
            let post = compaction.post_tokens.map(i64::try_from).transpose().map_err(|_| "Invalid compaction tokens")?;
            connection
                .execute(
                    "INSERT INTO session_compactions
                     (operation_id, session_id, through_run_id, summary, trigger, status, pre_tokens, post_tokens, created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                     ON CONFLICT(operation_id) DO UPDATE SET status=excluded.status, summary=excluded.summary,
                     through_run_id=excluded.through_run_id, post_tokens=excluded.post_tokens",
                    params![compaction.operation_id, compaction.session_id, compaction.through_run_id,
                        compaction.summary, compaction.trigger, compaction.status, pre, post, compaction.created_at],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn save_run_context_projection(
        &self,
        run_id: i64,
        session_id: i64,
        projection: crate::domain::ContextProjection,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let json = serde_json::to_string(&projection).map_err(|e| e.to_string())?;
            let replayed = serde_json::to_string(&projection.replayed_run_ids).map_err(|e| e.to_string())?;
            connection.execute(
                "INSERT INTO run_contexts (run_id,session_id,schema_version,projection_json,system_hash,prompt_hash,tools_hash,compaction_operation_id,replayed_run_ids,estimated_tokens) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(run_id) DO UPDATE SET projection_json=excluded.projection_json,system_hash=excluded.system_hash,prompt_hash=excluded.prompt_hash,tools_hash=excluded.tools_hash,compaction_operation_id=excluded.compaction_operation_id,replayed_run_ids=excluded.replayed_run_ids,estimated_tokens=excluded.estimated_tokens",
                params![run_id,session_id,projection.schema_version,json,projection.system_hash,projection.prompt_hash,projection.tools_hash,projection.compaction_operation_id,replayed,projection.estimated_tokens as i64],
            ).map_err(db_error)?;
            Ok(())
        }).await
    }

    pub async fn run_context_projection(
        &self,
        run_id: i64,
    ) -> AppResult<Option<crate::domain::ContextProjection>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT projection_json FROM run_contexts WHERE run_id=?1",
                    [run_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?
                .map(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
                .transpose()
        })
        .await
    }

    pub async fn list_compactions(&self, session_id: i64) -> AppResult<Vec<ContextCompaction>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare("SELECT operation_id, session_id, through_run_id, summary, trigger, status, pre_tokens, post_tokens, created_at FROM session_compactions WHERE session_id=?1 ORDER BY created_at")
                .map_err(db_error)?;
            let rows = statement.query_map([session_id], compaction_row).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn recent_subagent_reports(
        &self,
        session_id: i64,
        limit: i64,
    ) -> AppResult<Vec<SubagentView>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, run_id, session_id, agent, description, prompt, model, status, summary,
                            error, content, tool_count, input_tokens, output_tokens,
                            reasoning_tokens, first_token_ms, elapsed_ms, decode_ms, decode_tokens,
                            last_input_tokens,
                            started_at, finished_at, tools
                     FROM subagent_traces
                     WHERE session_id = ?1 AND summary != ''
                     ORDER BY started_at DESC, id DESC LIMIT ?2",
                )
                .map_err(db_error)?;
            let rows = statement.query_map(params![session_id, limit], subagent_row).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn create_plan(&self, run: RunView, draft: PlanDraft) -> AppResult<PlanCard> {
        draft.validate()?;
        let payload = serde_json::to_string(&draft).map_err(|error| error.to_string())?;
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            // 同一会话只应有一个待确认计划：修订版出现时，旧版本立即失效。
            // 这比在反馈发出时提前拒绝旧计划更安全——若修订 run 失败，旧计划
            // 在新计划真正产生前仍可作为回退继续审批。
            transaction.execute(
                "UPDATE plan_cards SET status = 'invalidated', decided_at = unixepoch()
                 WHERE session_id = ?1 AND status = 'pending'",
                [run.session_id],
            ).map_err(db_error)?;
            let changed = transaction.execute(
                "INSERT INTO plan_cards (session_id, run_id, draft, status)
                 SELECT session_id, id, ?1, 'pending' FROM runs WHERE id = ?2 AND session_id = ?3 AND status = 'running'",
                params![payload, run.id, run.session_id],
            ).map_err(db_error)?;
            if changed != 1 { return Err("Plan requires a matching active run".into()); }
            let id = transaction.last_insert_rowid();
            transaction.execute("INSERT INTO audit (run_id, action, detail) VALUES (?1, 'plan_created', ?2)", params![run.id, id.to_string()]).map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            Ok(PlanCard { id, session_id: run.session_id, run_id: run.id, status: PlanStatus::Pending, draft })
        }).await
    }

    pub async fn plan(&self, session_id: i64, plan_id: i64) -> AppResult<PlanCard> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT id, session_id, run_id, status, draft FROM plan_cards WHERE id = ?1 AND session_id = ?2",
                    params![plan_id, session_id],
                    plan_row,
                )
                .map_err(db_error)
        })
        .await
    }

    pub async fn decide_plan(
        &self,
        session_id: i64,
        plan_id: i64,
        decision: PlanDecision,
    ) -> AppResult<PlanCard> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let status = match decision {
                PlanDecision::Approve => PlanStatus::Approved,
                PlanDecision::Reject => PlanStatus::Rejected,
                PlanDecision::Revise => PlanStatus::Invalidated,
            };
            let changed = transaction.execute(
                "UPDATE plan_cards SET status = ?1, decided_at = unixepoch()
                 WHERE id = ?2 AND session_id = ?3 AND status = 'pending'
                 AND EXISTS (SELECT 1 FROM runs WHERE id = plan_cards.run_id AND status = 'completed')",
                params![status.as_str(), plan_id, session_id],
            ).map_err(db_error)?;
            if changed != 1 { return Err("Plan is missing, already decided, or its run has not completed".into()); }
            let plan = transaction.query_row(
                "SELECT id, session_id, run_id, status, draft FROM plan_cards WHERE id = ?1", [plan_id], plan_row
            ).map_err(db_error)?;
            transaction.execute("INSERT INTO audit (run_id, action, detail) VALUES (?1, 'plan_decided', ?2)", params![plan.run_id, format!("{plan_id}:{}", status.as_str())]).map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            Ok(plan)
        }).await
    }

    /// Persist one run's reasoning bursts (called once when the run finishes).
    pub async fn save_run_reasoning(
        &self,
        run_id: i64,
        segments: &[crate::domain::ReasoningSegment],
    ) -> AppResult<()> {
        let json = serde_json::to_string(segments)
            .map_err(|_| "reasoning serialize failed".to_string())?;
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE runs SET reasoning_json = ?1 WHERE id = ?2",
                    params![json, run_id],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// Persist one run's ordered timeline parts (called once when it finishes).
    pub async fn save_run_parts(
        &self,
        run_id: i64,
        parts: &[crate::domain::RunPart],
    ) -> AppResult<()> {
        let rows: Vec<RunPartRow> = parts
            .iter()
            .enumerate()
            .map(|(seq, part)| {
                (
                    seq as i64,
                    part.kind.clone(),
                    part.text.chars().take(16_384).collect(),
                    part.index.map(|value| value as i64),
                    part.started_at,
                    part.ended_at,
                )
            })
            .collect();
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            transaction
                .execute("DELETE FROM run_parts WHERE run_id = ?1", [run_id])
                .map_err(db_error)?;
            for (seq, kind, text, tool_index, started_at, ended_at) in rows {
                transaction
                    .execute(
                        "INSERT INTO run_parts (run_id, seq, kind, text, tool_index, started_at, ended_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![run_id, seq, kind, text, tool_index, started_at, ended_at],
                    )
                    .map_err(db_error)?;
            }
            transaction.commit().map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn record_tool(
        &self,
        run_id: i64,
        tool: String,
        reason: String,
        allowed: bool,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, ?2, ?3)",
                    params![
                        run_id,
                        if allowed {
                            "tool_allowed"
                        } else {
                            "tool_blocked"
                        },
                        format!("{tool}: {reason}")
                    ],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 异常取证：运行期不可归类于工具门禁的异常事件（如模型空轮），
    /// 以独立 action 写入 audit，事后可直接查证。
    pub async fn record_anomaly(
        &self,
        run_id: i64,
        action: String,
        detail: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, ?2, ?3)",
                    params![run_id, action, detail],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// Hook 触发审计回放（action='hook'）：`(id, run_id, detail, created_at)`
    /// 按时间倒序——UI 审计抽屉数据源。
    pub async fn list_hook_audit(&self, limit: i64) -> AppResult<Vec<(i64, i64, String, i64)>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT id, run_id, detail, created_at FROM audit
                     WHERE action = 'hook' ORDER BY id DESC LIMIT ?1",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map(params![limit], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .map_err(db_error)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(db_error)?);
            }
            Ok(out)
        })
        .await
    }

    /// 架构沙盘 Session 工具历史：`audit.action='tool_history'`，detail 为
    /// `{"tool","target"}` JSON —— 与 `tool_allowed` 展示行分开，避免迁移。
    pub async fn record_tool_history(
        &self,
        run_id: i64,
        tool: String,
        target: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let detail = serde_json::json!({ "tool": tool, "target": target }).to_string();
            connection
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, 'tool_history', ?2)",
                    params![run_id, detail],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 派发结局落库（`spawn_outcome`）：严格委托的结果感知——验收是否干净
    /// 通过不再靠父模型读摘要文本，而是机器可查的 outcome 字段。
    pub async fn record_spawn_outcome(
        &self,
        run_id: i64,
        target: String,
        outcome: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let detail = serde_json::json!({ "tool": "spawn_outcome", "target": target, "outcome": outcome }).to_string();
            connection
                .execute(
                    "INSERT INTO audit (run_id, action, detail) VALUES (?1, 'tool_history', ?2)",
                    params![run_id, detail],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    /// 一个 Session 跨全部 Run 的成功调用历史（架构 Requirement/Extension
    /// 满足度判定用）；子智能体的调用不写入父 Session。
    pub async fn session_tool_history(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::HistoryEntry>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT run_id, detail FROM audit WHERE action='tool_history'
                     AND run_id IN (SELECT id FROM runs WHERE session_id = ?1) ORDER BY id",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map([session_id], |row| {
                    let run_id: i64 = row.get(0)?;
                    let detail: String = row.get(1)?;
                    let parsed = serde_json::from_str::<serde_json::Value>(&detail)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    Ok(crate::domain::HistoryEntry {
                        run_id,
                        tool: parsed
                            .get("tool")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        target: parsed
                            .get("target")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        outcome: parsed
                            .get("outcome")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    })
                })
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn save_metrics(&self, metrics: RunMetrics) -> AppResult<()> {
        self.call(move |connection| {
            let input = metrics.input_tokens.map(i64::try_from).transpose().map_err(|_| "Provider token usage exceeds database range")?;
            let output = metrics.output_tokens.map(i64::try_from).transpose().map_err(|_| "Provider token usage exceeds database range")?;
            let elapsed = i64::try_from(metrics.elapsed_ms).map_err(|_| "Invalid elapsed time")?;
            let first = metrics.first_token_ms.map(i64::try_from).transpose().map_err(|_| "Invalid first-token time")?;
            let cache_hit = metrics.cache_hit_tokens.map(i64::try_from).transpose().map_err(|_| "Provider cache usage exceeds database range")?;
            let cache_write = metrics.cache_write_tokens.map(i64::try_from).transpose().map_err(|_| "Provider cache write exceeds database range")?;
            let reasoning = metrics.reasoning_tokens.map(i64::try_from).transpose().map_err(|_| "Provider reasoning usage exceeds database range")?;
            let attempts = i64::from(metrics.attempts);
            let last_input = metrics.last_input_tokens.map(i64::try_from).transpose().map_err(|_| "Provider token usage exceeds database range")?;
            let last_output = metrics.last_output_tokens.map(i64::try_from).transpose().map_err(|_| "Provider token usage exceeds database range")?;
            let last_elapsed = i64::try_from(metrics.last_elapsed_ms).map_err(|_| "Invalid elapsed time")?;
            let last_first = metrics.last_first_token_ms.map(i64::try_from).transpose().map_err(|_| "Invalid first-token time")?;
            let ttft_steps = i64::from(metrics.ttft_steps);
            let decode_ms = i64::try_from(metrics.decode_ms).map_err(|_| "Invalid decode time")?;
            let decode_tokens = i64::try_from(metrics.decode_tokens).map_err(|_| "Provider token usage exceeds database range")?;
            let tool_ms = i64::try_from(metrics.tool_ms).map_err(|_| "Invalid tool time")?;
            connection.execute("INSERT INTO run_metrics (run_id, session_id, provider, model, input_tokens, output_tokens, cache_hit_tokens, elapsed_ms, first_token_ms, cache_write_tokens, reasoning_tokens, attempts, last_input_tokens, last_output_tokens, last_elapsed_ms, last_first_token_ms, ttft_steps, decode_ms, decode_tokens, tool_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20) ON CONFLICT(run_id) DO UPDATE SET input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens, cache_hit_tokens=excluded.cache_hit_tokens, elapsed_ms=excluded.elapsed_ms, first_token_ms=excluded.first_token_ms, cache_write_tokens=excluded.cache_write_tokens, reasoning_tokens=excluded.reasoning_tokens, attempts=excluded.attempts, last_input_tokens=excluded.last_input_tokens, last_output_tokens=excluded.last_output_tokens, last_elapsed_ms=excluded.last_elapsed_ms, last_first_token_ms=excluded.last_first_token_ms, ttft_steps=excluded.ttft_steps, decode_ms=excluded.decode_ms, decode_tokens=excluded.decode_tokens, tool_ms=excluded.tool_ms",
                params![metrics.run_id, metrics.session_id, metrics.provider, metrics.model, input, output, cache_hit, elapsed, first, cache_write, reasoning, attempts, last_input, last_output, last_elapsed, last_first, ttft_steps, decode_ms, decode_tokens, tool_ms]).map_err(db_error)?;
            Ok(())
        }).await
    }

    /// repo map 缓存读取：workspace 作用域内全部行的 mtime + 符号。
    /// 行损坏（JSON 反序列化失败）静默跳过——下次扫描会以 mtime 未变为由
    /// 复用坏行；宁可跳过强制重解析，也不让一行坏数据哑掉整个地图。
    pub async fn repo_map_cache(
        &self,
        workspace_root: &str,
    ) -> AppResult<std::collections::HashMap<String, (i64, crate::adapters::repo_map::FileSymbols)>>
    {
        let root = workspace_root.to_string();
        self.call(move |connection| {
            let mut statement = connection
                .prepare("SELECT path, mtime, defs_json, refs_json FROM repo_symbols WHERE workspace_root = ?1")
                .map_err(db_error)?;
            let rows = statement
                .query_map(params![root], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
                })
                .map_err(db_error)?;
            let mut out = std::collections::HashMap::new();
            for row in rows.flatten() {
                let (path, mtime, defs_json, refs_json) = row;
                let (Ok(defs), Ok(refs)) = (
                    serde_json::from_str::<Vec<crate::adapters::repo_map::SymbolDef>>(&defs_json),
                    serde_json::from_str::<Vec<String>>(&refs_json),
                ) else { continue };
                out.insert(path, (mtime, crate::adapters::repo_map::FileSymbols { defs, refs }));
            }
            Ok(out)
        }).await
    }

    /// repo map 缓存写入：单文件 upsert（解析产出即落库）。
    pub async fn repo_map_upsert(
        &self,
        workspace_root: &str,
        path: &str,
        mtime: i64,
        symbols: &crate::adapters::repo_map::FileSymbols,
    ) -> AppResult<()> {
        let root = workspace_root.to_string();
        let rel = path.to_string();
        let defs_json = serde_json::to_string(&symbols.defs).map_err(|error| error.to_string())?;
        let refs_json = serde_json::to_string(&symbols.refs).map_err(|error| error.to_string())?;
        self.call(move |connection| {
            connection.execute(
                "INSERT INTO repo_symbols (workspace_root, path, mtime, defs_json, refs_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (workspace_root, path) DO UPDATE SET
                   mtime = excluded.mtime, defs_json = excluded.defs_json, refs_json = excluded.refs_json",
                params![root, rel, mtime, defs_json, refs_json],
            ).map_err(db_error)?;
            Ok(())
        }).await
    }

    /// repo map 缓存清理：删除 workspace 作用域内已不存在文件的行。
    /// live 为空时清空该 workspace 全部行（目录已无源文件）。
    pub async fn repo_map_prune(&self, workspace_root: &str, live: &[String]) -> AppResult<()> {
        let root = workspace_root.to_string();
        let live_json = serde_json::to_string(live).map_err(|error| error.to_string())?;
        self.call(move |connection| {
            // json_each 反 join：不在 live 列表内的行删除。
            connection
                .execute(
                    "DELETE FROM repo_symbols WHERE workspace_root = ?1
                 AND path NOT IN (SELECT value FROM json_each(?2))",
                    params![root, live_json],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_file_change(
        &self,
        run_id: i64,
        session_id: i64,
        path: String,
        added: i64,
        removed: i64,
        before: String,
        after: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let rows = connection.execute(
                "INSERT INTO run_file_changes (run_id, session_id, project_id, path, added, removed, before, after)
                 SELECT ?1, ?2, s.project_id, ?3, ?4, ?5, ?6, ?7 FROM sessions s WHERE s.id = ?2",
                params![run_id, session_id, path, added, removed, before, after],
            ).map_err(db_error)?;
            // INSERT ... SELECT 在 session 缺失时插入 0 行且不算错误——
            // 显式校验，改动记录不能再静默丢失。
            if rows == 0 {
                return Err(format!("record_file_change: session {session_id} missing"));
            }
            Ok(())
        }).await
    }

    pub async fn run_change_summary(&self, run_id: i64) -> AppResult<RunChangeSummary> {
        self.call(move |connection| {
            connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(added),0), COALESCE(SUM(removed),0),
                        CASE WHEN COUNT(*) > 0 AND COUNT(reverted_at) = COUNT(*) THEN 'reverted' ELSE 'applied' END
                 FROM (SELECT path, SUM(added) added, SUM(removed) removed, MAX(reverted_at) reverted_at
                       FROM run_file_changes WHERE run_id = ?1 GROUP BY path)",
                [run_id],
                |row| Ok(RunChangeSummary {
                    files: row.get(0)?, additions: row.get(1)?, deletions: row.get(2)?, state: row.get(3)?,
                }),
            ).map_err(db_error)
        }).await
    }

    pub async fn change_narrative(
        &self,
        run_id: i64,
    ) -> AppResult<Option<crate::domain::RunChangeNarrative>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT run_id,status,text FROM run_change_narratives WHERE run_id=?1",
                    [run_id],
                    |row| {
                        Ok(crate::domain::RunChangeNarrative {
                            run_id: row.get(0)?,
                            status: row.get(1)?,
                            text: row.get(2)?,
                        })
                    },
                )
                .optional()
                .map_err(db_error)
        })
        .await
    }

    pub async fn record_change_narrative(
        &self,
        run_id: i64,
        session_id: i64,
        status: String,
        text: String,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection.execute("INSERT INTO run_change_narratives (run_id,session_id,status,text) VALUES (?1,?2,?3,?4) ON CONFLICT(run_id) DO UPDATE SET status=excluded.status,text=excluded.text", params![run_id,session_id,status,text]).map_err(db_error)?;
            Ok(())
        }).await
    }

    pub async fn mark_run_changes_reverted(&self, run_id: i64, paths: &[String]) -> AppResult<()> {
        let paths = paths.to_vec();
        self.call(move |connection| {
            for path in paths {
                connection.execute(
                    "UPDATE run_file_changes SET reverted_at = unixepoch() WHERE run_id = ?1 AND path = ?2 AND reverted_at IS NULL",
                    params![run_id, path],
                ).map_err(db_error)?;
            }
            Ok(())
        }).await
    }

    pub async fn run_changes(&self, run_id: i64) -> AppResult<Vec<RunFileChange>> {
        self.call(move |connection| {
            let mut statement = connection.prepare(
                "SELECT path, added, removed, before, after, created_at FROM run_file_changes WHERE run_id = ?1 ORDER BY id"
            ).map_err(db_error)?;
            let rows = statement.query_map([run_id], |row| Ok(RunFileChange {
                path: row.get(0)?, added: row.get(1)?, removed: row.get(2)?,
                before: row.get(3)?, after: row.get(4)?, created_at: row.get(5)?,
            })).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        }).await
    }

    pub async fn session_file_change_rows(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::SessionFileChangeRow>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT run_id, path, added, removed, before, after, created_at, reverted_at
                 FROM run_file_changes WHERE session_id = ?1 ORDER BY id",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map([session_id], |row| {
                    Ok(crate::domain::SessionFileChangeRow {
                        run_id: row.get(0)?,
                        path: row.get(1)?,
                        added: row.get(2)?,
                        removed: row.get(3)?,
                        before: row.get(4)?,
                        after: row.get(5)?,
                        created_at: row.get(6)?,
                        reverted_at: row.get(7)?,
                    })
                })
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn activity_snapshot(&self, project_id: Option<i64>) -> AppResult<ActivitySnapshot> {
        self.call(move |connection| {
            // 日界按本地时区切（此前 UTC 会让 +8 零点后的改动记到前一天）。
            // project_id = -1 表示「不在项目中工作」视图：只统计 project_id
            // 为 NULL 的行，与项目视图互补、不重复也不漏。
            // token 口径按 provider 分：OpenAI 的 prompt_tokens 已含 cached、
            // completion 含 reasoning → input+output 即全量；Anthropic 的
            // input_tokens 不含 cache_read/cache_write → 必须加上，否则开了
            // cache_control 后低估 95%+。
            let mut statement = connection.prepare(
                "WITH RECURSIVE dates(d) AS (
                    SELECT date('now','localtime','-363 days')
                    UNION ALL SELECT date(d,'+1 day') FROM dates WHERE d < date('now','localtime')
                 )
                 SELECT d,
                   COALESCE((SELECT SUM(f.added + f.removed) FROM run_file_changes f
                     WHERE (?1 IS NULL OR (?1 = -1 AND f.project_id IS NULL) OR f.project_id = ?1)
                       AND date(f.created_at,'unixepoch','localtime') = d), 0),
                   COALESCE((SELECT SUM(COALESCE(m.input_tokens,0) + COALESCE(m.output_tokens,0)
                       + CASE WHEN m.provider = 'anthropic'
                           THEN COALESCE(m.cache_hit_tokens,0) + COALESCE(m.cache_write_tokens,0)
                           ELSE 0 END)
                     FROM run_metrics m JOIN runs r ON r.id = m.run_id JOIN sessions s ON s.id = m.session_id
                     WHERE (?1 IS NULL OR (?1 = -1 AND s.project_id IS NULL) OR s.project_id = ?1)
                       AND date(r.created_at,'unixepoch','localtime') = d), 0),
                   COALESCE((SELECT COUNT(*) FROM plan_cards p JOIN sessions s ON s.id = p.session_id
                     WHERE (?1 IS NULL OR (?1 = -1 AND s.project_id IS NULL) OR s.project_id = ?1)
                       AND p.status = 'approved'
                       AND p.decided_at IS NOT NULL AND date(p.decided_at,'unixepoch','localtime') = d), 0)
                 FROM dates",
            ).map_err(db_error)?;
            let rows = statement.query_map([project_id], |row| {
                let date: String = row.get(0)?;
                let lines: i64 = row.get(1)?;
                Ok(ActivityDay {
                    short_date: date.get(5..).unwrap_or(&date).to_string(),
                    date,
                    lines,
                    tokens: row.get(2)?,
                    plans: row.get(3)?,
                    level: if lines == 0 { 0 } else if lines < 45 { 1 } else if lines < 75 { 2 } else if lines < 100 { 3 } else { 4 },
                })
            }).map_err(db_error)?;
            let days = rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?;
            let start = days.first().map(|day| day.date.clone()).unwrap_or_default();
            let end = days.last().map(|day| day.date.clone()).unwrap_or_default();
            let total_lines = days.iter().map(|day| day.lines).sum();
            let total_tokens = days.iter().map(|day| day.tokens).sum();
            let approved_plans = days.iter().map(|day| day.plans).sum();
            let today_lines = days.last().map(|day| day.lines).unwrap_or(0);
            let peak_tokens = days.iter().map(|day| day.tokens).max().unwrap_or(0);
            let trend = days.iter().rev().take(30).rev().cloned().collect();
            let token_expr = "COALESCE(m.input_tokens,0) + COALESCE(m.output_tokens,0)
                + CASE WHEN m.provider = 'anthropic'
                    THEN COALESCE(m.cache_hit_tokens,0) + COALESCE(m.cache_write_tokens,0)
                    ELSE 0 END";
            let model_scope = "(?1 IS NULL OR (?1 = -1 AND s.project_id IS NULL) OR s.project_id = ?1)";
            let models = connection.prepare(&format!(
                "SELECT COALESCE(NULLIF(m.model,''),'(unknown)'), SUM({token_expr}), COUNT(*)
                 FROM run_metrics m JOIN sessions s ON s.id = m.session_id
                 WHERE {model_scope}
                 GROUP BY 1 ORDER BY 2 DESC",
            )).map_err(db_error)?.query_map([project_id], |row| {
                Ok(ModelUsage { model: row.get(0)?, tokens: row.get::<_, Option<i64>>(1)?.unwrap_or(0), runs: row.get(2)? })
            }).map_err(db_error)?.collect::<Result<Vec<_>, _>>().map_err(db_error)?;
            let model_trend = connection.prepare(&format!(
                "SELECT date(r.created_at,'unixepoch','localtime'), COALESCE(NULLIF(m.model,''),'(unknown)'), SUM({token_expr})
                 FROM run_metrics m JOIN runs r ON r.id = m.run_id JOIN sessions s ON s.id = m.session_id
                 WHERE {model_scope}
                   AND date(r.created_at,'unixepoch','localtime') >= date('now','localtime','-29 days')
                 GROUP BY 1, 2 ORDER BY 1",
            )).map_err(db_error)?.query_map([project_id], |row| {
                let date: String = row.get(0)?;
                Ok(ModelTrendDay {
                    short_date: date.get(5..).unwrap_or(&date).to_string(),
                    date,
                    model: row.get(1)?,
                    tokens: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                })
            }).map_err(db_error)?.collect::<Result<Vec<_>, _>>().map_err(db_error)?;
            let longest_run_ms = connection.prepare(&format!(
                "SELECT COALESCE(MAX(m.elapsed_ms),0) FROM run_metrics m JOIN sessions s ON s.id = m.session_id WHERE {model_scope}",
            )).map_err(db_error)?.query_row([project_id], |row| row.get(0)).map_err(db_error)?;
            Ok(ActivitySnapshot {
                source: "live", start, end, total_lines, approved_plans, total_tokens,
                peak_tokens, longest_run_ms,
                cost: None, today_lines, days, trend, models, model_trend,
            })
        }).await
    }

    pub async fn list_connectors(&self) -> AppResult<Vec<ConnectorView>> {
        self.call(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT c.id, c.kind, c.name, c.enabled, c.status, c.last_error,
                            c.poll_seconds, c.last_sync_at, c.created_at, c.updated_at,
                            (SELECT COUNT(*) FROM connector_resources r
                              WHERE r.connector_id = c.id AND r.selected = 1),
                            c.config_json
                     FROM connectors c ORDER BY c.id",
                )
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok(ConnectorView {
                        id: row.get(0)?,
                        kind: ConnectorKind::from_db(&row.get::<_, String>(1)?)
                            .unwrap_or(ConnectorKind::Trello),
                        name: row.get(2)?,
                        enabled: row.get::<_, i64>(3)? != 0,
                        status: ConnectorStatus::from_db(&row.get::<_, String>(4)?),
                        last_error: row.get(5)?,
                        poll_seconds: row.get::<_, i64>(6)?.max(0) as u64,
                        last_sync_at: row.get(7)?,
                        created_at: row.get(8)?,
                        updated_at: row.get(9)?,
                        resource_count: row.get::<_, i64>(10)?.max(0) as usize,
                        syncing: false,
                        config: row
                            .get::<_, Option<String>>(11)?
                            .and_then(|json| {
                                serde_json::from_str::<crate::domain::ConnectorConfig>(&json).ok()
                            })
                            .unwrap_or_else(|| {
                                crate::domain::ConnectorConfig::for_kind(
                                    ConnectorKind::from_db(
                                        &row.get::<_, String>(1).unwrap_or_default(),
                                    )
                                    .unwrap_or(ConnectorKind::Trello),
                                )
                            }),
                    })
                })
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn create_connector(
        &self,
        kind: ConnectorKind,
        name: String,
        enabled: bool,
        poll_seconds: u64,
        config_json: Option<String>,
    ) -> AppResult<i64> {
        self.call(move |connection| {
            connection
                .execute(
                    "INSERT INTO connectors(kind, name, enabled, status, poll_seconds, config_json)
                     VALUES (?1, ?2, ?3, 'disconnected', ?4, ?5)",
                    params![
                        kind.as_str(),
                        name,
                        enabled as i64,
                        poll_seconds as i64,
                        config_json
                    ],
                )
                .map_err(db_error)?;
            Ok(connection.last_insert_rowid())
        })
        .await
    }

    pub async fn update_connector(
        &self,
        id: i64,
        name: String,
        enabled: bool,
        poll_seconds: u64,
        config_json: Option<String>,
    ) -> AppResult<bool> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE connectors SET name=?2, enabled=?3, poll_seconds=?4, config_json=?5, updated_at=unixepoch() WHERE id=?1",
                    params![id, name, enabled as i64, poll_seconds as i64, config_json],
                )
                .map_err(db_error)
                .map(|changed| changed > 0)
        })
        .await
    }

    pub async fn connector_config(
        &self,
        id: i64,
    ) -> AppResult<Option<crate::domain::ConnectorConfig>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT kind, config_json FROM connectors WHERE id=?1",
                    [id],
                    |row| {
                        Ok((
                            ConnectorKind::from_db(&row.get::<_, String>(0)?)
                                .unwrap_or(ConnectorKind::Trello),
                            row.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_error)
                .map(|row| {
                    row.map(|(kind, json)| {
                        json.and_then(|value| {
                            serde_json::from_str::<crate::domain::ConnectorConfig>(&value).ok()
                        })
                        .unwrap_or_else(|| crate::domain::ConnectorConfig::for_kind(kind))
                    })
                })
        })
        .await
    }

    pub async fn delete_connector(&self, id: i64) -> AppResult<bool> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            transaction
                .execute(
                    "DELETE FROM connector_resources WHERE connector_id=?1",
                    [id],
                )
                .map_err(db_error)?;
            let changed = transaction
                .execute("DELETE FROM connectors WHERE id=?1", [id])
                .map_err(db_error)?;
            transaction.commit().map_err(db_error)?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn set_connector_enabled(&self, id: i64, enabled: bool) -> AppResult<bool> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE connectors SET enabled=?2, updated_at=unixepoch() WHERE id=?1",
                    params![id, enabled as i64],
                )
                .map_err(db_error)
                .map(|changed| changed > 0)
        })
        .await
    }

    pub async fn set_connector_state(
        &self,
        id: i64,
        status: ConnectorStatus,
        error: Option<String>,
        synced: bool,
    ) -> AppResult<()> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE connectors SET status=?2, last_error=?3, updated_at=unixepoch(),
                       last_sync_at = CASE WHEN ?4 THEN unixepoch() ELSE last_sync_at END
                     WHERE id=?1",
                    params![id, status.as_str(), error, synced as i64],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }

    pub async fn connector_count(&self) -> AppResult<usize> {
        self.call(|connection| {
            connection
                .query_row("SELECT COUNT(*) FROM connectors", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map(|count| count.max(0) as usize)
                .map_err(db_error)
        })
        .await
    }

    pub async fn connector_basics(&self, id: i64) -> AppResult<Option<(ConnectorKind, bool, u64)>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT kind, enabled, poll_seconds FROM connectors WHERE id=?1",
                    [id],
                    |row| {
                        Ok((
                            ConnectorKind::from_db(&row.get::<_, String>(0)?)
                                .unwrap_or(ConnectorKind::Trello),
                            row.get::<_, i64>(1)? != 0,
                            row.get::<_, i64>(2)?.max(0) as u64,
                        ))
                    },
                )
                .optional()
                .map_err(db_error)
        })
        .await
    }

    pub async fn selected_resource_keys(
        &self,
        connector_id: i64,
        resource_type: &'static str,
    ) -> AppResult<Vec<String>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare("SELECT resource_key FROM connector_resources WHERE connector_id=?1 AND resource_type=?2 AND selected=1 ORDER BY resource_key")
                .map_err(db_error)?;
            let rows = statement.query_map(params![connector_id, resource_type], |row| row.get(0)).map_err(db_error)?;
            rows.collect::<Result<Vec<String>, _>>().map_err(db_error)
        })
        .await
    }

    /// Replace the resource selection atomically. New rows are placeholders;
    /// the snapshot writer intentionally only UPDATEs existing selected rows
    /// so a resource deselected while a fetch is in flight cannot be resurrected.
    pub async fn set_resource_selection(
        &self,
        connector_id: i64,
        resource_type: &'static str,
        resources: Vec<(String, String, String)>,
    ) -> AppResult<()> {
        self.call(move |connection| {
            let transaction = connection.transaction().map_err(db_error)?;
            let existing: Vec<String> = {
                let mut statement = transaction
                    .prepare("SELECT resource_key FROM connector_resources WHERE connector_id=?1 AND resource_type=?2")
                    .map_err(db_error)?;
                let rows = statement
                    .query_map(params![connector_id, resource_type], |row| row.get(0))
                    .map_err(db_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_error)?;
                rows
            };
            for existing_id in existing {
                if !resources.iter().any(|(id, _, _)| id == &existing_id) {
                    transaction
                        .execute(
                            "DELETE FROM connector_resources WHERE connector_id=?1 AND resource_type=?2 AND resource_key=?3",
                            params![connector_id, resource_type, existing_id],
                        )
                        .map_err(db_error)?;
                }
            }
            for (id, name, url) in resources {
                transaction
                    .execute(
                        "INSERT INTO connector_resources(connector_id,resource_type,resource_key,name,url,selected)
                         VALUES (?1,?2,?3,?4,?5,1)
                         ON CONFLICT(connector_id,resource_type,resource_key)
                         DO UPDATE SET name=excluded.name,url=excluded.url,selected=1",
                        params![connector_id, resource_type, id, name, url],
                    )
                    .map_err(db_error)?;
            }
            transaction.commit().map_err(db_error)
        })
        .await
    }

    /// Write a resource snapshot payload. The payload is opaque JSON to the
    /// database; serialization and hashing happen in the kernel so this stays
    /// kind-agnostic.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_resource_snapshot(
        &self,
        connector_id: i64,
        resource_type: &'static str,
        resource_key: String,
        name: String,
        url: String,
        payload: String,
        cursor: Option<String>,
        partial: bool,
    ) -> AppResult<bool> {
        self.call(move |connection| {
            connection
                .execute(
                    "UPDATE connector_resources SET name=?4, url=?5, data_json=?6, action_cursor=?7,
                       synced_at=unixepoch(), partial=?8, error=NULL
                     WHERE connector_id=?1 AND resource_type=?2 AND resource_key=?3 AND selected=1",
                    params![
                        connector_id,
                        resource_type,
                        resource_key,
                        name,
                        url,
                        payload,
                        cursor,
                        partial as i64,
                    ],
                )
                .map_err(db_error)
                .map(|changed| changed > 0)
        })
        .await
    }

    /// Raw snapshot payload. Deserialization is the caller's job because the
    /// shape depends on the connector kind.
    pub async fn resource_data_json(
        &self,
        connector_id: i64,
        resource_type: &'static str,
        resource_key: String,
    ) -> AppResult<Option<String>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT data_json FROM connector_resources WHERE connector_id=?1 AND resource_type=?2 AND resource_key=?3 AND selected=1",
                    params![connector_id, resource_type, resource_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(db_error)
                .map(|value| value.flatten())
        })
        .await
    }

    pub async fn selected_resource_rows(
        &self,
        connector_id: i64,
        resource_type: &'static str,
    ) -> AppResult<Vec<(String, String, String)>> {
        self.call(move |connection| {
            let mut statement = connection
                .prepare("SELECT resource_key, name, url FROM connector_resources WHERE connector_id=?1 AND resource_type=?2 AND selected=1 ORDER BY name")
                .map_err(db_error)?;
            let rows = statement
                .query_map(params![connector_id, resource_type], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn resource_action_cursor(
        &self,
        connector_id: i64,
        resource_type: &'static str,
        resource_key: String,
    ) -> AppResult<Option<String>> {
        self.call(move |connection| {
            connection
                .query_row(
                    "SELECT action_cursor FROM connector_resources WHERE connector_id=?1 AND resource_type=?2 AND resource_key=?3",
                    params![connector_id, resource_type, resource_key],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(db_error)
                .map(|value| value.flatten())
        })
        .await
    }

    pub async fn connector_ids_enabled(&self) -> AppResult<Vec<i64>> {
        self.call(|connection| {
            let mut statement = connection
                .prepare("SELECT id FROM connectors WHERE enabled=1 ORDER BY id")
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| row.get(0))
                .map_err(db_error)?;
            rows.collect::<Result<Vec<i64>, _>>().map_err(db_error)
        })
        .await
    }

    pub async fn shutdown(&self) -> AppResult<()> {
        let worker = self
            .thread
            .lock()
            .map_err(|_| "Database thread lock poisoned")?
            .take();
        let Some(worker) = worker else { return Ok(()) };
        let (reply_tx, reply_rx) = oneshot::channel();
        let result = match self.sender.send(Request::Shutdown(reply_tx)).await {
            Ok(()) => reply_rx
                .await
                .unwrap_or_else(|_| Err("Database shutdown reply lost".into())),
            Err(_) => Err("Database worker already stopped".into()),
        };
        // Joining is not a SQLite operation; never block a Tokio worker on thread exit.
        tauri::async_runtime::spawn_blocking(move || worker.join())
            .await
            .map_err(|error| error.to_string())?
            .map_err(|_| "Database thread panicked".to_string())?;
        result
    }
}

fn db_error(error: rusqlite::Error) -> String {
    error.to_string()
}

fn read_metrics(connection: &Connection, session_id: i64) -> AppResult<Vec<RunMetrics>> {
    fn number(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
        row.get::<_, Option<i64>>(index)?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
            })
            .transpose()
    }
    let mut statement = connection.prepare("SELECT run_id, session_id, provider, model, input_tokens, output_tokens, cache_hit_tokens, elapsed_ms, first_token_ms, cache_write_tokens, reasoning_tokens, attempts, last_input_tokens, last_output_tokens, last_elapsed_ms, last_first_token_ms, ttft_steps, decode_ms, decode_tokens, tool_ms FROM run_metrics WHERE session_id=?1 ORDER BY run_id").map_err(db_error)?;
    let rows = statement
        .query_map([session_id], |row| {
            let elapsed = number(row, 7)?.unwrap_or(0);
            let first = number(row, 8)?;
            let output = number(row, 5)?;
            let stored_attempts = number(row, 11)?.unwrap_or(0) as u32;
            let attempts = if stored_attempts == 0 && first.is_some() {
                1
            } else {
                stored_attempts
            };
            let stored_ttft = number(row, 16)?.unwrap_or(0) as u32;
            let stored_decode_ms = number(row, 17)?.unwrap_or(0);
            let stored_decode_tokens = number(row, 18)?.unwrap_or(0);
            // v15 写入器保证 first>0 ⇒ ttft_steps≥1；first>0 而 ttft_steps=0
            // 只能是迁移前的旧行，对其按旧口径回退（不回填）。
            let legacy = first.is_some() && stored_ttft == 0;
            Ok(RunMetrics {
                run_id: row.get(0)?,
                session_id: row.get(1)?,
                provider: row.get(2)?,
                model: row.get(3)?,
                input_tokens: number(row, 4)?,
                output_tokens: output,
                cache_hit_tokens: number(row, 6)?,
                elapsed_ms: elapsed,
                first_token_ms: first,
                cache_write_tokens: number(row, 9)?,
                reasoning_tokens: number(row, 10)?,
                attempts,
                last_input_tokens: number(row, 12)?.or(number(row, 4)?),
                last_output_tokens: number(row, 13)?.or(output),
                last_elapsed_ms: number(row, 14)?
                    .filter(|value| *value > 0)
                    .unwrap_or(elapsed),
                last_first_token_ms: number(row, 15)?.or(first),
                ttft_steps: if legacy { attempts } else { stored_ttft },
                decode_ms: if legacy && output.is_some() {
                    elapsed.saturating_sub(first.unwrap_or(0))
                } else {
                    stored_decode_ms
                },
                decode_tokens: if legacy {
                    output.unwrap_or(0)
                } else {
                    stored_decode_tokens
                },
                tool_ms: number(row, 19)?.unwrap_or(0),
                live_surface_tokens: None,
            })
        })
        .map_err(db_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
}

const SESSION_COLUMNS: &str = "s.id, s.title, s.updated_at,
     (SELECT COUNT(*) FROM runs WHERE session_id = s.id), s.project_id, (s.archived_at IS NOT NULL), s.active_branch_id, s.automation_id";

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionView> {
    Ok(SessionView {
        id: row.get(0)?,
        title: row.get(1)?,
        updated_at: row.get(2)?,
        run_count: row.get(3)?,
        project_id: row.get(4)?,
        archived: row.get(5)?,
        active_branch_id: row.get(6)?,
        automation_id: row.get(7)?,
    })
}

fn automation_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<crate::domain::AutomationRun> {
    use crate::domain::{AutomationRunStatus, TriggerKind};
    let trigger = row.get::<_, String>(4)?;
    let status = row.get::<_, String>(5)?;
    Ok(crate::domain::AutomationRun {
        id: row.get(0)?,
        automation_id: row.get(1)?,
        run_id: row.get(2)?,
        session_id: row.get(3)?,
        trigger_kind: if trigger == "manual" { TriggerKind::Manual } else { TriggerKind::Scheduled },
        status: match status.as_str() {
            "succeeded" => AutomationRunStatus::Succeeded,
            "failed" => AutomationRunStatus::Failed,
            "stopped" => AutomationRunStatus::Stopped,
            "skipped" => AutomationRunStatus::Skipped,
            _ => AutomationRunStatus::Running,
        },
        error: row.get(6)?,
        triggered_at: row.get(7)?,
        finished_at: row.get(8)?,
    })
}

/// 组装 Automation 视图行：JSON 字段反序列化 + 项目名 + 进行中标记。
fn read_automation(connection: &Connection, id: i64) -> AppResult<Option<crate::domain::Automation>> {
    use crate::domain::{AutomationStatus, Mode};
    let row = connection
        .query_row(
            "SELECT a.id, a.title, a.prompt, a.project_id, a.schedule_json, a.mode, a.model_json,
             a.status, a.next_run_at, a.end_date, a.max_runs, a.run_count, a.consecutive_start_failures,
             a.created_at, a.updated_at,
             (SELECT name FROM projects WHERE id = a.project_id),
             EXISTS(SELECT 1 FROM automation_runs WHERE automation_id = a.id AND status = 'running')
             FROM automations a WHERE a.id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, i64>(14)?,
                    row.get::<_, Option<String>>(15)?,
                    row.get::<_, bool>(16)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?;
    let Some((
        id,
        title,
        prompt,
        project_id,
        schedule_json,
        mode,
        model_json,
        status,
        next_run_at,
        end_date,
        max_runs,
        run_count,
        consecutive_start_failures,
        created_at,
        updated_at,
        project_name,
        has_active_run,
    )) = row
    else {
        return Ok(None);
    };
    let schedule = serde_json::from_str(&schedule_json)
        .map_err(|reason| format!("自动化调度数据损坏：{reason}"))?;
    let model = serde_json::from_str(&model_json)
        .map_err(|reason| format!("自动化模型配置损坏：{reason}"))?;
    let mode = match mode.as_str() {
        "plan" => Mode::Plan,
        "confirm" => Mode::Confirm,
        "auto" => Mode::Auto,
        _ => Mode::Code,
    };
    Ok(Some(crate::domain::Automation {
        id,
        title,
        prompt,
        project_id,
        schedule,
        mode,
        model,
        status: AutomationStatus::parse(&status).unwrap_or(AutomationStatus::Active),
        next_run_at,
        end_date,
        max_runs: max_runs.map(|value| value.max(0) as u32),
        run_count,
        consecutive_start_failures,
        created_at,
        updated_at,
        has_active_run,
        project_name,
    }))
}

fn project_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectView> {
    Ok(ProjectView {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        archived: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn run_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunMessage> {
    let tool_calls: Option<String> = row.get(5)?;
    let thinking: Option<String> = row.get(8)?;
    Ok(RunMessage {
        run_id: row.get(0)?,
        session_id: row.get(1)?,
        seq: row.get(2)?,
        role: row.get(3)?,
        content: row.get(4)?,
        tool_calls: tool_calls.and_then(|value| serde_json::from_str(&value).ok()),
        tool_call_id: row.get(6)?,
        name: row.get(7)?,
        thinking: thinking.and_then(|value| serde_json::from_str(&value).ok()),
        is_error: row.get::<_, i64>(9)? != 0,
    })
}

fn compaction_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContextCompaction> {
    Ok(ContextCompaction {
        operation_id: row.get(0)?,
        session_id: row.get(1)?,
        through_run_id: row.get(2)?,
        summary: row.get(3)?,
        trigger: row.get(4)?,
        status: row.get(5)?,
        pre_tokens: row.get::<_, i64>(6)? as u64,
        post_tokens: row.get::<_, Option<i64>>(7)?.map(|value| value as u64),
        created_at: row.get(8)?,
    })
}

fn subagent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SubagentView> {
    let tools_json: String = row.get(22)?;
    let tools: Vec<ToolCallView> = serde_json::from_str(&tools_json).unwrap_or_default();
    Ok(SubagentView {
        id: row.get(0)?,
        run_id: row.get(1)?,
        session_id: row.get(2)?,
        agent: row.get(3)?,
        description: row.get(4)?,
        prompt: row.get(5)?,
        model: row.get(6)?,
        status: SubagentStatus::from_str(&row.get::<_, String>(7)?),
        summary: row.get(8)?,
        error: row.get(9)?,
        content: row.get(10)?,
        tool_count: row.get::<_, i64>(11)? as usize,
        input_tokens: row.get::<_, Option<i64>>(12)?.map(|value| value as u64),
        output_tokens: row.get::<_, Option<i64>>(13)?.map(|value| value as u64),
        reasoning_tokens: row.get::<_, Option<i64>>(14)?.map(|value| value as u64),
        first_token_ms: row.get::<_, Option<i64>>(15)?.map(|value| value as u64),
        elapsed_ms: row.get::<_, i64>(16)?.max(0) as u64,
        decode_ms: row.get::<_, Option<i64>>(17)?.unwrap_or(0).max(0) as u64,
        decode_tokens: row.get::<_, Option<i64>>(18)?.unwrap_or(0).max(0) as u64,
        last_input_tokens: row.get::<_, Option<i64>>(19)?.map(|value| value as u64),
        started_at: row.get(20)?,
        finished_at: row.get(21)?,
        reasoning: String::new(),
        tools,
    })
}

fn derived_branch_name(prompt: &str, run_id: i64) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return format!("分支 {run_id}");
    }
    let suffix = format!(" · #{run_id}");
    let suffix_len = suffix.chars().count();
    let budget = 64usize.saturating_sub(suffix_len + 1);
    let total = collapsed.chars().count();
    let mut title = collapsed.chars().take(budget).collect::<String>();
    if total > budget && budget > 0 {
        title.pop();
        title.push('…');
    }
    format!("{title}{suffix}")
}

fn session_branch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<crate::domain::SessionBranch> {
    Ok(crate::domain::SessionBranch {
        id: row.get(0)?,
        session_id: row.get(1)?,
        name: row.get(2)?,
        parent_branch_id: row.get(3)?,
        fork_run_id: row.get(4)?,
        created_at: row.get(5)?,
        archived: row.get(6)?,
        summary: row.get(7)?,
        summary_through_run_id: row.get(8)?,
    })
}

fn read_session_branches(
    connection: &Connection,
    session_id: i64,
) -> AppResult<Vec<crate::domain::SessionBranch>> {
    let mut statement = connection
        .prepare(
            "SELECT id, session_id, name, parent_branch_id, fork_run_id, created_at,
                    (archived_at IS NOT NULL), summary, summary_through_run_id
             FROM session_branches WHERE session_id = ?1 ORDER BY id",
        )
        .map_err(db_error)?;
    let rows = statement
        .query_map([session_id], session_branch_row)
        .map_err(db_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
}

fn read_session_branch(
    connection: &Connection,
    id: i64,
) -> AppResult<crate::domain::SessionBranch> {
    connection
        .query_row(
            "SELECT id, session_id, name, parent_branch_id, fork_run_id, created_at,
                    (archived_at IS NOT NULL), summary, summary_through_run_id
             FROM session_branches WHERE id = ?1",
            [id],
            session_branch_row,
        )
        .map_err(db_error)
}

fn read_session_view(connection: &Connection, id: i64) -> AppResult<SessionView> {
    connection
        .query_row(
            &format!("SELECT {SESSION_COLUMNS} FROM sessions s WHERE s.id = ?1"),
            [id],
            session_row,
        )
        .map_err(db_error)
}

fn read_runs(connection: &Connection, session_id: Option<i64>) -> AppResult<Vec<RunView>> {
    let query = if session_id.is_some() {
        "SELECT id, session_id, prompt, mode, status, output, error, created_at, branch_id, parent_run_id FROM runs WHERE session_id = ?1 ORDER BY id"
    } else {
        "SELECT id, session_id, prompt, mode, status, output, error, created_at, branch_id, parent_run_id FROM runs WHERE ?1 IS NULL ORDER BY id DESC LIMIT 50"
    };
    let mut statement = connection.prepare(query).map_err(db_error)?;
    let rows = statement
        .query_map([session_id], |row| {
            let mode: String = row.get(3)?;
            let status: String = row.get(4)?;
            Ok(RunView {
                id: row.get(0)?,
                session_id: row.get(1)?,
                prompt: row.get(2)?,
                mode: match mode.as_str() {
                    "plan" => Mode::Plan,
                    "code" => Mode::Code,
                    "confirm" => Mode::Confirm,
                    "auto" => Mode::Auto,
                    "execute" => Mode::Execute,
                    _ => {
                        return Err(rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(std::io::Error::other("Unknown stored mode")),
                        ))
                    }
                },
                status: RunStatus::from_db(&status),
                output: row.get(5)?,
                error: row.get(6)?,
                created_at: row.get(7)?,
                branch_id: row.get(8)?,
                parent_run_id: row.get(9)?,
            })
        })
        .map_err(db_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
}

fn plan_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlanCard> {
    let status: String = row.get(3)?;
    let payload: String = row.get(4)?;
    let draft = serde_json::from_str(&payload).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(PlanCard {
        id: row.get(0)?,
        session_id: row.get(1)?,
        run_id: row.get(2)?,
        status: match status.as_str() {
            "pending" => PlanStatus::Pending,
            "approved" => PlanStatus::Approved,
            "rejected" => PlanStatus::Rejected,
            _ => PlanStatus::Invalidated,
        },
        draft,
    })
}

// Called only inside maestro-sqlite, including directory creation and recovery.
fn initialize(path: PathBuf) -> AppResult<Connection> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut connection = Connection::open(path).map_err(db_error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(db_error)?;
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(db_error)?;
    if version > 28 {
        return Err(format!(
            "Database schema {version} is newer than supported version 28"
        ));
    }
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS runs (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 prompt TEXT NOT NULL,
                 mode TEXT NOT NULL CHECK(mode IN ('plan', 'execute')),
                 status TEXT NOT NULL CHECK(status IN ('running', 'completed', 'cancelled', 'failed')),
                 output TEXT NOT NULL DEFAULT '',
                 error TEXT,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                 finished_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS audit (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 run_id INTEGER REFERENCES runs(id),
                 action TEXT NOT NULL,
                 detail TEXT NOT NULL,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             ",
        )
        .map_err(db_error)?;
    // ALTER TABLE only allows a REFERENCES column with a non-NULL default while
    // foreign keys are disabled, so the v4 session.project_id migration needs this off.
    if version < 4 {
        connection
            .pragma_update(None, "foreign_keys", false)
            .map_err(db_error)?;
    }
    let transaction = connection.transaction().map_err(db_error)?;
    if version < 2 {
        transaction.execute_batch(
            "CREATE TABLE sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()), updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             ALTER TABLE runs ADD COLUMN session_id INTEGER REFERENCES sessions(id);
             INSERT INTO sessions (id, title, created_at, updated_at)
             SELECT id, substr(prompt, 1, 40), created_at, COALESCE(finished_at, created_at) FROM runs;
             UPDATE runs SET session_id = id;
             CREATE INDEX runs_session_id ON runs(session_id);
             CREATE TABLE plan_cards (
                id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER NOT NULL REFERENCES sessions(id),
                run_id INTEGER NOT NULL UNIQUE REFERENCES runs(id), draft TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','approved','rejected','invalidated')),
                created_at INTEGER NOT NULL DEFAULT (unixepoch()), decided_at INTEGER
             );
             PRAGMA user_version = 2;"
        ).map_err(db_error)?;
    }
    if version < 3 {
        let sequence: i64 = transaction
            .query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='runs'),0)",
                [],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        transaction.execute_batch("CREATE TABLE runs_v3 (id INTEGER PRIMARY KEY AUTOINCREMENT, prompt TEXT NOT NULL, mode TEXT NOT NULL CHECK(mode IN ('plan','code','confirm','auto','execute')), status TEXT NOT NULL CHECK(status IN ('running','completed','cancelled','failed')), output TEXT NOT NULL DEFAULT '', error TEXT, created_at INTEGER NOT NULL DEFAULT (unixepoch()), finished_at INTEGER, session_id INTEGER REFERENCES sessions(id));
            INSERT INTO runs_v3 SELECT id,prompt,mode,status,output,error,created_at,finished_at,session_id FROM runs;
            DROP TABLE runs; ALTER TABLE runs_v3 RENAME TO runs; CREATE INDEX runs_session_id ON runs(session_id);
            CREATE TABLE run_metrics (run_id INTEGER PRIMARY KEY REFERENCES runs(id), session_id INTEGER NOT NULL REFERENCES sessions(id), provider TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER, elapsed_ms INTEGER NOT NULL, first_token_ms INTEGER);
            PRAGMA user_version=3;").map_err(db_error)?;
        transaction.execute("INSERT INTO sqlite_sequence(name,seq) SELECT 'runs',?1 WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='runs')", [sequence]).map_err(db_error)?;
        transaction
            .execute(
                "UPDATE sqlite_sequence SET seq=MAX(seq,?1) WHERE name='runs'",
                [sequence],
            )
            .map_err(db_error)?;
        let mut check = transaction
            .prepare("PRAGMA foreign_key_check")
            .map_err(db_error)?;
        if check
            .query([])
            .map_err(db_error)?
            .next()
            .map_err(db_error)?
            .is_some()
        {
            return Err("Migration foreign-key integrity check failed".into());
        }
    }
    if version < 4 {
        transaction
            .execute_batch(
                "CREATE TABLE projects (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    path TEXT,
                    archived_at INTEGER,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 INSERT INTO projects (id, name) VALUES (1, 'Maestro-Agent');
                 ALTER TABLE sessions ADD COLUMN project_id INTEGER NOT NULL DEFAULT 1 REFERENCES projects(id);
                 ALTER TABLE sessions ADD COLUMN archived_at INTEGER;
                 CREATE INDEX sessions_project_id ON sessions(project_id);
                 PRAGMA user_version = 4;",
            )
            .map_err(db_error)?;
    }
    if version < 5 {
        transaction
            .execute_batch(
                "ALTER TABLE run_metrics ADD COLUMN cache_hit_tokens INTEGER;
                 PRAGMA user_version = 5;",
            )
            .map_err(db_error)?;
    }
    if version < 6 {
        transaction
            .execute_batch(
                "CREATE TABLE run_file_changes (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id INTEGER NOT NULL REFERENCES runs(id),
                    session_id INTEGER NOT NULL REFERENCES sessions(id),
                    project_id INTEGER REFERENCES projects(id),
                    path TEXT NOT NULL,
                    added INTEGER NOT NULL,
                    removed INTEGER NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 CREATE INDEX run_file_changes_project_date ON run_file_changes(project_id, created_at);
                 PRAGMA user_version = 6;",
            )
            .map_err(db_error)?;
    }
    if version < 7 {
        transaction
            .execute_batch(
                "ALTER TABLE run_file_changes ADD COLUMN before TEXT NOT NULL DEFAULT '';
                 ALTER TABLE run_file_changes ADD COLUMN after TEXT NOT NULL DEFAULT '';
                 PRAGMA user_version = 7;",
            )
            .map_err(db_error)?;
    }
    if version < 8 {
        transaction
            .execute_batch(
                "ALTER TABLE run_file_changes ADD COLUMN reverted_at INTEGER;
                 PRAGMA user_version = 8;",
            )
            .map_err(db_error)?;
    }
    if version < 9 {
        transaction
            .execute_batch(
                "CREATE TABLE subagent_traces (
                    id TEXT PRIMARY KEY,
                    run_id INTEGER NOT NULL REFERENCES runs(id),
                    session_id INTEGER NOT NULL REFERENCES sessions(id),
                    agent TEXT NOT NULL,
                    description TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    model TEXT,
                    status TEXT NOT NULL,
                    summary TEXT NOT NULL DEFAULT '',
                    error TEXT,
                    content TEXT NOT NULL DEFAULT '',
                    tool_count INTEGER NOT NULL DEFAULT 0,
                    input_tokens INTEGER,
                    output_tokens INTEGER,
                    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    finished_at INTEGER,
                    tools TEXT NOT NULL DEFAULT '[]'
                 );
                 CREATE INDEX subagent_traces_session ON subagent_traces(session_id, started_at);
                 PRAGMA user_version = 9;",
            )
            .map_err(db_error)?;
    }
    if version < 10 {
        transaction
            .execute_batch(
                "ALTER TABLE run_metrics ADD COLUMN cache_write_tokens INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN reasoning_tokens INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE run_metrics ADD COLUMN last_input_tokens INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN last_output_tokens INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN last_elapsed_ms INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE run_metrics ADD COLUMN last_first_token_ms INTEGER;
                 PRAGMA user_version = 10;",
            )
            .map_err(db_error)?;
    }
    if version < 11 {
        transaction
            .execute_batch(
                "CREATE TABLE session_compactions (
                    operation_id TEXT PRIMARY KEY,
                    session_id INTEGER NOT NULL REFERENCES sessions(id),
                    through_run_id INTEGER NOT NULL,
                    summary TEXT NOT NULL,
                    trigger TEXT NOT NULL,
                    status TEXT NOT NULL,
                    pre_tokens INTEGER NOT NULL DEFAULT 0,
                    post_tokens INTEGER,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 CREATE INDEX session_compactions_session ON session_compactions(session_id, created_at);
                 PRAGMA user_version = 11;",
            )
            .map_err(db_error)?;
    }
    if version < 12 {
        transaction
            .execute_batch(
                "CREATE TABLE run_messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id INTEGER NOT NULL REFERENCES runs(id),
                    session_id INTEGER NOT NULL REFERENCES sessions(id),
                    seq INTEGER NOT NULL,
                    role TEXT NOT NULL,
                    content TEXT NOT NULL DEFAULT '',
                    tool_calls TEXT,
                    tool_call_id TEXT,
                    name TEXT,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 CREATE UNIQUE INDEX run_messages_run_seq ON run_messages(run_id, seq);
                 CREATE INDEX run_messages_session ON run_messages(session_id, run_id, seq);
                 PRAGMA user_version = 12;",
            )
            .map_err(db_error)?;
    }
    if version < 13 {
        transaction
            .execute_batch(
                "ALTER TABLE runs ADD COLUMN reasoning_json TEXT NOT NULL DEFAULT '[]';
                 CREATE TABLE run_parts (
                    run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                    seq INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    text TEXT NOT NULL DEFAULT '',
                    tool_index INTEGER,
                    started_at INTEGER NOT NULL DEFAULT 0,
                    ended_at INTEGER,
                    PRIMARY KEY (run_id, seq)
                 );
                 CREATE INDEX run_parts_run ON run_parts(run_id, seq);
                 PRAGMA user_version = 13;",
            )
            .map_err(db_error)?;
    }
    if version < 14 {
        transaction
            .execute_batch(
                "ALTER TABLE subagent_traces ADD COLUMN reasoning_tokens INTEGER;
                 ALTER TABLE subagent_traces ADD COLUMN first_token_ms INTEGER;
                 ALTER TABLE subagent_traces ADD COLUMN elapsed_ms INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE subagent_traces ADD COLUMN last_input_tokens INTEGER;
                 PRAGMA user_version = 14;",
            )
            .map_err(db_error)?;
    }
    if version < 15 {
        transaction
            .execute_batch(
                "ALTER TABLE run_metrics ADD COLUMN ttft_steps INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN decode_ms INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN decode_tokens INTEGER;
                 ALTER TABLE run_metrics ADD COLUMN tool_ms INTEGER;
                 ALTER TABLE subagent_traces ADD COLUMN decode_ms INTEGER;
                 ALTER TABLE subagent_traces ADD COLUMN decode_tokens INTEGER;
                 PRAGMA user_version = 15;",
            )
            .map_err(db_error)?;
    }
    if version < 16 {
        // v16: run_messages carries provider thinking blocks (Anthropic) and the
        // tool-result error flag so replay can reconstruct the exact wire shape.
        transaction
            .execute_batch(
                "ALTER TABLE run_messages ADD COLUMN thinking TEXT;
                 ALTER TABLE run_messages ADD COLUMN is_error INTEGER NOT NULL DEFAULT 0;
                 PRAGMA user_version = 16;",
            )
            .map_err(db_error)?;
    }
    if version < 17 {
        // v17: workspace trust — project `.maestro/` assets (agents/skills/
        // commands) only load after the user trusts the directory, mirroring
        // ZCode's workspace-hook trust gate.
        transaction
            .execute_batch(
                "CREATE TABLE trusted_workspaces (
                    path TEXT PRIMARY KEY,
                    trusted_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 PRAGMA user_version = 17;",
            )
            .map_err(db_error)?;
    }
    if version < 18 {
        // v18: "always allow" decisions persist per project and apply to every
        // session of it. Stored in the DB rather than `.maestro/` on disk — a
        // cloned repo must never be able to ship its own pre-approvals.
        transaction
            .execute_batch(
                "CREATE TABLE approval_rules (
                    project_id INTEGER NOT NULL,
                    tool TEXT NOT NULL,
                    pattern TEXT NOT NULL,
                    prefix INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (project_id, tool, pattern, prefix)
                 );
                 PRAGMA user_version = 18;",
            )
            .map_err(db_error)?;
    }
    if version < 19 {
        // v19: audit 此前无索引——架构 gate 每次工具批次都跑
        // session_tool_history 的 action+run_id 过滤（全表扫描且单调膨胀），
        // run 期会把单 worker DB 队列拖死，连沙盘加载都排队超时。
        transaction
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS audit_action_run ON audit(action, run_id);
                 PRAGMA user_version = 19;",
            )
            .map_err(db_error)?;
    }
    if version < 20 {
        // v20: 用户轮次的图片附件此前校验后即丢弃——既不进模型也不落库。
        // runs.images 存 dataURL JSON 数组（NULL 为无图）：回放重建、会话
        // 重启后的缩略图恢复都以此为唯一事实源。
        transaction
            .execute_batch(
                "ALTER TABLE runs ADD COLUMN images TEXT;
                 PRAGMA user_version = 20;",
            )
            .map_err(db_error)?;
    }
    if version < 21 {
        // v21: repo map 符号缓存——mtime 对账增量重解析的事实源。
        // defs/refs 存 JSON（签名与标识符集），workspace_root 作用域隔离。
        transaction
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS repo_symbols (
                   workspace_root TEXT NOT NULL,
                   path TEXT NOT NULL,
                   mtime INTEGER NOT NULL,
                   defs_json TEXT NOT NULL,
                   refs_json TEXT NOT NULL,
                   PRIMARY KEY (workspace_root, path)
                 );
                 PRAGMA user_version = 21;",
            )
            .map_err(db_error)?;
    }
    if version < 22 {
        // v22: app connectors. Secrets intentionally stay out of SQLite;
        // rows here are configuration plus shareable read-only snapshots.
        transaction
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS connectors (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   kind TEXT NOT NULL CHECK(kind IN ('trello')),
                   name TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1,
                   status TEXT NOT NULL DEFAULT 'disconnected' CHECK(status IN ('disconnected','connected','error')),
                   last_error TEXT,
                   poll_seconds INTEGER NOT NULL DEFAULT 30,
                   last_sync_at INTEGER,
                   created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                   updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 CREATE TABLE IF NOT EXISTS connector_resources (
                   connector_id INTEGER NOT NULL REFERENCES connectors(id) ON DELETE CASCADE,
                   resource_type TEXT NOT NULL,
                   resource_key TEXT NOT NULL,
                   name TEXT NOT NULL DEFAULT '',
                   url TEXT NOT NULL DEFAULT '',
                   selected INTEGER NOT NULL DEFAULT 1,
                   action_cursor TEXT,
                   data_json TEXT,
                   synced_at INTEGER,
                   partial INTEGER NOT NULL DEFAULT 0,
                   error TEXT,
                   PRIMARY KEY (connector_id, resource_type, resource_key)
                 );
                 CREATE INDEX IF NOT EXISTS connector_resources_connector
                   ON connector_resources(connector_id, resource_type, selected);
                 PRAGMA user_version = 22;",
            )
            .map_err(db_error)?;
    }
    if version < 23 {
        // v23: typed connectors. Widens the kind CHECK for jira/outline and adds
        // config_json for non-secret per-kind configuration (secrets stay in the
        // OS credential store). SQLite cannot alter a CHECK constraint, so the
        // table is rebuilt; foreign keys are off during migration, and the new
        // table is renamed back so connector_resources references stay valid.
        transaction
            .execute_batch(
                "CREATE TABLE connectors_v23 (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   kind TEXT NOT NULL CHECK(kind IN ('trello','jira','outline')),
                   name TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1,
                   status TEXT NOT NULL DEFAULT 'disconnected' CHECK(status IN ('disconnected','connected','error')),
                   last_error TEXT,
                   poll_seconds INTEGER NOT NULL DEFAULT 30,
                   config_json TEXT,
                   last_sync_at INTEGER,
                   created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                   updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                 );
                 INSERT INTO connectors_v23(id, kind, name, enabled, status, last_error, poll_seconds, last_sync_at, created_at, updated_at)
                   SELECT id, kind, name, enabled, status, last_error, poll_seconds, last_sync_at, created_at, updated_at FROM connectors;
                 DROP TABLE connectors;
                 ALTER TABLE connectors_v23 RENAME TO connectors;
                 PRAGMA user_version = 23;",
            )
            .map_err(db_error)?;
    }
    if version < 24 {
        transaction.execute_batch("CREATE TABLE IF NOT EXISTS run_change_narratives (run_id INTEGER PRIMARY KEY REFERENCES runs(id), session_id INTEGER NOT NULL, status TEXT NOT NULL CHECK(status IN ('pending','done','failed')), text TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL DEFAULT (unixepoch())); PRAGMA user_version = 24;").map_err(db_error)?;
    }
    if version < 25 {
        transaction.execute_batch("CREATE TABLE IF NOT EXISTS run_contexts (run_id INTEGER PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, session_id INTEGER NOT NULL, schema_version INTEGER NOT NULL, projection_json TEXT NOT NULL, system_hash TEXT NOT NULL, prompt_hash TEXT NOT NULL, tools_hash TEXT, compaction_operation_id TEXT, replayed_run_ids TEXT NOT NULL, estimated_tokens INTEGER, created_at INTEGER NOT NULL DEFAULT (unixepoch())); PRAGMA user_version = 25;").map_err(db_error)?;
    }
    if version < 26 {
        transaction.execute_batch(
            "CREATE TABLE session_branches (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                parent_branch_id INTEGER REFERENCES session_branches(id) ON DELETE SET NULL,
                fork_run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                archived_at INTEGER
             );
             CREATE INDEX session_branches_session ON session_branches(session_id, id);
             ALTER TABLE sessions ADD COLUMN active_branch_id INTEGER;
             ALTER TABLE runs ADD COLUMN branch_id INTEGER REFERENCES session_branches(id) ON DELETE SET NULL;
             ALTER TABLE runs ADD COLUMN parent_run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL;
             INSERT INTO session_branches (session_id, name)
               SELECT id, 'main' FROM sessions;
             UPDATE sessions SET active_branch_id = (
               SELECT id FROM session_branches WHERE session_id = sessions.id AND name = 'main'
             );
             UPDATE runs SET branch_id = (
               SELECT id FROM session_branches WHERE session_id = runs.session_id AND name = 'main'
             );
             UPDATE runs SET parent_run_id = (
               SELECT MAX(prev.id) FROM runs prev
               WHERE prev.session_id = runs.session_id
                 AND prev.branch_id = runs.branch_id
                 AND prev.id < runs.id
                 AND prev.status != 'running'
             );
             CREATE INDEX runs_branch ON runs(branch_id, id);
             PRAGMA user_version = 26;"
        ).map_err(db_error)?;
    }
    if version < 27 {
        transaction.execute_batch(
            "CREATE TABLE automations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                prompt TEXT NOT NULL,
                project_id INTEGER REFERENCES projects(id) ON DELETE CASCADE,
                schedule_json TEXT NOT NULL,
                mode TEXT NOT NULL,
                model_json TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active'
                    CHECK(status IN ('active', 'paused', 'completed', 'failure')),
                next_run_at INTEGER,
                end_date INTEGER,
                max_runs INTEGER,
                run_count INTEGER NOT NULL DEFAULT 0,
                consecutive_start_failures INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                updated_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             CREATE INDEX automations_due ON automations(status, next_run_at);
             CREATE TABLE automation_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                automation_id INTEGER NOT NULL REFERENCES automations(id) ON DELETE CASCADE,
                run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL,
                session_id INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
                trigger_kind TEXT NOT NULL CHECK(trigger_kind IN ('scheduled', 'manual')),
                status TEXT NOT NULL
                    CHECK(status IN ('running', 'succeeded', 'failed', 'stopped', 'skipped')),
                error TEXT,
                triggered_at INTEGER NOT NULL,
                finished_at INTEGER
             );
             CREATE INDEX automation_runs_task ON automation_runs(automation_id, id);
             CREATE INDEX automation_runs_run ON automation_runs(run_id);
             ALTER TABLE sessions ADD COLUMN automation_id INTEGER
                 REFERENCES automations(id) ON DELETE SET NULL;
             PRAGMA user_version = 27;"
        ).map_err(db_error)?;
    }
    if version < 28 {
        transaction
            .execute_batch(
                "ALTER TABLE session_branches ADD COLUMN summary TEXT;
             ALTER TABLE session_branches ADD COLUMN summary_through_run_id INTEGER;
             PRAGMA user_version = 28;"
            )
            .map_err(db_error)?;
    }
    transaction.execute("UPDATE plan_cards SET status = 'invalidated' WHERE status = 'pending' AND run_id IN (SELECT id FROM runs WHERE status = 'running')", []).map_err(db_error)?;
    transaction
        .execute(
            "INSERT INTO audit (run_id, action, detail)
             SELECT id, 'run_interrupted', 'Application exited before completion'
             FROM runs WHERE status = 'running'",
            [],
        )
        .map_err(db_error)?;
    transaction
        .execute(
            "UPDATE runs SET status = 'failed', error = 'Application exited before completion',
             finished_at = unixepoch() WHERE status = 'running'",
            [],
        )
        .map_err(db_error)?;
    transaction
        .execute(
            "UPDATE subagent_traces SET status = 'failed', error = 'Application exited before completion',
             finished_at = unixepoch() WHERE status = 'running'",
            [],
        )
        .map_err(db_error)?;
    transaction.commit().map_err(db_error)?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(db_error)?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn finish_test_run(database: &Database, id: i64, session_id: i64) {
        database
            .finish_run(RunView {
                id,
                session_id,
                prompt: "test".into(),
                mode: Mode::Code,
                status: RunStatus::Completed,
                output: "done".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn concurrent_requests_are_serialized_and_committed() {
        let database = Arc::new(Database::open(":memory:".into()).await.unwrap());
        let mut tasks = Vec::new();
        for index in 0..16 {
            let database = database.clone();
            tasks.push(tokio::spawn(async move {
                let prompt = format!("request {index}");
                let id = database
                    .create_run(prompt.clone(), Mode::Plan)
                    .await
                    .unwrap();
                database
                    .finish_run(RunView {
                        id,
                        session_id: database
                            .list_runs()
                            .await
                            .unwrap()
                            .into_iter()
                            .find(|run| run.id == id)
                            .unwrap()
                            .session_id,
                        prompt,
                        mode: Mode::Plan,
                        status: RunStatus::Completed,
                        output: "done".into(),
                        error: None,
                        created_at: 0,
                        branch_id: None,
                        parent_run_id: None,
                    })
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let runs = database.list_runs().await.unwrap();
        assert_eq!(runs.len(), 16);
        assert!(runs
            .iter()
            .all(|run| run.status == RunStatus::Completed && run.output == "done"));
        database.shutdown().await.unwrap();
        assert!(database.list_runs().await.is_err());
    }

    #[tokio::test]
    async fn all_sql_executes_on_the_named_os_thread() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let name = database
            .call(|_| Ok(thread::current().name().unwrap().to_string()))
            .await
            .unwrap();
        assert_eq!(name, "maestro-sqlite");
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn repo_map_cache_roundtrips_and_prunes() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let root = "D:/workspace";
        let symbols = crate::adapters::repo_map::FileSymbols {
            defs: vec![crate::adapters::repo_map::SymbolDef {
                name: "execute".into(),
                kind: "fn".into(),
                signature: "pub fn execute()".into(),
                line: 10,
            }],
            refs: vec!["execute".into(), "helper".into()],
        };
        database
            .repo_map_upsert(root, "src/a.rs", 1000, &symbols)
            .await
            .unwrap();
        database
            .repo_map_upsert(root, "src/b.rs", 2000, &symbols)
            .await
            .unwrap();
        // 读取还原。
        let cache = database.repo_map_cache(root).await.unwrap();
        assert_eq!(cache.len(), 2);
        let (mtime, restored) = cache.get("src/a.rs").unwrap();
        assert_eq!(*mtime, 1000);
        assert_eq!(restored.defs[0].name, "execute");
        assert_eq!(restored.defs[0].line, 10);
        assert_eq!(restored.refs.len(), 2);
        // workspace 隔离：别的 root 看不到。
        assert!(database
            .repo_map_cache("D:/other")
            .await
            .unwrap()
            .is_empty());
        // upsert 覆盖同键。
        database
            .repo_map_upsert(root, "src/a.rs", 1001, &symbols)
            .await
            .unwrap();
        assert_eq!(
            database
                .repo_map_cache(root)
                .await
                .unwrap()
                .get("src/a.rs")
                .unwrap()
                .0,
            1001
        );
        // prune：b.rs 消失后只剩 a.rs。
        database
            .repo_map_prune(root, &["src/a.rs".to_string()])
            .await
            .unwrap();
        let after = database.repo_map_cache(root).await.unwrap();
        assert_eq!(after.len(), 1);
        assert!(after.contains_key("src/a.rs"));
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn restart_preserves_completed_runs_and_recovers_interrupted_runs_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/maestro.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let completed_id = database
            .create_run("complete".into(), Mode::Plan)
            .await
            .unwrap();
        database
            .finish_run(RunView {
                id: completed_id,
                session_id: database.list_runs().await.unwrap()[0].session_id,
                prompt: "complete".into(),
                mode: Mode::Plan,
                status: RunStatus::Completed,
                output: "persisted".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
        let interrupted_id = database
            .create_run("interrupted".into(), Mode::Execute)
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        for _ in 0..2 {
            let reopened = Database::open(path.clone()).await.unwrap();
            let runs = reopened.list_runs().await.unwrap();
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[0].id, interrupted_id);
            assert_eq!(runs[0].status, RunStatus::Failed);
            assert_eq!(runs[0].mode, Mode::Execute);
            assert!(runs[0]
                .error
                .as_ref()
                .unwrap()
                .contains("before completion"));
            assert_eq!(runs[1].id, completed_id);
            assert_eq!(runs[1].status, RunStatus::Completed);
            assert_eq!(runs[1].output, "persisted");
            let audit_count: i64 = reopened
                .call(|connection| {
                    connection
                        .query_row(
                            "SELECT COUNT(*) FROM audit WHERE action = 'run_interrupted'",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(db_error)
                })
                .await
                .unwrap();
            assert_eq!(audit_count, 1);
            reopened.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn repeated_completion_does_not_duplicate_audit_or_change_the_result() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let id = database
            .create_run("complete".into(), Mode::Plan)
            .await
            .unwrap();
        let run = RunView {
            id,
            session_id: database.list_runs().await.unwrap()[0].session_id,
            prompt: "complete".into(),
            mode: Mode::Plan,
            status: RunStatus::Completed,
            output: "first result".into(),
            error: None,
            created_at: 0,
            branch_id: None,
            parent_run_id: None,
        };
        database.finish_run(run.clone()).await.unwrap();
        assert!(database
            .finish_run(RunView {
                output: "incorrect overwrite".into(),
                ..run
            })
            .await
            .is_err());
        assert_eq!(
            database.list_runs().await.unwrap()[0].output,
            "first result"
        );
        let audit_count: i64 = database
            .call(|connection| {
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM audit WHERE action = 'run_finished'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(audit_count, 1);
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migrating_a_v13_database_adds_subagent_usage_columns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v13.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        "ALTER TABLE subagent_traces DROP COLUMN reasoning_tokens;
                         ALTER TABLE subagent_traces DROP COLUMN first_token_ms;
                         ALTER TABLE subagent_traces DROP COLUMN elapsed_ms;
                         ALTER TABLE subagent_traces DROP COLUMN last_input_tokens;
                         ALTER TABLE subagent_traces DROP COLUMN decode_ms;
                         ALTER TABLE subagent_traces DROP COLUMN decode_tokens;
                         ALTER TABLE run_metrics DROP COLUMN ttft_steps;
                         ALTER TABLE run_metrics DROP COLUMN decode_ms;
                         ALTER TABLE run_metrics DROP COLUMN decode_tokens;
                         ALTER TABLE run_metrics DROP COLUMN tool_ms;
                         ALTER TABLE run_messages DROP COLUMN thinking;
                         ALTER TABLE run_messages DROP COLUMN is_error;
                         ALTER TABLE runs DROP COLUMN images;
                         DROP INDEX runs_branch;
                         ALTER TABLE runs DROP COLUMN parent_run_id;
                         ALTER TABLE runs DROP COLUMN branch_id;
                         ALTER TABLE sessions DROP COLUMN active_branch_id;
                         DROP TABLE session_branches;
                         DROP TABLE trusted_workspaces;
                         DROP TABLE approval_rules;
                         DROP TABLE automation_runs;
                         DROP TABLE automations;
                         ALTER TABLE sessions DROP COLUMN automation_id;
                         PRAGMA user_version = 13;",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        let reopened = Database::open(path).await.unwrap();
        let (columns, version) = reopened
            .call(|connection| {
                let mut statement = connection
                    .prepare("PRAGMA table_info(subagent_traces)")
                    .map_err(db_error)?;
                let names = statement
                    .query_map([], |row| row.get::<_, String>(1))
                    .map_err(db_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_error)?;
                let version: i64 = connection
                    .pragma_query_value(None, "user_version", |row| row.get(0))
                    .map_err(db_error)?;
                Ok((names, version))
            })
            .await
            .unwrap();
        for column in [
            "reasoning_tokens",
            "first_token_ms",
            "elapsed_ms",
            "last_input_tokens",
        ] {
            assert!(
                columns.iter().any(|name| name == column),
                "missing {column}"
            );
        }
        assert_eq!(version, 28);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migrating_a_v12_database_adds_run_parts_and_reasoning() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v12.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        // Simulate a database that stopped at v12, before run_parts existed.
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        "DROP TABLE run_parts;
                         ALTER TABLE runs DROP COLUMN reasoning_json;
                         ALTER TABLE subagent_traces DROP COLUMN reasoning_tokens;
                         ALTER TABLE subagent_traces DROP COLUMN first_token_ms;
                         ALTER TABLE subagent_traces DROP COLUMN elapsed_ms;
                         ALTER TABLE subagent_traces DROP COLUMN last_input_tokens;
                         ALTER TABLE subagent_traces DROP COLUMN decode_ms;
                         ALTER TABLE subagent_traces DROP COLUMN decode_tokens;
                         ALTER TABLE run_metrics DROP COLUMN ttft_steps;
                         ALTER TABLE run_metrics DROP COLUMN decode_ms;
                         ALTER TABLE run_metrics DROP COLUMN decode_tokens;
                         ALTER TABLE run_metrics DROP COLUMN tool_ms;
                         ALTER TABLE run_messages DROP COLUMN thinking;
                         ALTER TABLE run_messages DROP COLUMN is_error;
                         ALTER TABLE runs DROP COLUMN images;
                         DROP INDEX runs_branch;
                         ALTER TABLE runs DROP COLUMN parent_run_id;
                         ALTER TABLE runs DROP COLUMN branch_id;
                         ALTER TABLE sessions DROP COLUMN active_branch_id;
                         DROP TABLE session_branches;
                         DROP TABLE trusted_workspaces;
                         DROP TABLE approval_rules;
                         DROP TABLE automation_runs;
                         DROP TABLE automations;
                         ALTER TABLE sessions DROP COLUMN automation_id;
                         PRAGMA user_version = 12;",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        let reopened = Database::open(path).await.unwrap();
        let (has_parts, version) = reopened
            .call(|connection| {
                let has_parts: i64 = connection
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='run_parts'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(db_error)?;
                let version: i64 = connection
                    .pragma_query_value(None, "user_version", |row| row.get(0))
                    .map_err(db_error)?;
                Ok((has_parts, version))
            })
            .await
            .unwrap();
        assert_eq!(
            has_parts, 1,
            "run_parts must be created when upgrading from v12"
        );
        assert_eq!(version, 28);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migrating_a_v26_database_adds_automations_and_branch_summary_columns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v26.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        "DROP TABLE automation_runs;
                         DROP TABLE automations;
                         ALTER TABLE sessions DROP COLUMN automation_id;
                         ALTER TABLE session_branches DROP COLUMN summary;
                         ALTER TABLE session_branches DROP COLUMN summary_through_run_id;
                         PRAGMA user_version = 26;",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        let reopened = Database::open(path).await.unwrap();
        let (automation_tables, branch_columns, version) = reopened
            .call(|connection| {
                let automation_tables: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('automations', 'automation_runs')",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(db_error)?;
                let mut statement = connection
                    .prepare("PRAGMA table_info(session_branches)")
                    .map_err(db_error)?;
                let branch_columns = statement
                    .query_map([], |row| row.get::<_, String>(1))
                    .map_err(db_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_error)?;
                let version: i64 = connection
                    .pragma_query_value(None, "user_version", |row| row.get(0))
                    .map_err(db_error)?;
                Ok((automation_tables, branch_columns, version))
            })
            .await
            .unwrap();
        assert_eq!(automation_tables, 2);
        assert!(branch_columns.iter().any(|name| name == "summary"));
        assert!(branch_columns.iter().any(|name| name == "summary_through_run_id"));
        assert_eq!(version, 28);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn newer_database_schema_is_rejected_without_downgrading_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("future.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        database
            .call(|connection| {
                connection
                    .pragma_update(None, "user_version", 29)
                    .map_err(db_error)
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();
        let error = match Database::open(path.clone()).await {
            Ok(database) => {
                database.shutdown().await.unwrap();
                panic!("Newer schema accepted");
            }
            Err(error) => error,
        };
        assert!(error.contains("newer than supported"));
    }

    #[tokio::test]
    async fn plans_and_decisions_survive_restart_and_are_single_use() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("plans.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let id = database
            .create_run("plan".into(), Mode::Plan)
            .await
            .unwrap();
        let run = database.list_runs().await.unwrap().remove(0);
        let draft = PlanDraft {
            title: "Review".into(),
            summary: "Proposed only".into(),
            steps: vec!["review".into()],
            diffs: Vec::new(),
        };
        let card = database.create_plan(run.clone(), draft).await.unwrap();
        assert!(database
            .decide_plan(run.session_id, card.id, PlanDecision::Approve)
            .await
            .is_err());
        database
            .finish_run(RunView {
                status: RunStatus::Completed,
                ..run.clone()
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();
        let reopened = Database::open(path.clone()).await.unwrap();
        assert_eq!(
            reopened.session_detail(run.session_id).await.unwrap().plans[0].status,
            PlanStatus::Pending
        );
        assert!(reopened
            .decide_plan(run.session_id + 1, card.id, PlanDecision::Approve)
            .await
            .is_err());
        assert_eq!(
            reopened
                .decide_plan(run.session_id, card.id, PlanDecision::Approve)
                .await
                .unwrap()
                .status,
            PlanStatus::Approved
        );
        assert!(reopened
            .decide_plan(run.session_id, card.id, PlanDecision::Reject)
            .await
            .is_err());
        assert_eq!(
            reopened.session_detail(run.session_id).await.unwrap().runs[0].id,
            id
        );
        let count: i64 = reopened
            .call(|connection| {
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM audit WHERE action = 'plan_decided'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count, 1);
        reopened.shutdown().await.unwrap();
        let reopened = Database::open(path).await.unwrap();
        assert_eq!(
            reopened.session_detail(run.session_id).await.unwrap().plans[0].status,
            PlanStatus::Approved
        );
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn v26_backfills_main_branch_and_run_lineage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("branches.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "first".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database
            .finish_run(RunView {
                id: first,
                session_id: session.id,
                prompt: "first".into(),
                mode: Mode::Code,
                status: RunStatus::Completed,
                output: "done".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
        let second = database
            .create_run_in_session(session.id, "second".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        let reopened = Database::open(path).await.unwrap();
        let (main_count, active_matches, first_branch, first_parent, second_branch, second_parent) = reopened
            .call(move |connection| {
                let main_count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM session_branches WHERE session_id=?1 AND name='main'",
                    [session.id], |row| row.get(0)).map_err(db_error)?;
                let active_matches: bool = connection.query_row(
                    "SELECT active_branch_id=(SELECT id FROM session_branches WHERE session_id=?1 AND name='main') FROM sessions WHERE id=?1",
                    [session.id], |row| row.get(0)).map_err(db_error)?;
                let row = |run_id: i64| -> rusqlite::Result<(Option<i64>, Option<i64>)> {
                    connection.query_row("SELECT branch_id,parent_run_id FROM runs WHERE id=?1", [run_id], |row| Ok((row.get(0)?,row.get(1)?)))
                };
                let (first_branch, first_parent) = row(first).map_err(db_error)?;
                let (second_branch, second_parent) = row(second).map_err(db_error)?;
                Ok((main_count, active_matches, first_branch, first_parent, second_branch, second_parent))
            })
            .await
            .unwrap();
        assert_eq!(main_count, 1);
        assert!(active_matches);
        assert!(first_branch.is_some());
        assert_eq!(first_parent, None);
        assert_eq!(second_branch, first_branch);
        assert_eq!(second_parent, Some(first));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migrating_a_v25_database_backfills_main_branch_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v25.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "first".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database
            .finish_run(RunView {
                id: first,
                session_id: session.id,
                prompt: "first".into(),
                mode: Mode::Code,
                status: RunStatus::Completed,
                output: "done".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
        let second = database
            .create_run_in_session(session.id, "second".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        "DROP INDEX runs_branch;
                         ALTER TABLE runs DROP COLUMN parent_run_id;
                         ALTER TABLE runs DROP COLUMN branch_id;
                         ALTER TABLE sessions DROP COLUMN active_branch_id;
                         DROP TABLE session_branches;
                         DROP TABLE automation_runs;
                         DROP TABLE automations;
                         ALTER TABLE sessions DROP COLUMN automation_id;
                         PRAGMA user_version = 25;",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();

        let reopened = Database::open(path).await.unwrap();
        let detail = reopened.session_detail(session.id).await.unwrap();
        assert!(detail.session.active_branch_id.is_some());
        assert_eq!(detail.runs.len(), 2);
        assert_eq!(detail.runs[0].branch_id, detail.session.active_branch_id);
        assert_eq!(detail.runs[0].parent_run_id, None);
        assert_eq!(detail.runs[1].branch_id, detail.session.active_branch_id);
        assert_eq!(detail.runs[1].parent_run_id, Some(first));
        assert_eq!(detail.runs[1].id, second);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_detail_filters_to_the_active_branch_lineage() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "fork point".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database
            .finish_run(RunView {
                id: first,
                session_id: session.id,
                prompt: "fork point".into(),
                mode: Mode::Code,
                status: RunStatus::Completed,
                output: "done".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
        let fork_branch = database
            .call(move |connection| {
                connection.execute(
                    "INSERT INTO session_branches (session_id,name,parent_branch_id,fork_run_id)
                     VALUES (?1,'experiment',(SELECT active_branch_id FROM sessions WHERE id=?1),?2)",
                    params![session.id, first],
                ).map_err(db_error)?;
                Ok(connection.last_insert_rowid())
            })
            .await
            .unwrap();
        let main_continue = database
            .create_run_in_session(session.id, "main continues".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        database
            .call(move |connection| {
                connection
                    .execute(
                        "UPDATE sessions SET active_branch_id=?2 WHERE id=?1",
                        params![session.id, fork_branch],
                    )
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        let branch_run = database
            .create_run_in_session(
                session.id,
                "branch continues".into(),
                Mode::Code,
                Vec::new(),
            )
            .await
            .unwrap();

        let detail = database.session_detail(session.id).await.unwrap();
        let ids = detail.runs.iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![first, branch_run]);
        assert!(!ids.contains(&main_continue));
        assert_eq!(detail.runs[1].branch_id, Some(fork_branch));
        assert_eq!(detail.runs[1].parent_run_id, Some(first));
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fork_creates_branch_without_copying_or_switching() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "first".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        finish_test_run(&database, first, session.id).await;
        let second = database
            .create_run_in_session(session.id, "second".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        finish_test_run(&database, second, session.id).await;
        let main_branch = database
            .session_detail(session.id)
            .await
            .unwrap()
            .session
            .active_branch_id
            .unwrap();

        let branch = database
            .fork_session_from_run(session.id, first, Some("experiment".into()))
            .await
            .unwrap();
        assert_eq!(branch.name, "experiment");
        assert_eq!(branch.parent_branch_id, Some(main_branch));
        assert_eq!(branch.fork_run_id, Some(first));
        assert_eq!(database.list_runs().await.unwrap().len(), 2);
        assert_eq!(
            database
                .session_detail(session.id)
                .await
                .unwrap()
                .session
                .active_branch_id,
            Some(main_branch)
        );

        let switched = database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        assert_eq!(switched.active_branch_id, Some(branch.id));
        let third = database
            .create_run_in_session(session.id, "third".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        let detail = database.session_detail(session.id).await.unwrap();
        let third_view = detail.runs.iter().find(|run| run.id == third).unwrap();
        assert_eq!(third_view.branch_id, Some(branch.id));
        assert_eq!(third_view.parent_run_id, Some(first));
        assert_eq!(
            detail.runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            vec![first, third]
        );
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fork_without_an_explicit_name_derives_a_short_semantic_name() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(
                session.id,
                "重构会话生命周期
并补充并发回归测试，这个标题远远超过了分支名称应该展示的长度".into(),
                Mode::Code,
                Vec::new(),
            )
            .await
            .unwrap();
        finish_test_run(&database, first, session.id).await;
        let branch = database
            .fork_session_from_run(session.id, first, None)
            .await
            .unwrap();
        assert!(branch.name.contains("重构会话生命周期"));
        assert!(!branch.name.contains('\n'));
        assert!(branch.name.chars().count() <= 64);
        assert_ne!(branch.name, format!("分支 {first}"));
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fork_and_switch_reject_running_or_hidden_fork_points() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "first".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        assert!(database
            .fork_session_from_run(session.id, first, None)
            .await
            .is_err());
        finish_test_run(&database, first, session.id).await;
        let branch = database
            .fork_session_from_run(session.id, first, None)
            .await
            .unwrap();
        assert!(database
            .switch_session_branch(session.id, branch.id + 999)
            .await
            .is_err());

        let continued = database
            .create_run_in_session(session.id, "main continues".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        finish_test_run(&database, continued, session.id).await;
        database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        assert!(database
            .fork_session_from_run(session.id, continued, None)
            .await
            .is_err());
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn deleting_a_branched_session_cascades_without_foreign_key_failure() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let first = database
            .create_run_in_session(session.id, "first".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        finish_test_run(&database, first, session.id).await;
        let branch = database
            .fork_session_from_run(session.id, first, None)
            .await
            .unwrap();
        database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        let second = database
            .create_run_in_session(session.id, "branch".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        finish_test_run(&database, second, session.id).await;
        database.delete_session(session.id).await.unwrap();
        let counts = database
            .call(|connection| {
                let branches: i64 = connection
                    .query_row("SELECT COUNT(*) FROM session_branches", [], |row| {
                        row.get(0)
                    })
                    .map_err(db_error)?;
                let runs: i64 = connection
                    .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
                    .map_err(db_error)?;
                Ok((branches, runs))
            })
            .await
            .unwrap();
        assert_eq!(counts, (0, 0));
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn migration_preserves_v1_runs_and_creates_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let thread_path = path.clone();
        // Even test fixtures create/read SQLite only on an OS thread.
        let worker = thread::spawn(move || {
            let connection = Connection::open(thread_path).unwrap();
            connection.execute_batch("CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, prompt TEXT NOT NULL, mode TEXT NOT NULL, status TEXT NOT NULL, output TEXT NOT NULL DEFAULT '', error TEXT, created_at INTEGER NOT NULL DEFAULT (unixepoch()), finished_at INTEGER);
                CREATE TABLE audit (id INTEGER PRIMARY KEY, run_id INTEGER REFERENCES runs(id), action TEXT NOT NULL, detail TEXT NOT NULL, created_at INTEGER DEFAULT (unixepoch()));
                INSERT INTO runs (prompt, mode, status, output) VALUES ('legacy', 'plan', 'completed', 'old output'); PRAGMA user_version = 1;").unwrap();
        });
        tauri::async_runtime::spawn_blocking(move || worker.join())
            .await
            .unwrap()
            .unwrap();
        let database = Database::open(path).await.unwrap();
        let sessions = database.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        let detail = database.session_detail(sessions[0].id).await.unwrap();
        assert_eq!(detail.runs[0].output, "old output");
        assert_eq!(detail.session.title, "legacy");
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn v3_preserves_v2_modes_foreign_keys_and_autoincrement_high_water() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v2.sqlite3");
        let copy = path.clone();
        let worker = thread::spawn(move || {
            let connection = Connection::open(copy).unwrap();
            connection.execute_batch("CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT,title TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()),updated_at INTEGER DEFAULT (unixepoch()));
                CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT,prompt TEXT NOT NULL,mode TEXT CHECK(mode IN ('plan','execute')),status TEXT,output TEXT,error TEXT,created_at INTEGER,finished_at INTEGER,session_id INTEGER REFERENCES sessions(id));
                CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT,run_id INTEGER REFERENCES runs(id),action TEXT,detail TEXT,created_at INTEGER DEFAULT (unixepoch()));
                CREATE TABLE plan_cards (id INTEGER PRIMARY KEY,session_id INTEGER REFERENCES sessions(id),run_id INTEGER REFERENCES runs(id),draft TEXT,status TEXT,created_at INTEGER,decided_at INTEGER);
                INSERT INTO sessions(id,title) VALUES(1,'legacy');
                INSERT INTO runs VALUES(1,'old','execute','completed','answer',NULL,1,2,1);
                INSERT INTO runs VALUES(2,'plan','plan','completed','plan answer',NULL,1,2,1);
                INSERT INTO runs VALUES(99,'deleted','plan','completed','',NULL,1,2,1); DELETE FROM runs WHERE id=99;
                INSERT INTO audit(run_id,action,detail) VALUES(1,'existing','preserve');
                INSERT INTO plan_cards VALUES(3,1,1,'{\"title\":\"kept\",\"summary\":\"legacy\",\"steps\":[\"review\"],\"diffs\":[]}','approved',1,2);
                PRAGMA user_version=2;").unwrap();
        });
        tauri::async_runtime::spawn_blocking(move || worker.join())
            .await
            .unwrap()
            .unwrap();
        let database = Database::open(path.clone()).await.unwrap();
        let detail = database.session_detail(1).await.unwrap();
        assert_eq!(detail.runs[0].mode, Mode::Execute);
        assert_eq!(detail.runs[1].mode, Mode::Plan);
        assert_eq!(detail.plans[0].status, PlanStatus::Approved);
        let id = database
            .create_run_in_session(1, "new code".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        assert!(id > 99);
        database
            .save_metrics(RunMetrics {
                run_id: id,
                session_id: 1,
                provider: "openai".into(),
                model: "o3-mini".into(),
                input_tokens: Some(24),
                cache_hit_tokens: None,
                output_tokens: Some(10),
                elapsed_ms: 250,
                first_token_ms: Some(20),
                cache_write_tokens: None,
                reasoning_tokens: None,
                attempts: 1,
                last_input_tokens: None,
                last_output_tokens: Some(10),
                last_elapsed_ms: 250,
                last_first_token_ms: Some(20),
                ttft_steps: 1,
                decode_ms: 230,
                decode_tokens: 10,
                tool_ms: 0,
                live_surface_tokens: None,
            })
            .await
            .unwrap();
        assert_eq!(
            database.session_detail(1).await.unwrap().metrics[0].output_tokens,
            Some(10)
        );
        database.shutdown().await.unwrap();
        let reopened = Database::open(path).await.unwrap();
        assert_eq!(
            reopened.session_detail(1).await.unwrap().plans[0].status,
            PlanStatus::Approved
        );
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn v4_projects_archive_sessions_and_cascade_delete() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(":memory:".into()).await.unwrap();

        // The default project is seeded and owns new sessions.
        let projects = database.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, DEFAULT_PROJECT_ID);
        let session = database.create_session().await.unwrap();
        assert_eq!(session.project_id, DEFAULT_PROJECT_ID);
        assert!(!session.archived);

        // Sessions require an existing, unarchived project.
        assert!(database.create_session_in_project(999).await.is_err());
        let project = database
            .create_project(
                "  Side  ".into(),
                Some(directory.path().to_string_lossy().into_owned()),
            )
            .await
            .unwrap();
        assert_eq!(project.name, "Side");
        let moved = database
            .create_session_in_project(project.id)
            .await
            .unwrap();
        assert_eq!(moved.project_id, project.id);
        assert!(database.create_project("  ".into(), None).await.is_err());
        assert!(database
            .create_project("bad".into(), Some("C:/definitely/missing/path".into()))
            .await
            .is_err());

        // Sessions rename and archive.
        let renamed = database
            .rename_session(session.id, "  重命名  ".into())
            .await
            .unwrap();
        assert_eq!(renamed.title, "重命名");
        assert!(database
            .rename_session(session.id, "   ".into())
            .await
            .is_err());
        assert!(
            database
                .set_session_archived(moved.id, true)
                .await
                .unwrap()
                .archived
        );
        assert!(
            !database
                .set_session_archived(moved.id, false)
                .await
                .unwrap()
                .archived
        );

        // Archived projects reject new sessions.
        database
            .set_project_archived(project.id, true)
            .await
            .unwrap();
        assert!(database.list_projects().await.unwrap()[1].archived);
        assert!(database
            .create_session_in_project(project.id)
            .await
            .is_err());
        database
            .set_project_archived(project.id, false)
            .await
            .unwrap();
        assert!(database.delete_project(999).await.is_err());

        // The seeded project is a normal project: it can be archived and restored.
        database
            .set_project_archived(DEFAULT_PROJECT_ID, true)
            .await
            .unwrap();
        assert!(database.list_projects().await.unwrap()[0].archived);
        database
            .set_project_archived(DEFAULT_PROJECT_ID, false)
            .await
            .unwrap();

        // A running run blocks archiving and project deletion.
        let run_id = database
            .create_run_in_session(moved.id, "work".into(), Mode::Plan, Vec::new())
            .await
            .unwrap();
        assert!(database.delete_project(project.id).await.is_err());
        assert!(database.set_session_archived(moved.id, true).await.is_err());
        database
            .finish_run(RunView {
                id: run_id,
                session_id: moved.id,
                prompt: "work".into(),
                mode: Mode::Plan,
                status: RunStatus::Completed,
                output: "done".into(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            })
            .await
            .unwrap();
        database
            .save_metrics(RunMetrics {
                run_id,
                session_id: moved.id,
                provider: "openai".into(),
                model: "o3-mini".into(),
                input_tokens: Some(3),
                cache_hit_tokens: None,
                output_tokens: Some(4),
                elapsed_ms: 9,
                first_token_ms: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                attempts: 1,
                last_input_tokens: None,
                last_output_tokens: Some(4),
                last_elapsed_ms: 9,
                last_first_token_ms: None,
                ttft_steps: 0,
                decode_ms: 0,
                decode_tokens: 0,
                tool_ms: 0,
                live_surface_tokens: None,
            })
            .await
            .unwrap();
        database
            .record_file_change(
                run_id,
                moved.id,
                "a.txt".into(),
                1,
                0,
                String::new(),
                "x".into(),
            )
            .await
            .unwrap();

        // Deletion cascades sessions, runs, plans, metrics, file changes and audit rows.
        database.delete_project(project.id).await.unwrap();
        assert!(database.session_detail(moved.id).await.is_err());
        let orphans: i64 = database
            .call(move |connection| {
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM run_metrics WHERE session_id = ?1",
                        [moved.id],
                        |row| row.get(0),
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(orphans, 0);
        let audit_orphans: i64 = database
            .call(move |connection| {
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM audit WHERE run_id = ?1",
                        [run_id],
                        |row| row.get(0),
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(audit_orphans, 0);
        let change_orphans: i64 = database
            .call(move |connection| {
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM run_file_changes WHERE session_id = ?1",
                        [moved.id],
                        |row| row.get(0),
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(change_orphans, 0);
        assert_eq!(
            database
                .session_detail(session.id)
                .await
                .unwrap()
                .session
                .title,
            "重命名"
        );

        // The seeded project is deletable as well, and its sessions go with it.
        database.delete_project(DEFAULT_PROJECT_ID).await.unwrap();
        assert!(database.session_detail(session.id).await.is_err());
        assert!(database.list_projects().await.unwrap().is_empty());
        assert!(database.first_active_project_id().await.unwrap().is_none());
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn run_images_roundtrip_through_session_detail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("images.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let with_images = database
            .create_run_in_session(
                session.id,
                "看图".into(),
                Mode::Code,
                vec![
                    "data:image/webp;base64,AAA".into(),
                    "data:image/webp;base64,BBB".into(),
                ],
            )
            .await
            .unwrap();
        let without_images = database
            .create_run_in_session(session.id, "纯文本".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        let detail = database.session_detail(session.id).await.unwrap();
        assert_eq!(
            detail.run_images.get(&with_images),
            Some(&vec![
                "data:image/webp;base64,AAA".to_string(),
                "data:image/webp;base64,BBB".to_string()
            ]),
            "含图 run 的 images 应原样读回"
        );
        assert!(
            !detail.run_images.contains_key(&without_images),
            "无图 run 不应出现在 map 中"
        );
    }

    #[tokio::test]
    async fn subagent_traces_persist_finish_and_cascade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("traces.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let run_id = database
            .create_run_in_session(session.id, "work".into(), Mode::Plan, Vec::new())
            .await
            .unwrap();
        let trace = SubagentView {
            id: "sa-1-1".into(),
            run_id,
            session_id: session.id,
            agent: "explore".into(),
            description: "调研".into(),
            prompt: "读文件".into(),
            model: Some("m".into()),
            status: SubagentStatus::Running,
            summary: String::new(),
            error: None,
            content: String::new(),
            reasoning: String::new(),
            tool_count: 0,
            input_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            first_token_ms: None,
            elapsed_ms: 0,
            decode_ms: 0,
            decode_tokens: 0,
            last_input_tokens: None,
            started_at: 1,
            finished_at: None,
            tools: Vec::new(),
        };
        database.insert_subagent_trace(trace.clone()).await.unwrap();
        let listed = database.list_subagent_traces(session.id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, SubagentStatus::Running);

        let tools = vec![ToolCallView {
            run_id,
            tool: "read_file".into(),
            detail: "a.rs".into(),
            allowed: true,
            blocked: None,
            subagent_id: Some("sa-1-1".into()),
            pending: None,
            target: Some("a.rs".into()),
        }];
        database
            .finish_subagent_trace(
                "sa-1-1".into(),
                SubagentStatus::Completed,
                "【子智能体 explore】完成".into(),
                None,
                "结论".into(),
                tools,
                Some(3),
                Some(4),
                Some(5),
                Some(100),
                1_000,
                800,
                4,
                Some(3),
                2,
            )
            .await
            .unwrap();
        let listed = database.list_subagent_traces(session.id).await.unwrap();
        assert_eq!(listed[0].status, SubagentStatus::Completed);
        assert_eq!(listed[0].tool_count, 1);
        assert_eq!(listed[0].input_tokens, Some(3));
        assert_eq!(listed[0].tools[0].subagent_id.as_deref(), Some("sa-1-1"));
        assert_eq!(
            database
                .recent_subagent_reports(session.id, 6)
                .await
                .unwrap()
                .len(),
            1
        );

        database.shutdown().await.unwrap();
        let database = Database::open(path).await.unwrap();
        database.delete_session(session.id).await.unwrap();
        assert!(database
            .list_subagent_traces(session.id)
            .await
            .unwrap()
            .is_empty());
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn running_subagent_traces_are_failed_on_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("interrupted.sqlite3");
        let database = Database::open(path.clone()).await.unwrap();
        let session = database.create_session().await.unwrap();
        let run_id = database
            .create_run_in_session(session.id, "work".into(), Mode::Plan, Vec::new())
            .await
            .unwrap();
        database
            .insert_subagent_trace(SubagentView {
                id: "sa-1-2".into(),
                run_id,
                session_id: session.id,
                agent: "explore".into(),
                description: "调研".into(),
                prompt: "读文件".into(),
                model: None,
                status: SubagentStatus::Running,
                summary: String::new(),
                error: None,
                content: String::new(),
                reasoning: String::new(),
                tool_count: 0,
                input_tokens: None,
                output_tokens: None,
                reasoning_tokens: None,
                first_token_ms: None,
                elapsed_ms: 0,
                decode_ms: 0,
                decode_tokens: 0,
                last_input_tokens: None,
                started_at: 1,
                finished_at: None,
                tools: Vec::new(),
            })
            .await
            .unwrap();
        database.shutdown().await.unwrap();
        let database = Database::open(path).await.unwrap();
        let listed = database.list_subagent_traces(session.id).await.unwrap();
        assert_eq!(listed[0].status, SubagentStatus::Failed);
        assert!(listed[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("Application exited"));
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn first_active_project_skips_archived_projects() {
        let database = Database::open(":memory:".into()).await.unwrap();
        assert_eq!(
            database.first_active_project_id().await.unwrap(),
            Some(DEFAULT_PROJECT_ID)
        );
        let side = database.create_project("Side".into(), None).await.unwrap();
        database
            .set_project_archived(DEFAULT_PROJECT_ID, true)
            .await
            .unwrap();
        assert_eq!(
            database.first_active_project_id().await.unwrap(),
            Some(side.id)
        );
        database.set_project_archived(side.id, true).await.unwrap();
        assert_eq!(database.first_active_project_id().await.unwrap(), None);
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn v4_migration_assigns_existing_sessions_to_the_default_project() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v3.sqlite3");
        let copy = path.clone();
        let worker = thread::spawn(move || {
            let connection = Connection::open(copy).unwrap();
            connection.execute_batch("CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT,title TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()),updated_at INTEGER DEFAULT (unixepoch()));
                CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT,prompt TEXT NOT NULL,mode TEXT CHECK(mode IN ('plan','code','confirm','auto','execute')),status TEXT,output TEXT,error TEXT,created_at INTEGER,finished_at INTEGER,session_id INTEGER REFERENCES sessions(id));
                CREATE INDEX runs_session_id ON runs(session_id);
                CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT,run_id INTEGER REFERENCES runs(id),action TEXT,detail TEXT,created_at INTEGER DEFAULT (unixepoch()));
                CREATE TABLE plan_cards (id INTEGER PRIMARY KEY,session_id INTEGER REFERENCES sessions(id),run_id INTEGER REFERENCES runs(id),draft TEXT,status TEXT,created_at INTEGER,decided_at INTEGER);
                CREATE TABLE run_metrics (run_id INTEGER PRIMARY KEY REFERENCES runs(id), session_id INTEGER NOT NULL REFERENCES sessions(id), provider TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER, elapsed_ms INTEGER NOT NULL, first_token_ms INTEGER);
                INSERT INTO sessions(id,title) VALUES(1,'legacy'),(2,'second');
                INSERT INTO runs VALUES(1,'old','code','completed','answer',NULL,1,2,1);
                PRAGMA user_version=3;").unwrap();
        });
        tauri::async_runtime::spawn_blocking(move || worker.join())
            .await
            .unwrap()
            .unwrap();
        let database = Database::open(path).await.unwrap();
        let projects = database.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "Maestro-Agent");
        let sessions = database.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions
            .iter()
            .all(|session| session.project_id == DEFAULT_PROJECT_ID && !session.archived));
        assert_eq!(
            database.session_detail(1).await.unwrap().runs[0].output,
            "answer"
        );
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn run_context_projection_roundtrips() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("context.sqlite3"))
            .await
            .unwrap();
        database.call(|connection| {
            connection.execute_batch("INSERT INTO sessions(id,title,project_id) VALUES(1,'s',1); INSERT INTO runs(id,prompt,mode,status,session_id) VALUES(1,'p','code','running',1);").map_err(db_error)
        }).await.unwrap();
        let projection = crate::domain::ContextProjection::new(
            vec![
                crate::domain::ChatMessage::text("system", "policy"),
                crate::domain::ChatMessage::text("user", "prompt"),
            ],
            vec![],
            None,
            42,
        );
        let hash = projection.prompt_hash.clone();
        database
            .save_run_context_projection(1, 1, projection)
            .await
            .unwrap();
        let loaded = database.run_context_projection(1).await.unwrap().unwrap();
        assert_eq!(loaded.prompt_hash, hash);
        assert_ne!(loaded.system_hash, loaded.prompt_hash);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.message_refs.len(), loaded.messages.len());
        assert_eq!(loaded.estimated_tokens, 42);
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn run_change_summary_tracks_files_and_reverted_state() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("changes.sqlite3"))
            .await
            .unwrap();
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        "INSERT INTO sessions(id,title,project_id) VALUES(1,'s',1);
                         INSERT INTO runs(id,prompt,mode,status,session_id) VALUES(1,'p','code','completed',1);
                         INSERT INTO run_file_changes(run_id,session_id,project_id,path,added,removed,before,after)
                         VALUES(1,1,1,'a.ts',2,1,'old','new');",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();
        let summary = database.run_change_summary(1).await.unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.additions, 2);
        assert_eq!(summary.deletions, 1);
        assert_eq!(summary.state, "applied");
        database
            .mark_run_changes_reverted(1, &["a.ts".to_string()])
            .await
            .unwrap();
        assert_eq!(
            database.run_change_summary(1).await.unwrap().state,
            "reverted"
        );
        assert_eq!(database.run_changes(1).await.unwrap()[0].before, "old");
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn activity_snapshot_tokens_and_null_project_scope() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("activity.sqlite3"))
            .await
            .unwrap();
        database
            .call(|connection| {
                connection
                    .execute_batch(
                        // 迁移已占用默认 project id=1，种子用独立 id；sessions.project_id
                        // 是 NOT NULL（无项目 = 默认项目 1），NULL 只能出现在
                        // run_file_changes 遗留行上——-1 哨兵是为它们兜底。
                        "INSERT INTO projects(id,name,path) VALUES(7,'p','/p');
                         INSERT INTO sessions(id,title,project_id) VALUES(1,'s1',7),(2,'s2',7);
                         INSERT INTO runs(id,prompt,mode,status,session_id) VALUES
                           (1,'a','code','completed',1),(2,'b','code','completed',1),(3,'c','code','completed',2);
                         INSERT INTO run_metrics(run_id,session_id,provider,model,input_tokens,output_tokens,elapsed_ms,cache_hit_tokens,cache_write_tokens) VALUES
                           (1,1,'anthropic','claude',100,50,1,900,200),
                           (2,1,'openai','gpt',100,50,1,900,200),
                           (3,2,'anthropic','claude',10,5,1,90,20);
                         INSERT INTO run_file_changes(run_id,session_id,project_id,path,added,removed,before,after) VALUES
                           (1,1,7,'a.ts',10,5,'x','y'),
                           (3,2,NULL,'orphan.ts',7,3,'p','q');",
                    )
                    .map_err(db_error)
            })
            .await
            .unwrap();

        let project = database.activity_snapshot(Some(7)).await.unwrap();
        // Anthropic：input+output+cache_read+cache_write = 1250；
        // OpenAI：cache 字段是 prompt_tokens 的子集 → 只计 input+output = 150。
        assert_eq!(project.today_lines, 15);
        assert_eq!(project.total_tokens, 1525);
        assert_eq!(project.peak_tokens, 1525);
        assert_eq!(project.longest_run_ms, 1);
        // 按模型聚合沿用 provider 口径：claude=run1+run3，gpt=run2。
        assert_eq!(
            project
                .models
                .iter()
                .map(|m| (m.model.as_str(), m.tokens, m.runs))
                .collect::<Vec<_>>(),
            vec![("claude", 1375, 2), ("gpt", 150, 1)],
        );
        assert_eq!(project.model_trend.len(), 2);
        assert!(project.model_trend.iter().all(|day| day.tokens > 0));

        // -1 = 孤儿行兜底视图：project_id IS NULL 的遗留行仍能可见。
        let detached = database.activity_snapshot(Some(-1)).await.unwrap();
        assert_eq!(detached.today_lines, 10);
        assert_eq!(detached.total_tokens, 0);

        // NULL 参数保持全量兼容（审计/总计用，UI 不再走这条路）。
        let everything = database.activity_snapshot(None).await.unwrap();
        assert_eq!(everything.today_lines, 25);
        assert_eq!(everything.total_tokens, 1525);
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn record_file_change_rejects_a_missing_session() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("changes.sqlite3"))
            .await
            .unwrap();
        // INSERT ... SELECT 对缺失 session 静默插 0 行——必须显式报错。
        assert!(database
            .record_file_change(1, 999, "a.ts".into(), 1, 0, "x".into(), "y".into())
            .await
            .is_err());
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn connector_schema_selection_and_conditional_snapshot_update() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("connectors.sqlite3"))
            .await
            .unwrap();
        let id = database
            .create_connector(
                crate::domain::ConnectorKind::Trello,
                "Trello".into(),
                true,
                30,
                None,
            )
            .await
            .unwrap();
        assert_eq!(database.connector_count().await.unwrap(), 1);
        database
            .set_resource_selection(
                id,
                "trello_board",
                vec![(
                    "b1".into(),
                    "Board".into(),
                    "https://trello.com/b/b1".into(),
                )],
            )
            .await
            .unwrap();
        assert_eq!(
            database
                .selected_resource_keys(id, "trello_board")
                .await
                .unwrap(),
            vec!["b1"]
        );

        let payload = serde_json::to_string(&serde_json::json!({
            "formatVersion": 2, "boardId": "b1", "name": "Board", "url": "https://trello.com/b/b1",
            "syncedAt": 1, "partial": false, "lists": [], "labels": [], "members": [],
        }))
        .unwrap();
        let write = |payload: String, cursor: &str| {
            database.save_resource_snapshot(
                id,
                "trello_board",
                "b1".into(),
                "Board".into(),
                "https://trello.com/b/b1".into(),
                payload,
                Some(cursor.into()),
                false,
            )
        };
        assert!(write(payload.clone(), "cursor-1").await.unwrap());
        assert_eq!(
            database
                .resource_action_cursor(id, "trello_board", "b1".into())
                .await
                .unwrap()
                .as_deref(),
            Some("cursor-1")
        );
        assert!(database
            .resource_data_json(id, "trello_board", "b1".into())
            .await
            .unwrap()
            .unwrap()
            .contains("b1"));

        // 未变化的看板在保存选择时必须保留快照和 cursor，避免每次保存都全量重取。
        database
            .set_resource_selection(
                id,
                "trello_board",
                vec![(
                    "b1".into(),
                    "Board".into(),
                    "https://trello.com/b/b1".into(),
                )],
            )
            .await
            .unwrap();
        assert!(database
            .resource_data_json(id, "trello_board", "b1".into())
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            database
                .resource_action_cursor(id, "trello_board", "b1".into())
                .await
                .unwrap()
                .as_deref(),
            Some("cursor-1")
        );

        // 取消选择会删除占位行；迟到的快照写入必须命中 0 行，不能复活看板。
        database
            .set_resource_selection(id, "trello_board", vec![])
            .await
            .unwrap();
        assert!(!write(payload, "cursor-2").await.unwrap());
        assert!(database
            .resource_data_json(id, "trello_board", "b1".into())
            .await
            .unwrap()
            .is_none());
        assert!(database.delete_connector(id).await.unwrap());
        database.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn automation_crud_and_due_scan_roundtrip() {
        let database = Database::open(":memory:".into()).await.unwrap();
        let schedule = serde_json::to_string(&crate::domain::Schedule::Interval { minutes: 60 }).unwrap();
        let model = r#"{"provider":"deepseek","baseUrl":"https://api.deepseek.com","model":"deepseek-chat","visionCapable":false,"memoryEnabled":true}"#;
        let now = crate::domain::unix_now();
        let id = database
            .create_automation("晨检", "跑测试", None, &schedule, "auto", model, None, None, Some(now - 10))
            .await
            .unwrap();
        // 到点扫描命中
        let due = database.due_automations(now).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].title, "晨检");
        assert_eq!(due[0].mode, crate::domain::Mode::Auto);
        assert!(matches!(due[0].schedule, crate::domain::Schedule::Interval { minutes: 60 }));
        // 运行历史与并发闸（run/session 外键真实化）
        assert!(!database.active_automation_run(id).await.unwrap());
        let project = database
            .create_project("p".into(), Some(std::env::temp_dir().to_string_lossy().into_owned()))
            .await
            .unwrap();
        let session = database.create_automation_session(project.id, id, "t").await.unwrap();
        assert_eq!(session.automation_id, Some(id));
        let real_run = database
            .create_run_in_session(session.id, "prompt".into(), Mode::Auto, Vec::new())
            .await
            .unwrap();
        database.insert_automation_run(id, Some(real_run), Some(session.id), "scheduled", now).await.unwrap();
        assert!(database.active_automation_run(id).await.unwrap());
        database.finalize_automation_run_by_run_id(real_run, "succeeded", None, now).await.unwrap();
        assert!(!database.active_automation_run(id).await.unwrap());
        let history = database.automation_history(id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, crate::domain::AutomationRunStatus::Succeeded);
        assert_eq!(database.count_scheduled_runs(id).await.unwrap(), 1);
        // skipped 不计入 scheduled 额度
        database.insert_finished_automation_run(id, "scheduled", "skipped", None, now).await.unwrap();
        assert_eq!(database.count_scheduled_runs(id).await.unwrap(), 1);
        // 相位推进后不再 due
        database.advance_automation_schedule(id, Some(now + 3600), true).await.unwrap();
        assert!(database.due_automations(now).await.unwrap().is_empty());
        // 暂停不扫描、恢复重锚
        database.set_automation_status(id, "paused", None).await.unwrap();
        let task = database.get_automation(id).await.unwrap().unwrap();
        assert!(matches!(task.status, crate::domain::AutomationStatus::Paused));
        assert_eq!(task.next_run_at, None);
        // 完结语义
        database.set_automation_status(id, "completed", None).await.unwrap();
        let task = database.get_automation(id).await.unwrap().unwrap();
        assert!(matches!(task.status, crate::domain::AutomationStatus::Completed));
        // 会话打标
        // 删除级联历史
        database.delete_automation(id).await.unwrap();
        assert!(database.get_automation(id).await.unwrap().is_none());
        assert!(database.automation_history(id).await.unwrap().is_empty());
    }

}

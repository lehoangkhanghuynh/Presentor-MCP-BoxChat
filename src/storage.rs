use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tokio_rusqlite::{
    Connection, Error as DatabaseError, OptionalExtension, TransactionBehavior, params, rusqlite,
};

use crate::context::{TaskContext, TaskStatus};

const SCHEMA_VERSION: i64 = 1;
const MAX_DATABASE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TASKS: i64 = 500;
const MAX_PROGRESS_REPORTS: i64 = 500;
const CLOSED_TASK_RETENTION_SECONDS: u64 = 90 * 24 * 60 * 60;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY NOT NULL,
    agent_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('assigned', 'running', 'blocked', 'ready_for_review')),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    acceptance_criteria_json TEXT NOT NULL,
    expires_at_unix TEXT NOT NULL,
    created_at_unix INTEGER NOT NULL,
    updated_at_unix INTEGER NOT NULL,
    closed_at_unix INTEGER
);

CREATE TABLE IF NOT EXISTS progress_reports (
    id INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('running', 'blocked', 'ready_for_review')),
    message TEXT NOT NULL,
    blocker TEXT,
    reported_at_unix INTEGER NOT NULL CHECK (reported_at_unix >= 0)
);

CREATE INDEX IF NOT EXISTS idx_progress_reports_task_time
    ON progress_reports(task_id, reported_at_unix DESC, id DESC);
"#;

#[derive(Clone)]
pub struct TaskStore {
    connection: Connection,
}

impl TaskStore {
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(StoreError::Io)?;
        }

        let connection = Connection::open(path)
            .await
            .map_err(StoreError::OpenDatabase)?;
        Self::initialize(connection, true).await
    }

    #[cfg(test)]
    pub(crate) async fn open_in_memory() -> Result<Self, StoreError> {
        let connection = Connection::open_in_memory()
            .await
            .map_err(StoreError::OpenDatabase)?;
        Self::initialize(connection, false).await
    }

    async fn initialize(
        connection: Connection,
        require_delete_journal: bool,
    ) -> Result<Self, StoreError> {
        let page_size_and_limit = connection
            .call(move |connection| {
                connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
                connection.pragma_update(None, "foreign_keys", "ON")?;
                connection.pragma_update(None, "synchronous", "FULL")?;

                let journal_mode: String =
                    connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                if require_delete_journal && !journal_mode.eq_ignore_ascii_case("delete") {
                    return Err(rusqlite::Error::InvalidQuery);
                }

                let page_size: i64 =
                    connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
                if page_size <= 0 {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                let max_pages = MAX_DATABASE_BYTES / page_size as u64;
                let effective_max_pages: i64 = connection.query_row(
                    &format!("PRAGMA max_page_count = {max_pages}"),
                    [],
                    |row| row.get(0),
                )?;
                let schema_version: i64 =
                    connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;

                Ok((
                    page_size as u64,
                    max_pages,
                    effective_max_pages as u64,
                    schema_version,
                ))
            })
            .await
            .map_err(StoreError::Database)?;

        let (_, max_pages, effective_max_pages, schema_version) = page_size_and_limit;
        if effective_max_pages > max_pages {
            return Err(StoreError::DatabaseLimitExceeded);
        }
        if schema_version > SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion(schema_version));
        }
        if schema_version == 0 {
            connection
                .call(|connection| {
                    connection.execute_batch(&format!(
                        "BEGIN IMMEDIATE;\n{SCHEMA}\nPRAGMA user_version = {SCHEMA_VERSION};\nCOMMIT;"
                    ))
                })
                .await
                .map_err(StoreError::Database)?;
        }

        Ok(Self { connection })
    }

    pub async fn register_task(&self, context: &TaskContext) -> Result<(), StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        self.register_task_at(context, now_unix).await
    }

    async fn register_task_at(
        &self,
        context: &TaskContext,
        now_unix: u64,
    ) -> Result<(), StoreError> {
        let now_unix = to_sqlite_timestamp(now_unix)?;
        let retention_cutoff = now_unix.saturating_sub(CLOSED_TASK_RETENTION_SECONDS as i64);
        let task_id = context.task_id.clone();
        let agent_id = context.agent_id.clone();
        let status = context.status.as_db_str().to_owned();
        let title = context.title.clone();
        let description = context.description.clone();
        let repository_id = context.repository_id.clone();
        let workspace_id = context.workspace_id.clone();
        let branch = context.branch.clone();
        let acceptance_criteria = serde_json::to_string(&context.acceptance_criteria)
            .map_err(StoreError::Serialization)?;
        let expires_at_unix = context.expires_at_unix.to_string();
        let closed_at_unix = (context.status == TaskStatus::ReadyForReview).then_some(now_unix);

        let registered = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "DELETE FROM tasks WHERE closed_at_unix IS NOT NULL AND closed_at_unix <= ?1",
                    [retention_cutoff],
                )?;

                let exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE task_id = ?1)",
                    [&task_id],
                    |row| row.get(0),
                )?;
                if !exists {
                    let task_count: i64 =
                        transaction
                            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))?;
                    if task_count >= MAX_TASKS {
                        transaction.rollback()?;
                        return Ok(false);
                    }
                }

                transaction.execute(
                    r#"
                    INSERT INTO tasks (
                        task_id, agent_id, status, title, description, repository_id,
                        workspace_id, branch, acceptance_criteria_json, expires_at_unix,
                        created_at_unix, updated_at_unix, closed_at_unix
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)
                    ON CONFLICT(task_id) DO UPDATE SET
                        agent_id = excluded.agent_id,
                        status = excluded.status,
                        title = excluded.title,
                        description = excluded.description,
                        repository_id = excluded.repository_id,
                        workspace_id = excluded.workspace_id,
                        branch = excluded.branch,
                        acceptance_criteria_json = excluded.acceptance_criteria_json,
                        expires_at_unix = excluded.expires_at_unix,
                        updated_at_unix = excluded.updated_at_unix,
                        closed_at_unix = CASE
                            WHEN tasks.status = 'ready_for_review'
                                AND excluded.status = 'ready_for_review'
                            THEN COALESCE(tasks.closed_at_unix, excluded.closed_at_unix)
                            ELSE excluded.closed_at_unix
                        END
                    "#,
                    params![
                        task_id,
                        agent_id,
                        status,
                        title,
                        description,
                        repository_id,
                        workspace_id,
                        branch,
                        acceptance_criteria,
                        expires_at_unix,
                        now_unix,
                        closed_at_unix
                    ],
                )?;
                transaction.commit()?;
                Ok(true)
            })
            .await
            .map_err(StoreError::Database)?;

        if !registered {
            return Err(StoreError::TaskCapacityReached);
        }
        Ok(())
    }

    pub async fn task_snapshot(
        &self,
        task_id: &str,
        agent_id: &str,
    ) -> Result<Option<TaskSnapshot>, StoreError> {
        let task_id = task_id.to_owned();
        let agent_id = agent_id.to_owned();
        let snapshot = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let task = transaction
                    .query_row(
                        r#"
                        SELECT task_id, agent_id, status, title, description, repository_id,
                               workspace_id, branch, acceptance_criteria_json
                        FROM tasks
                        WHERE task_id = ?1 AND agent_id = ?2
                        "#,
                        params![task_id, agent_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, String>(5)?,
                                row.get::<_, String>(6)?,
                                row.get::<_, String>(7)?,
                                row.get::<_, String>(8)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some(task) = task else {
                    transaction.commit()?;
                    return Ok(None);
                };
                let latest_progress = query_latest_progress(&transaction, &task.0, &task.1)?;
                transaction.commit()?;
                Ok(Some((task, latest_progress)))
            })
            .await
            .map_err(StoreError::Database)?;

        let Some((task, latest_progress)) = snapshot else {
            return Ok(None);
        };
        let acceptance_criteria =
            serde_json::from_str(&task.8).map_err(StoreError::Serialization)?;
        if !matches!(
            task.2.as_str(),
            "assigned" | "running" | "blocked" | "ready_for_review"
        ) {
            return Err(StoreError::InvalidTaskStatus);
        }

        Ok(Some(TaskSnapshot {
            task: StoredTask {
                task_id: task.0,
                agent_id: task.1,
                status: task.2,
                title: task.3,
                description: task.4,
                repository_id: task.5,
                workspace_id: task.6,
                branch: task.7,
                acceptance_criteria,
            },
            latest_progress,
        }))
    }

    pub async fn record_progress(
        &self,
        task_id: &str,
        agent_id: &str,
        status: &str,
        message: &str,
        blocker: Option<&str>,
    ) -> Result<StoredProgress, StoreError> {
        if !matches!(status, "running" | "blocked" | "ready_for_review") {
            return Err(StoreError::InvalidProgressStatus);
        }
        let now_unix = to_sqlite_timestamp(current_unix_time().map_err(StoreError::Io)?)?;
        let retention_cutoff = now_unix.saturating_sub(CLOSED_TASK_RETENTION_SECONDS as i64);
        let task_id = task_id.to_owned();
        let agent_id = agent_id.to_owned();
        let status = status.to_owned();
        let message = message.to_owned();
        let blocker = blocker.map(str::to_owned);

        let progress = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "DELETE FROM tasks WHERE closed_at_unix IS NOT NULL AND closed_at_unix <= ?1",
                    [retention_cutoff],
                )?;
                let closed_at_unix = (status == "ready_for_review").then_some(now_unix);
                let updated = transaction.execute(
                    r#"
                    UPDATE tasks
                    SET status = ?1, updated_at_unix = ?2, closed_at_unix = ?3
                    WHERE task_id = ?4 AND agent_id = ?5
                    "#,
                    params![status, now_unix, closed_at_unix, task_id, agent_id],
                )?;
                if updated == 0 {
                    transaction.rollback()?;
                    return Ok(None);
                }

                transaction.execute(
                    r#"
                    INSERT INTO progress_reports (
                        task_id, agent_id, status, message, blocker, reported_at_unix
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                    "#,
                    params![task_id, agent_id, status, message, blocker, now_unix],
                )?;
                transaction.execute(
                    r#"
                    DELETE FROM progress_reports
                    WHERE id NOT IN (
                        SELECT id FROM progress_reports
                        ORDER BY reported_at_unix DESC, id DESC
                        LIMIT ?1
                    )
                    "#,
                    [MAX_PROGRESS_REPORTS],
                )?;
                transaction.commit()?;

                Ok(Some(StoredProgress {
                    task_id,
                    agent_id,
                    status,
                    message,
                    blocker,
                    reported_at_unix: now_unix as u64,
                    durability: "sqlite",
                }))
            })
            .await
            .map_err(StoreError::Database)?;

        progress.ok_or(StoreError::TaskNotFound)
    }

    #[cfg(test)]
    async fn task_exists(&self, task_id: &str) -> Result<bool, StoreError> {
        let task_id = task_id.to_owned();
        self.connection
            .call(move |connection| {
                connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE task_id = ?1)",
                    [task_id],
                    |row| row.get(0),
                )
            })
            .await
            .map_err(StoreError::Database)
    }

    #[cfg(test)]
    async fn prune_closed_tasks_at(&self, now_unix: u64) -> Result<(), StoreError> {
        let cutoff =
            to_sqlite_timestamp(now_unix)?.saturating_sub(CLOSED_TASK_RETENTION_SECONDS as i64);
        self.connection
            .call(move |connection| {
                connection.execute(
                    "DELETE FROM tasks WHERE closed_at_unix IS NOT NULL AND closed_at_unix <= ?1",
                    [cutoff],
                )?;
                Ok(())
            })
            .await
            .map_err(StoreError::Database)
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StoredProgress {
    pub task_id: String,
    pub agent_id: String,
    pub status: String,
    pub message: String,
    pub blocker: Option<String>,
    pub reported_at_unix: u64,
    pub durability: &'static str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StoredTask {
    pub task_id: String,
    pub agent_id: String,
    pub status: String,
    pub title: String,
    pub description: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub branch: String,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub task: StoredTask,
    pub latest_progress: Option<StoredProgress>,
}

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    OpenDatabase(rusqlite::Error),
    Database(DatabaseError),
    Serialization(serde_json::Error),
    TaskCapacityReached,
    TaskNotFound,
    InvalidProgressStatus,
    InvalidTaskStatus,
    DatabaseLimitExceeded,
    UnsupportedSchemaVersion(i64),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "could not access the task database: {error}"),
            Self::OpenDatabase(error) => {
                write!(formatter, "could not open the task database: {error}")
            }
            Self::Database(error) => write!(formatter, "SQLite operation failed: {error}"),
            Self::Serialization(error) => {
                write!(formatter, "could not serialize task data: {error}")
            }
            Self::TaskCapacityReached => {
                formatter.write_str("task storage reached its 500-task limit")
            }
            Self::TaskNotFound => formatter.write_str("task is not registered for this agent"),
            Self::InvalidProgressStatus => formatter.write_str("invalid progress status"),
            Self::InvalidTaskStatus => formatter.write_str("invalid persisted task status"),
            Self::DatabaseLimitExceeded => {
                formatter.write_str("existing SQLite database exceeds the 128 MiB limit")
            }
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "unsupported SQLite schema version {version}")
            }
        }
    }
}

fn query_latest_progress(
    connection: &rusqlite::Connection,
    task_id: &str,
    agent_id: &str,
) -> rusqlite::Result<Option<StoredProgress>> {
    connection
        .query_row(
            r#"
            SELECT task_id, agent_id, status, message, blocker, reported_at_unix
            FROM progress_reports
            WHERE task_id = ?1 AND agent_id = ?2
            ORDER BY reported_at_unix DESC, id DESC
            LIMIT 1
            "#,
            params![task_id, agent_id],
            |row| {
                let status: String = row.get(2)?;
                if !matches!(status.as_str(), "running" | "blocked" | "ready_for_review") {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                Ok(StoredProgress {
                    task_id: row.get(0)?,
                    agent_id: row.get(1)?,
                    status,
                    message: row.get(3)?,
                    blocker: row.get(4)?,
                    reported_at_unix: row.get::<_, i64>(5)? as u64,
                    durability: "sqlite",
                })
            },
        )
        .optional()
}

impl std::error::Error for StoreError {}

fn to_sqlite_timestamp(timestamp: u64) -> Result<i64, StoreError> {
    i64::try_from(timestamp).map_err(|_| {
        StoreError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "timestamp exceeds SQLite integer range",
        ))
    })
}

fn current_unix_time() -> Result<u64, io::Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| io::Error::other(format!("system clock is before Unix epoch: {error}")))
}

impl TaskStatus {
    fn as_db_str(&self) -> &'static str {
        match self {
            Self::Assigned => "assigned",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::ReadyForReview => "ready_for_review",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_context(task_id: &str, status: TaskStatus) -> TaskContext {
        TaskContext {
            schema_version: 1,
            task_id: task_id.to_owned(),
            agent_id: format!("agent-{task_id}"),
            status,
            title: "Persist task progress".to_owned(),
            description: "Store task and progress state.".to_owned(),
            repository_id: "repo-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            branch: format!("agent/{task_id}"),
            acceptance_criteria: vec!["Progress survives a restart.".to_owned()],
            allowed_tools: vec!["tasks.get".to_owned(), "tasks.report_progress".to_owned()],
            expires_at_unix: u64::MAX,
        }
    }

    fn temporary_database_path() -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "presentor-mcp-boxchat-{}-{unique}.sqlite3",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn progress_survives_reopening_the_database() {
        let path = temporary_database_path();
        let store = TaskStore::open(&path).await.expect("open database");
        let context = task_context("task-persist", TaskStatus::Blocked);
        store.register_task(&context).await.expect("register task");
        let first = store
            .record_progress(
                &context.task_id,
                &context.agent_id,
                "running",
                "First update.",
                None,
            )
            .await
            .expect("write first progress");
        drop(store);

        let reopened = TaskStore::open(&path).await.expect("reopen database");
        let snapshot = reopened
            .task_snapshot(&context.task_id, &context.agent_id)
            .await
            .expect("read task snapshot")
            .expect("task exists");

        assert_eq!(snapshot.task.status, "running");
        assert_eq!(snapshot.latest_progress.expect("progress exists"), first);
        drop(reopened);
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn task_snapshot_is_bound_to_its_agent() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        let context = task_context("task-agent-bound", TaskStatus::Running);
        store.register_task(&context).await.expect("register task");

        let snapshot = store
            .task_snapshot(&context.task_id, "another-agent")
            .await
            .expect("read task snapshot");

        assert!(snapshot.is_none());
    }

    #[tokio::test]
    async fn reassigned_tasks_do_not_expose_the_previous_agents_progress() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        let previous_context = task_context("task-reassigned", TaskStatus::Running);
        store
            .register_task(&previous_context)
            .await
            .expect("register previous assignment");
        store
            .record_progress(
                &previous_context.task_id,
                &previous_context.agent_id,
                "running",
                "Previous agent update.",
                None,
            )
            .await
            .expect("record previous agent progress");

        let mut new_context = task_context("task-reassigned", TaskStatus::Assigned);
        new_context.agent_id = "agent-new".to_owned();
        store
            .register_task(&new_context)
            .await
            .expect("register new assignment");
        let snapshot = store
            .task_snapshot(&new_context.task_id, &new_context.agent_id)
            .await
            .expect("read new assignment");

        assert!(
            snapshot
                .expect("new assignment exists")
                .latest_progress
                .is_none()
        );
    }

    #[tokio::test]
    async fn retention_removes_old_ready_for_review_tasks_but_keeps_active_tasks() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        let now = 2_000_000_000;
        let old_closed_at = now - CLOSED_TASK_RETENTION_SECONDS - 1;
        let closed_context = task_context("task-closed", TaskStatus::ReadyForReview);
        let active_context = task_context("task-active", TaskStatus::Running);

        store
            .register_task_at(&closed_context, old_closed_at)
            .await
            .expect("register closed task");
        store
            .register_task_at(&active_context, old_closed_at)
            .await
            .expect("register active task");
        store
            .prune_closed_tasks_at(now)
            .await
            .expect("prune expired closed tasks");

        assert!(
            !store
                .task_exists(&closed_context.task_id)
                .await
                .expect("check closed task")
        );
        assert!(
            store
                .task_exists(&active_context.task_id)
                .await
                .expect("check active task")
        );
    }

    #[tokio::test]
    async fn database_page_limit_is_128_mib() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        let (page_size, max_pages) = store
            .connection
            .call(|connection| {
                let page_size: i64 =
                    connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
                let max_pages: i64 =
                    connection.query_row("PRAGMA max_page_count", [], |row| row.get(0))?;
                Ok::<_, rusqlite::Error>((page_size, max_pages))
            })
            .await
            .expect("read database page limit");

        assert!(page_size * max_pages <= MAX_DATABASE_BYTES as i64);
        assert!(page_size * max_pages > MAX_DATABASE_BYTES as i64 - page_size);
    }

    #[tokio::test]
    async fn task_capacity_is_enforced_without_evicting_active_tasks() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        for index in 0..MAX_TASKS {
            let context = task_context(&format!("task-{index}"), TaskStatus::Running);
            store
                .register_task_at(&context, 1_000)
                .await
                .expect("register task within capacity");
        }

        let overflow_context = task_context("task-overflow", TaskStatus::Running);
        let result = store.register_task_at(&overflow_context, 1_000).await;

        assert!(matches!(result, Err(StoreError::TaskCapacityReached)));
    }

    #[tokio::test]
    async fn progress_history_is_capped_at_500_reports() {
        let store = TaskStore::open_in_memory().await.expect("open database");
        let context = task_context("task-progress-cap", TaskStatus::Running);
        store.register_task(&context).await.expect("register task");
        for index in 0..=MAX_PROGRESS_REPORTS {
            store
                .record_progress(
                    &context.task_id,
                    &context.agent_id,
                    "running",
                    &format!("Update {index}"),
                    None,
                )
                .await
                .expect("record progress");
        }

        let report_count = store
            .connection
            .call(|connection| {
                connection.query_row("SELECT COUNT(*) FROM progress_reports", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .expect("count progress reports");

        assert_eq!(report_count, MAX_PROGRESS_REPORTS);
    }
}

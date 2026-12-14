use std::{
    collections::HashSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio_rusqlite::{
    Connection, Error as DatabaseError, OptionalExtension, TransactionBehavior, params, rusqlite,
};

use crate::context::{TaskContext, TaskStatus};

const SCHEMA_VERSION: i64 = 6;
const SCHEMA_V2_VERSION: i64 = 2;
const SCHEMA_V3_VERSION: i64 = 3;
const SCHEMA_V4_VERSION: i64 = 4;
const SCHEMA_V5_VERSION: i64 = 5;

/// Tenant that owns all rows created before multi-tenant support (schema v3).
pub const DEFAULT_TENANT_ID: &str = "default";
const MAX_TENANT_ID_LENGTH: usize = 64;
const MAX_DATABASE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TASKS: i64 = 500;
const MAX_PROJECTS_PER_TENANT: i64 = 100;
const MAX_PROGRESS_REPORTS: i64 = 500;
const MAX_SCOPE_REQUESTS: i64 = 500;
const MAX_PUSH_REQUESTS: i64 = 500;
const MAX_AUDIT_EVENTS: i64 = 1_000;
const CLOSED_TASK_RETENTION_SECONDS: u64 = 90 * 24 * 60 * 60;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
type PersistedTaskContext = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
);

const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY NOT NULL,
    agent_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN (
        'queued', 'assigned', 'running', 'blocked',
        'ready_for_review', 'completed', 'cancelled', 'failed'
    )),
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    acceptance_criteria_json TEXT NOT NULL,
    allowed_tools_json TEXT NOT NULL DEFAULT '["tasks.get","tasks.report_progress"]',
    requested_by_user_id INTEGER,
    requested_chat_id INTEGER,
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

CREATE TABLE IF NOT EXISTS scope_extension_requests (
    request_id TEXT PRIMARY KEY NOT NULL,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    requested_tools_json TEXT NOT NULL,
    resource_constraints_json TEXT NOT NULL,
    reason TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'revoked')),
    requested_at_unix INTEGER NOT NULL CHECK (requested_at_unix >= 0),
    expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
    decided_by_user_id INTEGER,
    decided_chat_id INTEGER,
    decided_at_unix INTEGER,
    decision_note TEXT
);

CREATE INDEX IF NOT EXISTS idx_scope_requests_task_status
    ON scope_extension_requests(task_id, status, requested_at_unix DESC);

CREATE TABLE IF NOT EXISTS scope_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    request_id TEXT NOT NULL UNIQUE REFERENCES scope_extension_requests(request_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    granted_tools_json TEXT NOT NULL,
    resource_constraints_json TEXT NOT NULL,
    granted_by_user_id INTEGER NOT NULL,
    granted_chat_id INTEGER NOT NULL,
    granted_at_unix INTEGER NOT NULL CHECK (granted_at_unix >= 0),
    expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
    revoked_at_unix INTEGER
);

CREATE INDEX IF NOT EXISTS idx_scope_grants_task_agent
    ON scope_grants(task_id, agent_id, expires_at_unix);

CREATE TABLE IF NOT EXISTS audit_events (
    id INTEGER PRIMARY KEY,
    correlation_id TEXT NOT NULL,
    task_id TEXT,
    agent_id TEXT,
    actor_user_id INTEGER,
    actor_role TEXT,
    chat_id INTEGER,
    event_type TEXT NOT NULL,
    resource_id TEXT,
    outcome TEXT NOT NULL,
    detail TEXT,
    created_at_unix INTEGER NOT NULL CHECK (created_at_unix >= 0)
);

CREATE INDEX IF NOT EXISTS idx_audit_events_task_time
    ON audit_events(task_id, created_at_unix DESC, id DESC);
"#;

#[derive(Clone)]
pub struct TaskStore {
    connection: Connection,
    tenant_id: Arc<str>,
    database_path: Option<Arc<PathBuf>>,
}

impl TaskStore {
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir().map_err(StoreError::Io)?.join(path)
        };
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(StoreError::Io)?;
        }

        let connection = Connection::open(&path)
            .await
            .map_err(StoreError::OpenDatabase)?;
        Self::initialize(connection, true, Some(path)).await
    }

    #[cfg(test)]
    pub(crate) async fn open_in_memory() -> Result<Self, StoreError> {
        let connection = Connection::open_in_memory()
            .await
            .map_err(StoreError::OpenDatabase)?;
        Self::initialize(connection, false, None).await
    }

    async fn initialize(
        connection: Connection,
        require_delete_journal: bool,
        database_path: Option<PathBuf>,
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
                        "BEGIN IMMEDIATE;\n{SCHEMA_V2}\nPRAGMA user_version = {SCHEMA_V2_VERSION};\nCOMMIT;"
                    ))
                })
                .await
                .map_err(StoreError::Database)?;
        } else if schema_version == 1 {
            connection
                .call(migrate_v1_to_v2)
                .await
                .map_err(StoreError::Database)?;
        }
        if schema_version < SCHEMA_V3_VERSION {
            connection
                .call(migrate_v2_to_v3)
                .await
                .map_err(StoreError::Database)?;
        }
        if schema_version < SCHEMA_V4_VERSION {
            connection
                .call(migrate_v3_to_v4)
                .await
                .map_err(StoreError::Database)?;
        }
        if schema_version < SCHEMA_V5_VERSION {
            connection
                .call(migrate_v4_to_v5)
                .await
                .map_err(StoreError::Database)?;
        }
        if schema_version < SCHEMA_VERSION {
            connection
                .call(migrate_v5_to_v6)
                .await
                .map_err(StoreError::Database)?;
        }

        Ok(Self {
            connection,
            tenant_id: Arc::from(DEFAULT_TENANT_ID),
            database_path: database_path.map(Arc::new),
        })
    }

    /// Returns a handle scoped to `tenant_id`. Every read and write through the
    /// returned handle is limited to that tenant's rows and quotas.
    pub fn for_tenant(&self, tenant_id: &str) -> Result<Self, StoreError> {
        validate_tenant_id(tenant_id)?;
        Ok(Self {
            connection: self.connection.clone(),
            tenant_id: Arc::from(tenant_id),
            database_path: self.database_path.clone(),
        })
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn database_path(&self) -> Option<&Path> {
        self.database_path.as_deref().map(PathBuf::as_path)
    }

    pub async fn create_project(&self, input: NewProject, now_unix: u64) -> Result<(), StoreError> {
        let tenant_id = self.tenant_id.to_string();
        let created_at_unix = to_sqlite_timestamp(now_unix)?;
        self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE tenant_id = ?1 AND project_id = ?2)",
                    params![tenant_id, input.project_id],
                    |row| row.get(0),
                )?;
                if exists {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::DuplicateProjectId));
                }
                let count: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM projects WHERE tenant_id = ?1",
                    [&tenant_id],
                    |row| row.get(0),
                )?;
                if count >= MAX_PROJECTS_PER_TENANT {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::ProjectCapacityReached));
                }
                transaction.execute(
                    r#"
                    INSERT INTO projects (
                        project_id, tenant_id, repository_id, name, goal,
                        created_by_user_id, requested_chat_id, created_at_unix
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                    "#,
                    params![
                        input.project_id,
                        tenant_id,
                        input.repository_id,
                        input.name,
                        input.goal,
                        input.created_by_user_id,
                        input.requested_chat_id,
                        created_at_unix
                    ],
                )?;
                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id: input.correlation_id,
                        task_id: None,
                        agent_id: None,
                        actor_user_id: Some(input.created_by_user_id),
                        actor_role: Some(input.actor_role),
                        chat_id: Some(input.requested_chat_id),
                        event_type: "project.created".to_owned(),
                        resource_id: Some(input.project_id),
                        outcome: "succeeded".to_owned(),
                        detail: Some(format!("Created project: {}", input.name)),
                        created_at_unix: now_unix,
                    },
                )?;
                transaction.commit()?;
                Ok(Ok(()))
            })
            .await
            .map_err(StoreError::Database)?
    }

    pub async fn project_snapshot(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectSnapshot>, StoreError> {
        let project_id = project_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let project = transaction
                    .query_row(
                        r#"
                        SELECT project_id, repository_id, name, goal,
                               created_by_user_id, requested_chat_id, created_at_unix
                        FROM projects
                        WHERE tenant_id = ?1 AND project_id = ?2
                        "#,
                        params![tenant_id, project_id],
                        |row| {
                            Ok(StoredProject {
                                project_id: row.get(0)?,
                                repository_id: row.get(1)?,
                                name: row.get(2)?,
                                goal: row.get(3)?,
                                created_by_user_id: row.get(4)?,
                                requested_chat_id: row.get(5)?,
                                created_at_unix: row.get::<_, i64>(6)?.max(0) as u64,
                            })
                        },
                    )
                    .optional()?;
                let Some(project) = project else {
                    transaction.commit()?;
                    return Ok(None);
                };
                let mut statement = transaction.prepare(
                    r#"
                    SELECT task_id, agent_id, status, title, branch
                    FROM tasks
                    WHERE tenant_id = ?1 AND project_id = ?2
                    ORDER BY created_at_unix ASC, task_id ASC
                    "#,
                )?;
                let rows = statement.query_map(params![tenant_id, project.project_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?;
                let mut work_items = Vec::new();
                for row in rows {
                    let (task_id, agent_id, status, title, branch) = row?;
                    let latest_progress =
                        query_latest_progress(&transaction, &tenant_id, &task_id, &agent_id)?;
                    work_items.push(ProjectWorkItem {
                        task_id,
                        agent_id,
                        status,
                        title,
                        branch,
                        latest_progress,
                    });
                }
                drop(statement);
                transaction.commit()?;
                Ok(Some(ProjectSnapshot {
                    project,
                    work_items,
                }))
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn register_task(&self, context: &TaskContext) -> Result<(), StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        self.register_task_at(context, now_unix).await
    }

    /// Confirms a task context belongs to an already-created task in this
    /// tenant. MCP sessions must not create or overwrite task authority from a
    /// context file supplied at process startup.
    pub async fn verify_task_context(&self, context: &TaskContext) -> Result<(), StoreError> {
        if context.tenant_id != self.tenant_id.as_ref() {
            return Err(StoreError::TaskContextMismatch);
        }
        let tenant_id = self.tenant_id.to_string();
        let task_id = context.task_id.clone();
        let agent_id = context.agent_id.clone();
        let title = context.title.clone();
        let description = context.description.clone();
        let repository_id = context.repository_id.clone();
        let workspace_id = context.workspace_id.clone();
        let branch = context.branch.clone();
        let acceptance_criteria = serde_json::to_string(&context.acceptance_criteria)
            .map_err(StoreError::Serialization)?;
        let allowed_tools =
            serde_json::to_string(&context.allowed_tools).map_err(StoreError::Serialization)?;
        let expires_at_unix = context.expires_at_unix.to_string();
        let matches = self
            .connection
            .call(move |connection| {
                let stored: Option<PersistedTaskContext> = connection
                    .query_row(
                        "SELECT agent_id, status, title, description, repository_id, workspace_id, branch, acceptance_criteria_json, allowed_tools_json, expires_at_unix FROM tasks WHERE tenant_id = ?1 AND task_id = ?2",
                        params![tenant_id, task_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?)),
                    )
                    .optional()?;
                Ok(stored.is_some_and(|(stored_agent, status, stored_title, stored_description, stored_repo, stored_workspace, stored_branch, stored_criteria, stored_tools, stored_expiry)| {
                    stored_agent == agent_id
                        && is_active_agent_task_status(&status)
                        && stored_title == title
                        && stored_description == description
                        && stored_repo == repository_id
                        && stored_workspace == workspace_id
                        && stored_branch == branch
                        && stored_criteria == acceptance_criteria
                        && stored_tools == allowed_tools
                        && stored_expiry == expires_at_unix
                }))
            })
            .await
            .map_err(StoreError::Database)?;
        if matches {
            Ok(())
        } else {
            Err(StoreError::TaskContextMismatch)
        }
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
        let allowed_tools =
            serde_json::to_string(&context.allowed_tools).map_err(StoreError::Serialization)?;
        let expires_at_unix = context.expires_at_unix.to_string();
        let closed_at_unix = (context.status == TaskStatus::ReadyForReview).then_some(now_unix);
        let tenant_id = self.tenant_id.to_string();

        let registered = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "DELETE FROM tasks WHERE tenant_id = ?1 AND closed_at_unix IS NOT NULL AND closed_at_unix <= ?2",
                    params![tenant_id, retention_cutoff],
                )?;

                let existing_task: Option<String> = transaction
                    .query_row(
                        "SELECT status FROM tasks WHERE task_id = ?1 AND tenant_id = ?2",
                        params![task_id, tenant_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match existing_task {
                    Some(status) if !is_active_agent_task_status(&status) => {
                        transaction.rollback()?;
                        return Ok(RegisterOutcome::Inactive);
                    }
                    Some(_) => {}
                    None => {
                        let task_count: i64 = transaction.query_row(
                            "SELECT COUNT(*) FROM tasks WHERE tenant_id = ?1",
                            [&tenant_id],
                            |row| row.get(0),
                        )?;
                        if task_count >= MAX_TASKS {
                            transaction.rollback()?;
                            return Ok(RegisterOutcome::CapacityReached);
                        }
                    }
                }

                let changed = transaction.execute(
                    r#"
                    INSERT INTO tasks (
                        task_id, agent_id, status, title, description, repository_id,
                        workspace_id, branch, acceptance_criteria_json, allowed_tools_json,
                        expires_at_unix, created_at_unix, updated_at_unix, closed_at_unix,
                        tenant_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?13, ?14)
                    ON CONFLICT(task_id) DO UPDATE SET
                        agent_id = excluded.agent_id,
                        status = CASE
                            WHEN tasks.agent_id = excluded.agent_id THEN tasks.status
                            ELSE excluded.status
                        END,
                        title = excluded.title,
                        description = excluded.description,
                        repository_id = excluded.repository_id,
                        workspace_id = excluded.workspace_id,
                        branch = excluded.branch,
                        acceptance_criteria_json = excluded.acceptance_criteria_json,
                        allowed_tools_json = excluded.allowed_tools_json,
                        expires_at_unix = excluded.expires_at_unix,
                        updated_at_unix = excluded.updated_at_unix,
                        closed_at_unix = CASE
                            WHEN tasks.agent_id = excluded.agent_id THEN tasks.closed_at_unix
                            ELSE excluded.closed_at_unix
                        END
                    WHERE tasks.tenant_id = excluded.tenant_id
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
                        allowed_tools,
                        expires_at_unix,
                        now_unix,
                        closed_at_unix,
                        tenant_id
                    ],
                )?;
                if changed == 0 {
                    transaction.rollback()?;
                    return Ok(RegisterOutcome::OwnedByAnotherTenant);
                }
                transaction.commit()?;
                Ok(RegisterOutcome::Registered)
            })
            .await
            .map_err(StoreError::Database)?;

        match registered {
            RegisterOutcome::Registered => Ok(()),
            RegisterOutcome::CapacityReached => Err(StoreError::TaskCapacityReached),
            RegisterOutcome::OwnedByAnotherTenant => Err(StoreError::DuplicateTaskId),
            RegisterOutcome::Inactive => Err(StoreError::TaskNotActive),
        }
    }

    pub async fn task_snapshot(
        &self,
        task_id: &str,
        agent_id: &str,
    ) -> Result<Option<TaskSnapshot>, StoreError> {
        let task_id = task_id.to_owned();
        let agent_id = agent_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        let snapshot = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let task = transaction
                    .query_row(
                        r#"
                        SELECT task_id, agent_id, status, title, description, repository_id,
                               workspace_id, branch, acceptance_criteria_json, project_id
                        FROM tasks
                        WHERE task_id = ?1 AND agent_id = ?2 AND tenant_id = ?3
                        "#,
                        params![task_id, agent_id, tenant_id],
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
                                row.get::<_, Option<String>>(9)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some(task) = task else {
                    transaction.commit()?;
                    return Ok(None);
                };
                let latest_progress =
                    query_latest_progress(&transaction, &tenant_id, &task.0, &task.1)?;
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
        if !is_known_task_status(&task.2) {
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
                project_id: task.9,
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
        let tenant_id = self.tenant_id.to_string();

        let progress = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "DELETE FROM tasks WHERE tenant_id = ?1 AND closed_at_unix IS NOT NULL AND closed_at_unix <= ?2",
                    params![tenant_id, retention_cutoff],
                )?;
                let closed_at_unix = (status == "ready_for_review").then_some(now_unix);
                let updated = transaction.execute(
                    r#"
                    UPDATE tasks
                    SET status = ?1, updated_at_unix = ?2, closed_at_unix = ?3
                    WHERE task_id = ?4
                      AND agent_id = ?5
                      AND tenant_id = ?6
                      AND status IN ('assigned', 'running', 'blocked', 'ready_for_review')
                    "#,
                    params![
                        status,
                        now_unix,
                        closed_at_unix,
                        task_id,
                        agent_id,
                        tenant_id
                    ],
                )?;
                if updated == 0 {
                    transaction.rollback()?;
                    return Ok(None);
                }

                transaction.execute(
                    r#"
                    INSERT INTO progress_reports (
                        task_id, agent_id, status, message, blocker, reported_at_unix, tenant_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                    "#,
                    params![
                        task_id, agent_id, status, message, blocker, now_unix, tenant_id
                    ],
                )?;
                transaction.execute(
                    r#"
                    DELETE FROM progress_reports
                    WHERE tenant_id = ?2
                      AND id NOT IN (
                        SELECT id FROM progress_reports
                        WHERE tenant_id = ?2
                        ORDER BY reported_at_unix DESC, id DESC
                        LIMIT ?1
                    )
                    "#,
                    params![MAX_PROGRESS_REPORTS, tenant_id],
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

    pub async fn create_push_request(
        &self,
        request: NewPushRequest,
        now_unix: u64,
    ) -> Result<PushRequestRecord, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let expires_sqlite = to_sqlite_timestamp(request.expires_at_unix)?;
        let tenant_id = self.tenant_id.to_string();
        self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let task: Option<(String, String, String, String)> = transaction
                    .query_row(
                        "SELECT agent_id, status, repository_id, branch FROM tasks WHERE task_id = ?1 AND tenant_id = ?2",
                        params![request.task_id, tenant_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((agent_id, status, repository_id, branch)) = task else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotFound));
                };
                if agent_id != request.agent_id
                    || repository_id != request.repository_id
                    || branch != request.branch
                {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::InvalidPushRequest));
                }
                if status != "ready_for_review" {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotReadyForPush));
                }
                let active: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM push_requests WHERE tenant_id = ?1 AND task_id = ?2 AND status IN ('pending', 'approved'))",
                    params![tenant_id, request.task_id],
                    |row| row.get(0),
                )?;
                if active {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestAlreadyActive));
                }
                let count: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM push_requests WHERE tenant_id = ?1",
                    [&tenant_id],
                    |row| row.get(0),
                )?;
                if count >= MAX_PUSH_REQUESTS {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestCapacityReached));
                }
                transaction.execute(
                    r#"
                    INSERT INTO push_requests (
                        request_id, tenant_id, task_id, agent_id, repository_id, branch,
                        head_sha, base_sha, title, body, status, requested_at_unix,
                        expires_at_unix
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', ?11, ?12)
                    "#,
                    params![
                        request.request_id,
                        tenant_id,
                        request.task_id,
                        request.agent_id,
                        request.repository_id,
                        request.branch,
                        request.head_sha,
                        request.base_sha,
                        request.title,
                        request.body,
                        now_sqlite,
                        expires_sqlite
                    ],
                )?;
                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id: request.correlation_id,
                        task_id: Some(request.task_id.clone()),
                        agent_id: Some(request.agent_id.clone()),
                        actor_user_id: None,
                        actor_role: Some("agent".to_owned()),
                        chat_id: None,
                        event_type: "github.push_requested".to_owned(),
                        resource_id: Some(request.request_id.clone()),
                        outcome: "pending_approval".to_owned(),
                        detail: Some(format!(
                            "{}:{} commit {}",
                            request.repository_id, request.branch, request.head_sha
                        )),
                        created_at_unix: now_unix,
                    },
                )?;
                let record = query_push_request(&transaction, &tenant_id, &request.request_id)?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                transaction.commit()?;
                Ok(Ok(record))
            })
            .await
            .map_err(StoreError::Database)?
    }

    pub async fn get_push_request(
        &self,
        request_id: &str,
    ) -> Result<Option<PushRequestRecord>, StoreError> {
        let request_id = request_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| query_push_request(connection, &tenant_id, &request_id))
            .await
            .map_err(StoreError::Database)
    }

    pub async fn pending_push_request_notifications(
        &self,
        now_unix: u64,
    ) -> Result<Vec<PushRequestRecord>, StoreError> {
        let now_unix = to_sqlite_timestamp(now_unix)?;
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT request_id FROM push_requests WHERE tenant_id = ?1 AND status = 'pending' AND expires_at_unix > ?2 AND director_notified_at_unix IS NULL ORDER BY requested_at_unix ASC LIMIT 500",
                )?;
                let ids = statement
                    .query_map(params![tenant_id, now_unix], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(statement);
                ids.into_iter()
                    .map(|id| {
                        query_push_request(connection, &tenant_id, &id)?
                            .ok_or(rusqlite::Error::QueryReturnedNoRows)
                    })
                    .collect()
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn mark_push_request_notification_sent(
        &self,
        request_id: &str,
        now_unix: u64,
    ) -> Result<bool, StoreError> {
        let request_id = request_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        let now_unix = to_sqlite_timestamp(now_unix)?;
        self.connection
            .call(move |connection| {
                let changed = connection.execute(
                    "UPDATE push_requests SET director_notified_at_unix = ?1 WHERE request_id = ?2 AND tenant_id = ?3 AND status = 'pending' AND director_notified_at_unix IS NULL",
                    params![now_unix, request_id, tenant_id],
                )?;
                Ok(changed == 1)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn decide_push_request(
        &self,
        decision: PushRequestDecision,
    ) -> Result<PushRequestRecord, StoreError> {
        let request_id = decision.request_id.clone();
        let correlation_id = decision.correlation_id.clone();
        let decision_note = decision.decision_note.clone();
        let tenant_id = self.tenant_id.to_string();
        let now_sqlite = to_sqlite_timestamp(decision.now_unix)?;
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(request) = query_push_request(&transaction, &tenant_id, &request_id)? else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestNotFound));
                };
                if request.status == "approved"
                    && request.decided_by_user_id == Some(decision.director_user_id)
                    && request.decided_chat_id == Some(decision.director_chat_id)
                    && decision.approve
                {
                    if request.expires_at_unix <= decision.now_unix {
                        transaction.execute(
                            "UPDATE push_requests SET status = 'expired' WHERE request_id = ?1 AND tenant_id = ?2 AND status = 'approved'",
                            params![request_id, tenant_id],
                        )?;
                        transaction.commit()?;
                        return Ok(Err(StoreError::PushRequestExpired));
                    }
                    transaction.commit()?;
                    return Ok(Ok(request));
                }
                if request.status == "completed" && decision.approve {
                    transaction.commit()?;
                    return Ok(Ok(request));
                }
                if request.status != "pending" {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestNotPending(request.status)));
                }
                if request.expires_at_unix <= decision.now_unix {
                    transaction.execute(
                        "UPDATE push_requests SET status = 'expired' WHERE request_id = ?1 AND tenant_id = ?2",
                        params![request_id, tenant_id],
                    )?;
                    transaction.commit()?;
                    return Ok(Err(StoreError::PushRequestExpired));
                }
                let status = if decision.approve { "approved" } else { "rejected" };
                transaction.execute(
                    "UPDATE push_requests SET status = ?1, decided_by_user_id = ?2, decided_chat_id = ?3, decided_at_unix = ?4, decision_note = ?5 WHERE request_id = ?6 AND tenant_id = ?7 AND status = 'pending'",
                    params![status, decision.director_user_id, decision.director_chat_id, now_sqlite, decision_note, request_id, tenant_id],
                )?;
                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id,
                        task_id: Some(request.task_id.clone()),
                        agent_id: Some(request.agent_id.clone()),
                        actor_user_id: Some(decision.director_user_id),
                        actor_role: Some("director".to_owned()),
                        chat_id: Some(decision.director_chat_id),
                        event_type: if decision.approve { "github.push_approved" } else { "github.push_rejected" }.to_owned(),
                        resource_id: Some(request_id.clone()),
                        outcome: status.to_owned(),
                        detail: Some(format!("{}:{} commit {}", request.repository_id, request.branch, request.head_sha)),
                        created_at_unix: decision.now_unix,
                    },
                )?;
                let updated = query_push_request(&transaction, &tenant_id, &request_id)?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                transaction.commit()?;
                Ok(Ok(updated))
            })
            .await
            .map_err(StoreError::Database)?
    }

    pub async fn complete_push_request(
        &self,
        request_id: &str,
        pull_request_url: &str,
        now_unix: u64,
    ) -> Result<(), StoreError> {
        let request_id = request_id.to_owned();
        let pull_request_url = pull_request_url.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(request) = query_push_request(&transaction, &tenant_id, &request_id)? else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestNotFound));
                };
                if request.status == "completed" {
                    transaction.commit()?;
                    return Ok(Ok(()));
                }
                if request.status != "approved" {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::PushRequestNotPending(request.status)));
                }
                transaction.execute(
                    "UPDATE push_requests SET status = 'completed', pull_request_url = ?1 WHERE request_id = ?2 AND tenant_id = ?3 AND status = 'approved'",
                    params![pull_request_url, request_id, tenant_id],
                )?;
                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id: format!("corr-{request_id}-complete"),
                        task_id: Some(request.task_id),
                        agent_id: Some(request.agent_id),
                        actor_user_id: None,
                        actor_role: Some("github_adapter".to_owned()),
                        chat_id: None,
                        event_type: "github.pull_request_created".to_owned(),
                        resource_id: Some(request_id),
                        outcome: "succeeded".to_owned(),
                        detail: Some(pull_request_url),
                        created_at_unix: now_unix,
                    },
                )?;
                transaction.commit()?;
                Ok(Ok(()))
            })
            .await
            .map_err(StoreError::Database)?
    }

    pub async fn create_orchestrated_task(
        &self,
        input: NewOrchestratedTask,
        now_unix: u64,
    ) -> Result<OrchestratedTaskSummary, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let retention_cutoff = now_sqlite.saturating_sub(CLOSED_TASK_RETENTION_SECONDS as i64);
        let acceptance_criteria_json =
            serde_json::to_string(&input.acceptance_criteria).map_err(StoreError::Serialization)?;
        let allowed_tools_json =
            serde_json::to_string(&input.allowed_tools).map_err(StoreError::Serialization)?;
        let expires_at_str = input.expires_at_unix.to_string();

        let task_id = input.task_id.clone();
        let agent_id = input.agent_id.clone();
        let title = input.title.clone();
        let description = input.description.clone();
        let repository_id = input.repository_id.clone();
        let workspace_id = input.workspace_id.clone();
        let branch = input.branch.clone();
        let project_id = input.project_id.clone();
        let correlation_id = input.correlation_id.clone();
        let requested_by_user_id = input.requested_by_user_id;
        let requested_chat_id = input.requested_chat_id;
        let tenant_id = self.tenant_id.to_string();

        let created = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "DELETE FROM tasks WHERE tenant_id = ?1 AND closed_at_unix IS NOT NULL AND closed_at_unix <= ?2",
                    params![tenant_id, retention_cutoff],
                )?;

                let exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE task_id = ?1 AND tenant_id = ?2)",
                    params![task_id, tenant_id],
                    |row| row.get(0),
                )?;
                if exists {
                    transaction.rollback()?;
                    return Ok(None);
                }

                let task_count: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM tasks WHERE tenant_id = ?1",
                    [&tenant_id],
                    |row| row.get(0),
                )?;
                if task_count >= MAX_TASKS {
                    transaction.rollback()?;
                    return Ok(Some(Err(StoreError::TaskCapacityReached)));
                }

                if let Some(project_id) = &project_id {
                    let project_repository: Option<String> = transaction
                        .query_row(
                            "SELECT repository_id FROM projects WHERE tenant_id = ?1 AND project_id = ?2",
                            params![tenant_id, project_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    match project_repository {
                        None => {
                            transaction.rollback()?;
                            return Ok(Some(Err(StoreError::ProjectNotFound)));
                        }
                        Some(project_repository) if project_repository != repository_id => {
                            transaction.rollback()?;
                            return Ok(Some(Err(StoreError::ProjectRepositoryMismatch)));
                        }
                        Some(_) => {}
                    }
                }

                transaction.execute(
                    r#"
                    INSERT INTO tasks (
                        task_id, agent_id, status, title, description, repository_id,
                        workspace_id, branch, acceptance_criteria_json, allowed_tools_json,
                        requested_by_user_id, requested_chat_id,
                        expires_at_unix, created_at_unix, updated_at_unix, closed_at_unix,
                        tenant_id, project_id
                    ) VALUES (?1, ?2, 'assigned', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, NULL, ?14, ?15)
                    "#,
                    params![
                        task_id,
                        agent_id,
                        title,
                        description,
                        repository_id,
                        workspace_id,
                        branch,
                        acceptance_criteria_json,
                        allowed_tools_json,
                        requested_by_user_id,
                        requested_chat_id,
                        expires_at_str,
                        now_sqlite,
                        tenant_id,
                        project_id
                    ],
                )?;

                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id,
                        task_id: Some(task_id.clone()),
                        agent_id: Some(agent_id),
                        actor_user_id: Some(requested_by_user_id),
                        actor_role: Some("requester".to_owned()),
                        chat_id: Some(requested_chat_id),
                        event_type: "task.created".to_owned(),
                        resource_id: Some(repository_id),
                        outcome: "succeeded".to_owned(),
                        detail: Some(format!("Assigned task {task_id}")),
                        created_at_unix: now_unix,
                    },
                )?;

                let summary = query_orchestrator_task(&transaction, &tenant_id, &task_id)?;
                transaction.commit()?;
                Ok(Some(Ok(summary)))
            })
            .await
            .map_err(StoreError::Database)?;

        match created {
            None => Err(StoreError::DuplicateTaskId),
            Some(Err(error)) => Err(error),
            Some(Ok(Some(summary))) => Ok(summary),
            Some(Ok(None)) => Err(StoreError::TaskNotFound),
        }
    }

    pub async fn get_task_for_orchestrator(
        &self,
        task_id: &str,
    ) -> Result<Option<OrchestratedTaskSummary>, StoreError> {
        let task_id = task_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let summary = query_orchestrator_task(&transaction, &tenant_id, &task_id)?;
                transaction.commit()?;
                Ok(summary)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn list_tasks_for_orchestrator(
        &self,
        limit: usize,
    ) -> Result<Vec<OrchestratedTaskSummary>, StoreError> {
        let limit = i64::try_from(limit.clamp(1, 50)).unwrap_or(10);
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let mut statement = transaction.prepare(
                    r#"
                    SELECT task_id
                    FROM tasks
                    WHERE tenant_id = ?2
                    ORDER BY
                        CASE WHEN status IN ('queued', 'assigned', 'running', 'blocked') THEN 0 ELSE 1 END ASC,
                        updated_at_unix DESC,
                        created_at_unix DESC
                    LIMIT ?1
                    "#,
                )?;
                let task_ids: Vec<String> = statement
                    .query_map(params![limit, tenant_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(statement);

                let mut summaries = Vec::with_capacity(task_ids.len());
                for task_id in task_ids {
                    if let Some(summary) = query_orchestrator_task(&transaction, &tenant_id, &task_id)? {
                        summaries.push(summary);
                    }
                }
                transaction.commit()?;
                Ok(summaries)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn cancel_task(
        &self,
        task_id: &str,
        actor_user_id: i64,
        actor_role: &str,
        chat_id: i64,
        correlation_id: &str,
        now_unix: u64,
    ) -> Result<CancelTaskOutcome, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let task_id = task_id.to_owned();
        let actor_role = actor_role.to_owned();
        let correlation_id = correlation_id.to_owned();
        let tenant_id = self.tenant_id.to_string();

        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let current: Option<(String, String)> = transaction
                    .query_row(
                        "SELECT status, agent_id FROM tasks WHERE task_id = ?1 AND tenant_id = ?2",
                        params![task_id, tenant_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((status, agent_id)) = current else {
                    transaction.commit()?;
                    return Ok(CancelTaskOutcome::NotFound);
                };

                if matches!(status.as_str(), "cancelled" | "completed" | "failed") {
                    transaction.commit()?;
                    return Ok(CancelTaskOutcome::AlreadyTerminal { task_id, status });
                }

                transaction.execute(
                    r#"
                    UPDATE tasks
                    SET status = 'cancelled', updated_at_unix = ?1, closed_at_unix = NULL
                    WHERE task_id = ?2 AND tenant_id = ?3
                    "#,
                    params![now_sqlite, task_id, tenant_id],
                )?;

                let revoked_grants = transaction.execute(
                    r#"
                    UPDATE scope_grants
                    SET revoked_at_unix = ?1
                    WHERE task_id = ?2 AND tenant_id = ?3 AND revoked_at_unix IS NULL
                    "#,
                    params![now_sqlite, task_id, tenant_id],
                )?;

                let revoked_requests = transaction.execute(
                    r#"
                    UPDATE scope_extension_requests
                    SET status = 'revoked',
                        decided_by_user_id = ?1,
                        decided_chat_id = ?2,
                        decided_at_unix = ?3,
                        decision_note = 'Task cancelled'
                    WHERE task_id = ?4 AND tenant_id = ?5 AND status = 'pending'
                    "#,
                    params![actor_user_id, chat_id, now_sqlite, task_id, tenant_id],
                )?;
                transaction.execute(
                    "UPDATE push_requests SET status = 'revoked' WHERE tenant_id = ?1 AND task_id = ?2 AND status IN ('pending', 'approved')",
                    params![tenant_id, task_id],
                )?;

                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id,
                        task_id: Some(task_id.clone()),
                        agent_id: Some(agent_id),
                        actor_user_id: Some(actor_user_id),
                        actor_role: Some(actor_role),
                        chat_id: Some(chat_id),
                        event_type: "task.cancelled".to_owned(),
                        resource_id: Some(task_id.clone()),
                        outcome: "succeeded".to_owned(),
                        detail: Some(format!(
                            "Revoked {revoked_grants} grants and {revoked_requests} pending requests"
                        )),
                        created_at_unix: now_unix,
                    },
                )?;

                transaction.commit()?;
                Ok(CancelTaskOutcome::Cancelled {
                    task_id,
                    revoked_grants,
                    revoked_requests,
                })
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn create_scope_extension_request(
        &self,
        request: NewScopeExtensionRequest,
        now_unix: u64,
    ) -> Result<ScopeExtensionRequestRecord, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let expires_sqlite = to_sqlite_timestamp(request.expires_at_unix)?;
        let requested_tools_json =
            serde_json::to_string(&request.requested_tools).map_err(StoreError::Serialization)?;
        let constraints_json = serde_json::to_string(&request.resource_constraints)
            .map_err(StoreError::Serialization)?;
        let tenant_id = self.tenant_id.to_string();

        let result = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let task_row: Option<(String, String, String, String)> = transaction
                    .query_row(
                        "SELECT agent_id, status, repository_id, workspace_id FROM tasks WHERE task_id = ?1 AND tenant_id = ?2",
                        params![request.task_id, tenant_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((agent_id, status, repository_id, workspace_id)) = task_row else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotFound));
                };
                if agent_id != request.agent_id {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotFound));
                }
                if !is_active_agent_task_status(&status) {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotActive));
                }
                if repository_id != request.repository_id || workspace_id != request.workspace_id {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::InvalidScopeGrant(
                        "scope extension must target the task's bound repository and workspace",
                    )));
                }

                let count: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM scope_extension_requests WHERE tenant_id = ?1",
                    [&tenant_id],
                    |row| row.get(0),
                )?;
                if count >= MAX_SCOPE_REQUESTS {
                    transaction.execute(
                        r#"
                        DELETE FROM scope_extension_requests
                        WHERE tenant_id = ?1 AND request_id IN (
                            SELECT request_id FROM scope_extension_requests
                            WHERE tenant_id = ?1 AND status != 'pending'
                            ORDER BY requested_at_unix ASC
                            LIMIT 1
                        )
                        "#,
                        [&tenant_id],
                    )?;
                    let count_after: i64 = transaction.query_row(
                        "SELECT COUNT(*) FROM scope_extension_requests WHERE tenant_id = ?1",
                        [&tenant_id],
                        |row| row.get(0),
                    )?;
                    if count_after >= MAX_SCOPE_REQUESTS {
                        transaction.rollback()?;
                        return Ok(Err(StoreError::ScopeRequestCapacityReached));
                    }
                }

                transaction.execute(
                    r#"
                    INSERT INTO scope_extension_requests (
                        request_id, task_id, agent_id, repository_id, workspace_id,
                        requested_tools_json, resource_constraints_json, reason, status,
                        requested_at_unix, expires_at_unix, tenant_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11)
                    "#,
                    params![
                        request.request_id,
                        request.task_id,
                        request.agent_id,
                        request.repository_id,
                        request.workspace_id,
                        requested_tools_json,
                        constraints_json,
                        request.reason,
                        now_sqlite,
                        expires_sqlite,
                        tenant_id
                    ],
                )?;

                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id: request.correlation_id,
                        task_id: Some(request.task_id.clone()),
                        agent_id: Some(request.agent_id.clone()),
                        actor_user_id: None,
                        actor_role: Some("agent".to_owned()),
                        chat_id: None,
                        event_type: "scope_extension.requested".to_owned(),
                        resource_id: Some(request.request_id.clone()),
                        outcome: "pending".to_owned(),
                        detail: Some(format!("Requested tools: {}", request.requested_tools.join(", "))),
                        created_at_unix: now_unix,
                    },
                )?;

                let record = query_scope_request(&transaction, &tenant_id, &request.request_id)?;
                transaction.commit()?;
                Ok(Ok(record))
            })
            .await
            .map_err(StoreError::Database)?;

        match result {
            Ok(Some(record)) => Ok(record),
            Ok(None) => Err(StoreError::ScopeRequestNotFound),
            Err(error) => Err(error),
        }
    }

    pub async fn get_scope_extension_request(
        &self,
        request_id: &str,
    ) -> Result<Option<ScopeExtensionRequestRecord>, StoreError> {
        let request_id = request_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let record = query_scope_request(&transaction, &tenant_id, &request_id)?;
                transaction.commit()?;
                Ok(record)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn pending_scope_extension_notifications(
        &self,
        now_unix: u64,
    ) -> Result<Vec<ScopeExtensionRequestRecord>, StoreError> {
        let now_unix = to_sqlite_timestamp(now_unix)?;
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT request_id FROM scope_extension_requests WHERE tenant_id = ?1 AND status = 'pending' AND expires_at_unix > ?2 AND director_notified_at_unix IS NULL ORDER BY requested_at_unix ASC LIMIT 500",
                )?;
                let ids = statement
                    .query_map(params![tenant_id, now_unix], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                ids.iter()
                    .map(|id| {
                        query_scope_request(connection, &tenant_id, id)?.ok_or(
                            rusqlite::Error::QueryReturnedNoRows,
                        )
                    })
                    .collect()
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn mark_scope_extension_notification_sent(
        &self,
        request_id: &str,
        now_unix: u64,
    ) -> Result<bool, StoreError> {
        let request_id = request_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        let now_unix = to_sqlite_timestamp(now_unix)?;
        self.connection
            .call(move |connection| {
                let changed = connection.execute(
                    "UPDATE scope_extension_requests SET director_notified_at_unix = ?1 WHERE request_id = ?2 AND tenant_id = ?3 AND status = 'pending' AND director_notified_at_unix IS NULL",
                    params![now_unix, request_id, tenant_id],
                )?;
                Ok(changed == 1)
            })
            .await
            .map_err(StoreError::Database)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn approve_scope_extension(
        &self,
        request_id: &str,
        grant_id: &str,
        granted_tools: Option<Vec<String>>,
        director_user_id: i64,
        director_chat_id: i64,
        grant_ttl_seconds: u64,
        correlation_id: &str,
        now_unix: u64,
    ) -> Result<ScopeGrantRecord, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let request_id = request_id.to_owned();
        let grant_id = grant_id.to_owned();
        let correlation_id = correlation_id.to_owned();
        let tenant_id = self.tenant_id.to_string();

        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(req) = query_scope_request(&transaction, &tenant_id, &request_id)? else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::ScopeRequestNotFound));
                };

                if req.status != "pending" {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::ScopeRequestNotPending(req.status)));
                }
                if req.expires_at_unix <= now_unix {
                    transaction.execute(
                        "UPDATE scope_extension_requests SET status = 'expired' WHERE request_id = ?1 AND tenant_id = ?2",
                        params![request_id, tenant_id],
                    )?;
                    transaction.commit()?;
                    return Ok(Err(StoreError::ScopeRequestExpired));
                }

                let task_row: Option<(String, String)> = transaction
                    .query_row(
                        "SELECT status, expires_at_unix FROM tasks WHERE task_id = ?1 AND agent_id = ?2 AND tenant_id = ?3",
                        params![req.task_id, req.agent_id, tenant_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((task_status, task_expires_str)) = task_row else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotFound));
                };
                if !is_active_agent_task_status(&task_status) {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::TaskNotActive));
                }
                let task_expires_at = task_expires_str.parse::<u64>().unwrap_or(0);
                let grant_expires_at = now_unix
                    .saturating_add(grant_ttl_seconds)
                    .min(task_expires_at);
                if grant_expires_at <= now_unix {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::InvalidScopeGrant(
                        "task session has already expired",
                    )));
                }

                let final_tools = match granted_tools {
                    Some(subset) => {
                        if subset.is_empty() {
                            transaction.rollback()?;
                            return Ok(Err(StoreError::InvalidScopeGrant(
                                "at least one requested tool must be approved",
                            )));
                        }
                        let mut unique = HashSet::new();
                        let mut normalized = Vec::with_capacity(subset.len());
                        for tool in subset {
                            if !req.requested_tools.contains(&tool) {
                                transaction.rollback()?;
                                return Ok(Err(StoreError::InvalidScopeGrant(
                                    "approval cannot grant tools outside the request",
                                )));
                            }
                            if unique.insert(tool.clone()) {
                                normalized.push(tool);
                            }
                        }
                        normalized
                    }
                    None => req.requested_tools.clone(),
                };

                let granted_tools_json = serde_json::to_string(&final_tools)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
                let constraints_json = serde_json::to_string(&req.resource_constraints)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
                let grant_expires_sqlite = to_sqlite_timestamp_rusqlite(grant_expires_at)?;

                transaction.execute(
                    r#"
                    UPDATE scope_extension_requests
                    SET status = 'approved',
                        decided_by_user_id = ?1,
                        decided_chat_id = ?2,
                        decided_at_unix = ?3,
                        decision_note = ?4
                    WHERE request_id = ?5
                    "#,
                    params![
                        director_user_id,
                        director_chat_id,
                        now_sqlite,
                        format!("Approved tools: {}", final_tools.join(", ")),
                        request_id
                    ],
                )?;

                transaction.execute(
                    r#"
                    INSERT INTO scope_grants (
                        grant_id, request_id, task_id, agent_id, repository_id, workspace_id,
                        granted_tools_json, resource_constraints_json, granted_by_user_id,
                        granted_chat_id, granted_at_unix, expires_at_unix, revoked_at_unix,
                        tenant_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13)
                    "#,
                    params![
                        grant_id,
                        request_id,
                        req.task_id,
                        req.agent_id,
                        req.repository_id,
                        req.workspace_id,
                        granted_tools_json,
                        constraints_json,
                        director_user_id,
                        director_chat_id,
                        now_sqlite,
                        grant_expires_sqlite,
                        tenant_id
                    ],
                )?;

                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id,
                        task_id: Some(req.task_id.clone()),
                        agent_id: Some(req.agent_id.clone()),
                        actor_user_id: Some(director_user_id),
                        actor_role: Some("director".to_owned()),
                        chat_id: Some(director_chat_id),
                        event_type: "scope_extension.approved".to_owned(),
                        resource_id: Some(request_id.clone()),
                        outcome: "approved".to_owned(),
                        detail: Some(format!("Grant {grant_id}: {}", final_tools.join(", "))),
                        created_at_unix: now_unix,
                    },
                )?;

                let grant = ScopeGrantRecord {
                    grant_id,
                    request_id,
                    task_id: req.task_id,
                    agent_id: req.agent_id,
                    repository_id: req.repository_id,
                    workspace_id: req.workspace_id,
                    granted_tools: final_tools,
                    resource_constraints: req.resource_constraints,
                    granted_by_user_id: director_user_id,
                    granted_chat_id: director_chat_id,
                    granted_at_unix: now_unix,
                    expires_at_unix: grant_expires_at,
                    revoked_at_unix: None,
                };
                transaction.commit()?;
                Ok(Ok(grant))
            })
            .await
            .map_err(StoreError::Database)?
    }

    pub async fn reject_scope_extension(
        &self,
        request_id: &str,
        reason: Option<String>,
        director_user_id: i64,
        director_chat_id: i64,
        correlation_id: &str,
        now_unix: u64,
    ) -> Result<ScopeExtensionRequestRecord, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let request_id = request_id.to_owned();
        let correlation_id = correlation_id.to_owned();
        let tenant_id = self.tenant_id.to_string();

        let result = self
            .connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(req) = query_scope_request(&transaction, &tenant_id, &request_id)? else {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::ScopeRequestNotFound));
                };
                if req.status != "pending" {
                    transaction.rollback()?;
                    return Ok(Err(StoreError::ScopeRequestNotPending(req.status)));
                }

                transaction.execute(
                    r#"
                    UPDATE scope_extension_requests
                    SET status = 'rejected',
                        decided_by_user_id = ?1,
                        decided_chat_id = ?2,
                        decided_at_unix = ?3,
                        decision_note = ?4
                    WHERE request_id = ?5
                    "#,
                    params![
                        director_user_id,
                        director_chat_id,
                        now_sqlite,
                        reason,
                        request_id
                    ],
                )?;

                insert_audit_event(
                    &transaction,
                    &tenant_id,
                    &NewAuditEvent {
                        correlation_id,
                        task_id: Some(req.task_id.clone()),
                        agent_id: Some(req.agent_id.clone()),
                        actor_user_id: Some(director_user_id),
                        actor_role: Some("director".to_owned()),
                        chat_id: Some(director_chat_id),
                        event_type: "scope_extension.rejected".to_owned(),
                        resource_id: Some(request_id.clone()),
                        outcome: "rejected".to_owned(),
                        detail: reason,
                        created_at_unix: now_unix,
                    },
                )?;

                let updated = query_scope_request(&transaction, &tenant_id, &request_id)?;
                transaction.commit()?;
                Ok(Ok(updated))
            })
            .await
            .map_err(StoreError::Database)?;

        match result {
            Ok(Some(record)) => Ok(record),
            Ok(None) => Err(StoreError::ScopeRequestNotFound),
            Err(error) => Err(error),
        }
    }

    pub async fn active_granted_tools(
        &self,
        task_id: &str,
        agent_id: &str,
        now_unix: u64,
    ) -> Result<Vec<String>, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let task_id = task_id.to_owned();
        let agent_id = agent_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let mut statement = connection.prepare(
                    r#"
                    SELECT g.granted_tools_json
                    FROM scope_grants g
                    INNER JOIN tasks t ON t.task_id = g.task_id AND t.tenant_id = g.tenant_id
                    WHERE g.task_id = ?1
                      AND g.agent_id = ?2
                      AND g.tenant_id = ?4
                      AND t.tenant_id = ?4
                      AND g.revoked_at_unix IS NULL
                      AND g.expires_at_unix > ?3
                      AND t.status IN ('assigned', 'running', 'blocked', 'ready_for_review')
                    "#,
                )?;
                let rows = statement
                    .query_map(params![task_id, agent_id, now_sqlite, tenant_id], |row| {
                        row.get::<_, String>(0)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                let mut tools = Vec::new();
                let mut seen = HashSet::new();
                for json_tools in rows {
                    let parsed: Vec<String> = serde_json::from_str(&json_tools).map_err(|err| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(err),
                        )
                    })?;
                    for tool in parsed {
                        if seen.insert(tool.clone()) {
                            tools.push(tool);
                        }
                    }
                }
                Ok(tools)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn active_grant_allows_path(
        &self,
        task_id: &str,
        agent_id: &str,
        path: &str,
        now_unix: u64,
    ) -> Result<bool, StoreError> {
        let now_sqlite = to_sqlite_timestamp(now_unix)?;
        let task_id = task_id.to_owned();
        let agent_id = agent_id.to_owned();
        let path = path.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let mut statement = connection.prepare(
                    r#"
                    SELECT g.granted_tools_json, g.resource_constraints_json
                    FROM scope_grants g
                    INNER JOIN tasks t ON t.task_id = g.task_id AND t.tenant_id = g.tenant_id
                    WHERE g.task_id = ?1
                      AND g.agent_id = ?2
                      AND g.tenant_id = ?4
                      AND t.tenant_id = ?4
                      AND g.revoked_at_unix IS NULL
                      AND g.expires_at_unix > ?3
                      AND t.status IN ('assigned', 'running', 'blocked', 'ready_for_review')
                    "#,
                )?;
                let rows = statement
                    .query_map(params![task_id, agent_id, now_sqlite, tenant_id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?;
                for row in rows {
                    let (tools_json, constraints_json) = row?;
                    let tools: Vec<String> = serde_json::from_str(&tools_json).map_err(|err| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(err),
                        )
                    })?;
                    if !tools.iter().any(|tool| tool == "repositories.read_file") {
                        continue;
                    }
                    let constraints: ResourceConstraints = serde_json::from_str(&constraints_json)
                        .map_err(|err| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(err),
                            )
                        })?;
                    if constraints.paths.iter().any(|allowed| allowed == &path) {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn record_audit_event(&self, event: NewAuditEvent) -> Result<(), StoreError> {
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                insert_audit_event(&transaction, &tenant_id, &event)?;
                transaction.commit()?;
                Ok(())
            })
            .await
            .map_err(StoreError::Database)
    }

    pub async fn recent_audit_events(
        &self,
        task_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEventRecord>, StoreError> {
        let task_id = task_id.map(str::to_owned);
        let limit = i64::try_from(limit.clamp(1, 100)).unwrap_or(20);
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                let mut statement = if task_id.is_some() {
                    connection.prepare(
                        r#"
                        SELECT id, correlation_id, task_id, agent_id, actor_user_id, actor_role,
                               chat_id, event_type, resource_id, outcome, detail, created_at_unix
                        FROM audit_events
                        WHERE tenant_id = ?3 AND task_id = ?1
                        ORDER BY created_at_unix DESC, id DESC
                        LIMIT ?2
                        "#,
                    )?
                } else {
                    connection.prepare(
                        r#"
                        SELECT id, correlation_id, task_id, agent_id, actor_user_id, actor_role,
                               chat_id, event_type, resource_id, outcome, detail, created_at_unix
                        FROM audit_events
                        WHERE tenant_id = ?2
                        ORDER BY created_at_unix DESC, id DESC
                        LIMIT ?1
                        "#,
                    )?
                };

                let map_row = |row: &rusqlite::Row<'_>| {
                    Ok(AuditEventRecord {
                        id: row.get(0)?,
                        correlation_id: row.get(1)?,
                        task_id: row.get(2)?,
                        agent_id: row.get(3)?,
                        actor_user_id: row.get(4)?,
                        actor_role: row.get(5)?,
                        chat_id: row.get(6)?,
                        event_type: row.get(7)?,
                        resource_id: row.get(8)?,
                        outcome: row.get(9)?,
                        detail: row.get(10)?,
                        created_at_unix: row.get::<_, i64>(11)? as u64,
                    })
                };

                let rows = match task_id {
                    Some(task_id) => statement
                        .query_map(params![task_id, limit, tenant_id], map_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                    None => statement
                        .query_map(params![limit, tenant_id], map_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                };
                Ok(rows)
            })
            .await
            .map_err(StoreError::Database)
    }

    #[cfg(test)]
    async fn task_exists(&self, task_id: &str) -> Result<bool, StoreError> {
        let task_id = task_id.to_owned();
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE tenant_id = ?1 AND task_id = ?2)",
                    params![tenant_id, task_id],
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
        let tenant_id = self.tenant_id.to_string();
        self.connection
            .call(move |connection| {
                connection.execute(
                    "DELETE FROM tasks WHERE tenant_id = ?1 AND closed_at_unix IS NOT NULL AND closed_at_unix <= ?2",
                    params![tenant_id, cutoff],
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
    pub project_id: Option<String>,
    pub workspace_id: String,
    pub branch: String,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub task: StoredTask,
    pub latest_progress: Option<StoredProgress>,
}

#[derive(Clone, Debug)]
pub struct NewProject {
    pub project_id: String,
    pub repository_id: String,
    pub name: String,
    pub goal: String,
    pub created_by_user_id: i64,
    pub actor_role: String,
    pub requested_chat_id: i64,
    pub correlation_id: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct StoredProject {
    pub project_id: String,
    pub repository_id: String,
    pub name: String,
    pub goal: String,
    pub created_by_user_id: i64,
    pub requested_chat_id: i64,
    pub created_at_unix: u64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ProjectWorkItem {
    pub task_id: String,
    pub agent_id: String,
    pub status: String,
    pub title: String,
    pub branch: String,
    pub latest_progress: Option<StoredProgress>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ProjectSnapshot {
    pub project: StoredProject,
    pub work_items: Vec<ProjectWorkItem>,
}

#[derive(Clone, Debug)]
pub struct NewPushRequest {
    pub request_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub branch: String,
    pub head_sha: String,
    pub base_sha: String,
    pub title: String,
    pub body: String,
    pub expires_at_unix: u64,
    pub correlation_id: String,
}

pub struct PushRequestDecision {
    pub request_id: String,
    pub approve: bool,
    pub director_user_id: i64,
    pub director_chat_id: i64,
    pub decision_note: Option<String>,
    pub correlation_id: String,
    pub now_unix: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PushRequestRecord {
    pub request_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub branch: String,
    pub head_sha: String,
    pub base_sha: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub requested_at_unix: u64,
    pub expires_at_unix: u64,
    pub decided_by_user_id: Option<i64>,
    pub decided_chat_id: Option<i64>,
    pub decided_at_unix: Option<u64>,
    pub decision_note: Option<String>,
    pub pull_request_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResourceConstraints {
    pub repository_id: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub check_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NewOrchestratedTask {
    pub task_id: String,
    pub agent_id: String,
    pub title: String,
    pub description: String,
    pub repository_id: String,
    pub project_id: Option<String>,
    pub workspace_id: String,
    pub branch: String,
    pub acceptance_criteria: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub expires_at_unix: u64,
    pub requested_by_user_id: i64,
    pub requested_chat_id: i64,
    pub correlation_id: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct OrchestratedTaskSummary {
    pub task: StoredTask,
    pub requested_by_user_id: Option<i64>,
    pub requested_chat_id: Option<i64>,
    pub allowed_tools: Vec<String>,
    pub expires_at_unix: u64,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
    pub latest_progress: Option<StoredProgress>,
    pub active_grants_count: usize,
    pub pending_requests_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelTaskOutcome {
    Cancelled {
        task_id: String,
        revoked_grants: usize,
        revoked_requests: usize,
    },
    AlreadyTerminal {
        task_id: String,
        status: String,
    },
    NotFound,
}

#[derive(Clone, Debug)]
pub struct NewScopeExtensionRequest {
    pub request_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub requested_tools: Vec<String>,
    pub resource_constraints: ResourceConstraints,
    pub reason: String,
    pub expires_at_unix: u64,
    pub correlation_id: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ScopeExtensionRequestRecord {
    pub request_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub requested_tools: Vec<String>,
    pub resource_constraints: ResourceConstraints,
    pub reason: String,
    pub status: String,
    pub requested_at_unix: u64,
    pub expires_at_unix: u64,
    pub decided_by_user_id: Option<i64>,
    pub decided_chat_id: Option<i64>,
    pub decided_at_unix: Option<u64>,
    pub decision_note: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ScopeGrantRecord {
    pub grant_id: String,
    pub request_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub granted_tools: Vec<String>,
    pub resource_constraints: ResourceConstraints,
    pub granted_by_user_id: i64,
    pub granted_chat_id: i64,
    pub granted_at_unix: u64,
    pub expires_at_unix: u64,
    pub revoked_at_unix: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct NewAuditEvent {
    pub correlation_id: String,
    pub task_id: Option<String>,
    pub agent_id: Option<String>,
    pub actor_user_id: Option<i64>,
    pub actor_role: Option<String>,
    pub chat_id: Option<i64>,
    pub event_type: String,
    pub resource_id: Option<String>,
    pub outcome: String,
    pub detail: Option<String>,
    pub created_at_unix: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AuditEventRecord {
    pub id: i64,
    pub correlation_id: String,
    pub task_id: Option<String>,
    pub agent_id: Option<String>,
    pub actor_user_id: Option<i64>,
    pub actor_role: Option<String>,
    pub chat_id: Option<i64>,
    pub event_type: String,
    pub resource_id: Option<String>,
    pub outcome: String,
    pub detail: Option<String>,
    pub created_at_unix: u64,
}

enum RegisterOutcome {
    Registered,
    CapacityReached,
    OwnedByAnotherTenant,
    Inactive,
}

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    OpenDatabase(rusqlite::Error),
    Database(DatabaseError),
    Serialization(serde_json::Error),
    TaskCapacityReached,
    ProjectCapacityReached,
    DuplicateProjectId,
    ProjectNotFound,
    ProjectRepositoryMismatch,
    DuplicateTaskId,
    TaskNotFound,
    TaskContextMismatch,
    TaskNotActive,
    InvalidProgressStatus,
    InvalidTaskStatus,
    DatabaseLimitExceeded,
    UnsupportedSchemaVersion(i64),
    ScopeRequestNotFound,
    ScopeRequestNotPending(String),
    ScopeRequestExpired,
    InvalidScopeGrant(&'static str),
    ScopeRequestCapacityReached,
    PushRequestNotFound,
    PushRequestNotPending(String),
    PushRequestExpired,
    PushRequestCapacityReached,
    PushRequestAlreadyActive,
    TaskNotReadyForPush,
    InvalidPushRequest,
    InvalidTenantId,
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
            Self::ProjectCapacityReached => {
                formatter.write_str("project storage reached its 100-project tenant limit")
            }
            Self::DuplicateProjectId => formatter.write_str("project ID already exists"),
            Self::ProjectNotFound => formatter.write_str("project was not found for this tenant"),
            Self::ProjectRepositoryMismatch => {
                formatter.write_str("task repository does not match its project repository")
            }
            Self::DuplicateTaskId => formatter.write_str("task ID already exists"),
            Self::TaskNotFound => formatter.write_str("task is not registered for this agent"),
            Self::TaskContextMismatch => {
                formatter.write_str("task context does not match an active task in this tenant")
            }
            Self::TaskNotActive => formatter.write_str("task is no longer active"),
            Self::InvalidProgressStatus => formatter.write_str("invalid progress status"),
            Self::InvalidTaskStatus => formatter.write_str("invalid persisted task status"),
            Self::DatabaseLimitExceeded => {
                formatter.write_str("existing SQLite database exceeds the 128 MiB limit")
            }
            Self::UnsupportedSchemaVersion(version) => {
                write!(formatter, "unsupported SQLite schema version {version}")
            }
            Self::ScopeRequestNotFound => formatter.write_str("scope extension request not found"),
            Self::ScopeRequestNotPending(status) => {
                write!(formatter, "scope extension request is already {status}")
            }
            Self::ScopeRequestExpired => formatter.write_str("scope extension request has expired"),
            Self::InvalidScopeGrant(message) => formatter.write_str(message),
            Self::ScopeRequestCapacityReached => {
                formatter.write_str("scope extension storage reached its 500-request limit")
            }
            Self::PushRequestNotFound => formatter.write_str("push request not found"),
            Self::PushRequestNotPending(status) => {
                write!(formatter, "push request is already {status}")
            }
            Self::PushRequestExpired => formatter.write_str("push request has expired"),
            Self::PushRequestCapacityReached => {
                formatter.write_str("push request storage reached its 500-request limit")
            }
            Self::PushRequestAlreadyActive => {
                formatter.write_str("task already has a pending or approved push request")
            }
            Self::TaskNotReadyForPush => {
                formatter.write_str("task must be ready_for_review before requesting a push")
            }
            Self::InvalidPushRequest => {
                formatter.write_str("push request does not match the bound task")
            }
            Self::InvalidTenantId => formatter.write_str(
                "tenant ID must be 1..=64 characters of letters, digits, '-', '_' or '.'",
            ),
        }
    }
}

fn migrate_v1_to_v2(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    connection.pragma_update(None, "foreign_keys", "OFF")?;
    let migration_result = connection.execute_batch(&format!(
        r#"
            BEGIN IMMEDIATE;

            CREATE TABLE tasks_v2 (
                task_id TEXT PRIMARY KEY NOT NULL,
                agent_id TEXT NOT NULL,
                status TEXT NOT NULL CHECK (status IN (
                    'queued', 'assigned', 'running', 'blocked',
                    'ready_for_review', 'completed', 'cancelled', 'failed'
                )),
                title TEXT NOT NULL,
                description TEXT NOT NULL,
                repository_id TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                branch TEXT NOT NULL,
                acceptance_criteria_json TEXT NOT NULL,
                allowed_tools_json TEXT NOT NULL DEFAULT '["tasks.get","tasks.report_progress"]',
                requested_by_user_id INTEGER,
                requested_chat_id INTEGER,
                expires_at_unix TEXT NOT NULL,
                created_at_unix INTEGER NOT NULL,
                updated_at_unix INTEGER NOT NULL,
                closed_at_unix INTEGER
            );

            INSERT INTO tasks_v2 (
                task_id, agent_id, status, title, description, repository_id,
                workspace_id, branch, acceptance_criteria_json, expires_at_unix,
                created_at_unix, updated_at_unix, closed_at_unix
            )
            SELECT
                task_id, agent_id, status, title, description, repository_id,
                workspace_id, branch, acceptance_criteria_json, expires_at_unix,
                created_at_unix, updated_at_unix, closed_at_unix
            FROM tasks;

            DROP TABLE tasks;
            ALTER TABLE tasks_v2 RENAME TO tasks;

            CREATE TABLE IF NOT EXISTS scope_extension_requests (
                request_id TEXT PRIMARY KEY NOT NULL,
                task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
                agent_id TEXT NOT NULL,
                repository_id TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                requested_tools_json TEXT NOT NULL,
                resource_constraints_json TEXT NOT NULL,
                reason TEXT NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'revoked')),
                requested_at_unix INTEGER NOT NULL CHECK (requested_at_unix >= 0),
                expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
                decided_by_user_id INTEGER,
                decided_chat_id INTEGER,
                decided_at_unix INTEGER,
                decision_note TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_scope_requests_task_status
                ON scope_extension_requests(task_id, status, requested_at_unix DESC);

            CREATE TABLE IF NOT EXISTS scope_grants (
                grant_id TEXT PRIMARY KEY NOT NULL,
                request_id TEXT NOT NULL UNIQUE REFERENCES scope_extension_requests(request_id) ON DELETE CASCADE,
                task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
                agent_id TEXT NOT NULL,
                repository_id TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                granted_tools_json TEXT NOT NULL,
                resource_constraints_json TEXT NOT NULL,
                granted_by_user_id INTEGER NOT NULL,
                granted_chat_id INTEGER NOT NULL,
                granted_at_unix INTEGER NOT NULL CHECK (granted_at_unix >= 0),
                expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
                revoked_at_unix INTEGER
            );

            CREATE INDEX IF NOT EXISTS idx_scope_grants_task_agent
                ON scope_grants(task_id, agent_id, expires_at_unix);

            CREATE TABLE IF NOT EXISTS audit_events (
                id INTEGER PRIMARY KEY,
                correlation_id TEXT NOT NULL,
                task_id TEXT,
                agent_id TEXT,
                actor_user_id INTEGER,
                actor_role TEXT,
                chat_id INTEGER,
                event_type TEXT NOT NULL,
                resource_id TEXT,
                outcome TEXT NOT NULL,
                detail TEXT,
                created_at_unix INTEGER NOT NULL CHECK (created_at_unix >= 0)
            );

            CREATE INDEX IF NOT EXISTS idx_audit_events_task_time
                ON audit_events(task_id, created_at_unix DESC, id DESC);

            PRAGMA user_version = {SCHEMA_V2_VERSION};
            COMMIT;
            "#
    ));
    let fk_restore = connection.pragma_update(None, "foreign_keys", "ON");
    migration_result?;
    fk_restore?;
    Ok(())
}

pub fn validate_tenant_id(tenant_id: &str) -> Result<(), StoreError> {
    let valid = !tenant_id.is_empty()
        && tenant_id.len() <= MAX_TENANT_ID_LENGTH
        && tenant_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(StoreError::InvalidTenantId)
    }
}

/// Adds `tenant_id` to every table. Existing rows belong to the `default` tenant.
fn migrate_v2_to_v3(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let result = connection.execute_batch(&format!(
        r#"
        BEGIN IMMEDIATE;

        ALTER TABLE tasks ADD COLUMN tenant_id TEXT NOT NULL DEFAULT '{DEFAULT_TENANT_ID}';
        ALTER TABLE progress_reports ADD COLUMN tenant_id TEXT NOT NULL DEFAULT '{DEFAULT_TENANT_ID}';
        ALTER TABLE scope_extension_requests ADD COLUMN tenant_id TEXT NOT NULL DEFAULT '{DEFAULT_TENANT_ID}';
        ALTER TABLE scope_grants ADD COLUMN tenant_id TEXT NOT NULL DEFAULT '{DEFAULT_TENANT_ID}';
        ALTER TABLE audit_events ADD COLUMN tenant_id TEXT NOT NULL DEFAULT '{DEFAULT_TENANT_ID}';

        CREATE INDEX IF NOT EXISTS idx_tasks_tenant_status
            ON tasks(tenant_id, status, updated_at_unix DESC);
        CREATE INDEX IF NOT EXISTS idx_progress_reports_tenant_time
            ON progress_reports(tenant_id, reported_at_unix DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_scope_requests_tenant_time
            ON scope_extension_requests(tenant_id, requested_at_unix);
        CREATE INDEX IF NOT EXISTS idx_scope_grants_tenant_task
            ON scope_grants(tenant_id, task_id);
        CREATE INDEX IF NOT EXISTS idx_audit_events_tenant_time
            ON audit_events(tenant_id, created_at_unix DESC, id DESC);

        PRAGMA user_version = {SCHEMA_V3_VERSION};
        COMMIT;
        "#
    ));
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    result
}

fn migrate_v3_to_v4(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let result = connection.execute_batch(&format!(
        "BEGIN IMMEDIATE; ALTER TABLE scope_extension_requests ADD COLUMN director_notified_at_unix INTEGER; PRAGMA user_version = {SCHEMA_V4_VERSION}; COMMIT;"
    ));
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    result
}

fn migrate_v4_to_v5(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let result = connection.execute_batch(&format!(
        r#"
        BEGIN IMMEDIATE;
        CREATE TABLE projects (
            project_id TEXT NOT NULL,
            tenant_id TEXT NOT NULL,
            repository_id TEXT NOT NULL,
            name TEXT NOT NULL,
            goal TEXT NOT NULL,
            created_by_user_id INTEGER NOT NULL,
            requested_chat_id INTEGER NOT NULL,
            created_at_unix INTEGER NOT NULL CHECK (created_at_unix >= 0),
            PRIMARY KEY (tenant_id, project_id)
        );
        CREATE INDEX idx_projects_tenant_created
            ON projects(tenant_id, created_at_unix DESC);
        ALTER TABLE tasks ADD COLUMN project_id TEXT;
        CREATE INDEX idx_tasks_tenant_project
            ON tasks(tenant_id, project_id, created_at_unix DESC);
        PRAGMA user_version = {SCHEMA_V5_VERSION};
        COMMIT;
        "#
    ));
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    result
}

fn migrate_v5_to_v6(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let result = connection.execute_batch(&format!(
        r#"
        BEGIN IMMEDIATE;
        CREATE TABLE push_requests (
            request_id TEXT NOT NULL,
            tenant_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            agent_id TEXT NOT NULL,
            repository_id TEXT NOT NULL,
            branch TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            base_sha TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'revoked', 'completed')),
            requested_at_unix INTEGER NOT NULL CHECK (requested_at_unix >= 0),
            expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
            decided_by_user_id INTEGER,
            decided_chat_id INTEGER,
            decided_at_unix INTEGER,
            decision_note TEXT,
            director_notified_at_unix INTEGER,
            pull_request_url TEXT,
            PRIMARY KEY (tenant_id, request_id)
        );
        CREATE INDEX idx_push_requests_tenant_status
            ON push_requests(tenant_id, status, requested_at_unix DESC);
        CREATE INDEX idx_push_requests_tenant_task
            ON push_requests(tenant_id, task_id, requested_at_unix DESC);
        PRAGMA user_version = {SCHEMA_VERSION};
        COMMIT;
        "#
    ));
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    result
}

fn is_known_task_status(status: &str) -> bool {
    matches!(
        status,
        "queued"
            | "assigned"
            | "running"
            | "blocked"
            | "ready_for_review"
            | "completed"
            | "cancelled"
            | "failed"
    )
}

pub(crate) fn is_active_agent_task_status(status: &str) -> bool {
    matches!(
        status,
        "assigned" | "running" | "blocked" | "ready_for_review"
    )
}

fn query_orchestrator_task(
    connection: &rusqlite::Connection,
    tenant_id: &str,
    task_id: &str,
) -> rusqlite::Result<Option<OrchestratedTaskSummary>> {
    let row = connection
        .query_row(
            r#"
            SELECT task_id, agent_id, status, title, description, repository_id,
                   workspace_id, branch, acceptance_criteria_json, allowed_tools_json,
                   requested_by_user_id, requested_chat_id, expires_at_unix,
                   created_at_unix, updated_at_unix, project_id
            FROM tasks
            WHERE task_id = ?1 AND tenant_id = ?2
            "#,
            params![task_id, tenant_id],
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
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, i64>(14)?,
                    row.get::<_, Option<String>>(15)?,
                ))
            },
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };

    let acceptance_criteria: Vec<String> = serde_json::from_str(&row.8).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let allowed_tools: Vec<String> = serde_json::from_str(&row.9).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let expires_at_unix = row.12.parse::<u64>().unwrap_or(0);
    let latest_progress = query_latest_progress(connection, tenant_id, &row.0, &row.1)?;
    let now_sqlite = i64::try_from(current_unix_time().unwrap_or(0)).unwrap_or(i64::MAX);
    let active_grants_count: i64 = connection.query_row(
        r#"
        SELECT COUNT(*)
        FROM scope_grants
        WHERE tenant_id = ?3 AND task_id = ?1
          AND revoked_at_unix IS NULL AND expires_at_unix > ?2
        "#,
        params![row.0, now_sqlite, tenant_id],
        |count_row| count_row.get(0),
    )?;
    let pending_requests_count: i64 = connection.query_row(
        r#"
        SELECT COUNT(*)
        FROM scope_extension_requests
        WHERE tenant_id = ?2 AND task_id = ?1 AND status = 'pending'
        "#,
        params![row.0, tenant_id],
        |count_row| count_row.get(0),
    )?;

    Ok(Some(OrchestratedTaskSummary {
        task: StoredTask {
            task_id: row.0,
            agent_id: row.1,
            status: row.2,
            title: row.3,
            description: row.4,
            repository_id: row.5,
            project_id: row.15,
            workspace_id: row.6,
            branch: row.7,
            acceptance_criteria,
        },
        requested_by_user_id: row.10,
        requested_chat_id: row.11,
        allowed_tools,
        expires_at_unix,
        created_at_unix: row.13 as u64,
        updated_at_unix: row.14 as u64,
        latest_progress,
        active_grants_count: active_grants_count.max(0) as usize,
        pending_requests_count: pending_requests_count.max(0) as usize,
    }))
}

fn query_push_request(
    connection: &rusqlite::Connection,
    tenant_id: &str,
    request_id: &str,
) -> rusqlite::Result<Option<PushRequestRecord>> {
    connection
        .query_row(
            r#"
            SELECT request_id, task_id, agent_id, repository_id, branch, head_sha,
                   base_sha, title, body, status, requested_at_unix, expires_at_unix,
                   decided_by_user_id, decided_chat_id, decided_at_unix, decision_note,
                   pull_request_url
            FROM push_requests
            WHERE tenant_id = ?1 AND request_id = ?2
            "#,
            params![tenant_id, request_id],
            |row| {
                Ok(PushRequestRecord {
                    request_id: row.get(0)?,
                    task_id: row.get(1)?,
                    agent_id: row.get(2)?,
                    repository_id: row.get(3)?,
                    branch: row.get(4)?,
                    head_sha: row.get(5)?,
                    base_sha: row.get(6)?,
                    title: row.get(7)?,
                    body: row.get(8)?,
                    status: row.get(9)?,
                    requested_at_unix: row.get::<_, i64>(10)?.max(0) as u64,
                    expires_at_unix: row.get::<_, i64>(11)?.max(0) as u64,
                    decided_by_user_id: row.get(12)?,
                    decided_chat_id: row.get(13)?,
                    decided_at_unix: row
                        .get::<_, Option<i64>>(14)?
                        .map(|value| value.max(0) as u64),
                    decision_note: row.get(15)?,
                    pull_request_url: row.get(16)?,
                })
            },
        )
        .optional()
}

fn query_scope_request(
    connection: &rusqlite::Connection,
    tenant_id: &str,
    request_id: &str,
) -> rusqlite::Result<Option<ScopeExtensionRequestRecord>> {
    connection
        .query_row(
            r#"
            SELECT request_id, task_id, agent_id, repository_id, workspace_id,
                   requested_tools_json, resource_constraints_json, reason, status,
                   requested_at_unix, expires_at_unix, decided_by_user_id,
                   decided_chat_id, decided_at_unix, decision_note
            FROM scope_extension_requests
            WHERE request_id = ?1 AND tenant_id = ?2
            "#,
            params![request_id, tenant_id],
            |row| {
                let tools_json: String = row.get(5)?;
                let constraints_json: String = row.get(6)?;
                let requested_tools: Vec<String> =
                    serde_json::from_str(&tools_json).map_err(|err| {
                        rusqlite::Error::FromSqlConversionFailure(
                            5,
                            rusqlite::types::Type::Text,
                            Box::new(err),
                        )
                    })?;
                let resource_constraints: ResourceConstraints =
                    serde_json::from_str(&constraints_json).map_err(|err| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(err),
                        )
                    })?;
                Ok(ScopeExtensionRequestRecord {
                    request_id: row.get(0)?,
                    task_id: row.get(1)?,
                    agent_id: row.get(2)?,
                    repository_id: row.get(3)?,
                    workspace_id: row.get(4)?,
                    requested_tools,
                    resource_constraints,
                    reason: row.get(7)?,
                    status: row.get(8)?,
                    requested_at_unix: row.get::<_, i64>(9)? as u64,
                    expires_at_unix: row.get::<_, i64>(10)? as u64,
                    decided_by_user_id: row.get(11)?,
                    decided_chat_id: row.get(12)?,
                    decided_at_unix: row.get::<_, Option<i64>>(13)?.map(|val| val as u64),
                    decision_note: row.get(14)?,
                })
            },
        )
        .optional()
}

fn insert_audit_event(
    connection: &rusqlite::Connection,
    tenant_id: &str,
    event: &NewAuditEvent,
) -> rusqlite::Result<()> {
    let created_at_sqlite = to_sqlite_timestamp_rusqlite(event.created_at_unix)?;
    connection.execute(
        r#"
        INSERT INTO audit_events (
            correlation_id, task_id, agent_id, actor_user_id, actor_role,
            chat_id, event_type, resource_id, outcome, detail, created_at_unix, tenant_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
        "#,
        params![
            event.correlation_id,
            event.task_id,
            event.agent_id,
            event.actor_user_id,
            event.actor_role,
            event.chat_id,
            event.event_type,
            event.resource_id,
            event.outcome,
            event.detail,
            created_at_sqlite,
            tenant_id
        ],
    )?;
    connection.execute(
        r#"
        DELETE FROM audit_events
        WHERE tenant_id = ?2
          AND id NOT IN (
            SELECT id FROM audit_events
            WHERE tenant_id = ?2
            ORDER BY created_at_unix DESC, id DESC
            LIMIT ?1
        )
        "#,
        params![MAX_AUDIT_EVENTS, tenant_id],
    )?;
    Ok(())
}

fn to_sqlite_timestamp_rusqlite(timestamp: u64) -> rusqlite::Result<i64> {
    i64::try_from(timestamp).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn query_latest_progress(
    connection: &rusqlite::Connection,
    tenant_id: &str,
    task_id: &str,
    agent_id: &str,
) -> rusqlite::Result<Option<StoredProgress>> {
    connection
        .query_row(
            r#"
            SELECT task_id, agent_id, status, message, blocker, reported_at_unix
            FROM progress_reports
            WHERE tenant_id = ?1 AND task_id = ?2 AND agent_id = ?3
            ORDER BY reported_at_unix DESC, id DESC
            LIMIT 1
            "#,
            params![tenant_id, task_id, agent_id],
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

pub fn database_path_from(value: Option<OsString>) -> Result<PathBuf, io::Error> {
    match value {
        Some(path) if path.is_empty() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PRESENTOR_MCP_DATABASE_PATH must not be empty",
        )),
        Some(path) => Ok(PathBuf::from(path)),
        None => Ok(PathBuf::from("data").join("task-state.sqlite3")),
    }
}

fn current_unix_time() -> Result<u64, io::Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| io::Error::other(format!("system clock is before Unix epoch: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_context(task_id: &str, status: TaskStatus) -> TaskContext {
        TaskContext {
            schema_version: 1,
            tenant_id: "default".to_owned(),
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
            scope_request_ttl_seconds: 3_600,
            workspace_root: None,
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

        let tenant_id = store.tenant_id().to_owned();
        let report_count = store
            .connection
            .call(move |connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM progress_reports WHERE tenant_id = ?1",
                    [tenant_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .expect("count progress reports");

        assert_eq!(report_count, MAX_PROGRESS_REPORTS);
    }

    #[tokio::test]
    async fn migrates_v1_database_preserving_tasks_and_progress() {
        let path = temporary_database_path();
        {
            let connection = Connection::open(&path).await.expect("open v1 db");
            connection
                .call(|conn| {
                    conn.execute_batch(
                        r#"
                        PRAGMA foreign_keys = ON;
                        BEGIN IMMEDIATE;
                        CREATE TABLE tasks (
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
                        CREATE TABLE progress_reports (
                            id INTEGER PRIMARY KEY,
                            task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
                            agent_id TEXT NOT NULL,
                            status TEXT NOT NULL CHECK (status IN ('running', 'blocked', 'ready_for_review')),
                            message TEXT NOT NULL,
                            blocker TEXT,
                            reported_at_unix INTEGER NOT NULL CHECK (reported_at_unix >= 0)
                        );
                        INSERT INTO tasks VALUES (
                            'task-v1', 'agent-v1', 'running', 'Legacy task', 'Desc',
                            'repo-1', 'ws-1', 'agent/task-v1', '[]', '9999999999', 100, 100, NULL
                        );
                        INSERT INTO progress_reports VALUES (
                            1, 'task-v1', 'agent-v1', 'running', 'Working', NULL, 105
                        );
                        PRAGMA user_version = 1;
                        COMMIT;
                        "#,
                    )
                })
                .await
                .expect("seed v1 schema");
        }

        let store = TaskStore::open(&path).await.expect("migrate v1 to v2");
        let snapshot = store
            .task_snapshot("task-v1", "agent-v1")
            .await
            .expect("query migrated task")
            .expect("task survived migration");
        assert_eq!(snapshot.task.title, "Legacy task");
        assert_eq!(
            snapshot.latest_progress.expect("progress survived").message,
            "Working"
        );
        drop(store);
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn scope_extension_approval_subset_and_cancellation_revocation() {
        let store = TaskStore::open_in_memory().await.expect("open db");
        store
            .create_orchestrated_task(
                NewOrchestratedTask {
                    task_id: "task-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    title: "Fix auth".to_owned(),
                    description: "Fix token expiry".to_owned(),
                    repository_id: "company/app".to_owned(),
                    project_id: None,
                    workspace_id: "ws-task-1".to_owned(),
                    branch: "agent/task-1".to_owned(),
                    acceptance_criteria: vec![],
                    allowed_tools: vec!["tasks.get".to_owned()],
                    expires_at_unix: 10_000,
                    requested_by_user_id: 101,
                    requested_chat_id: -1001,
                    correlation_id: "corr-1".to_owned(),
                },
                1_000,
            )
            .await
            .expect("create orchestrated task");

        store
            .create_scope_extension_request(
                NewScopeExtensionRequest {
                    request_id: "req-1".to_owned(),
                    task_id: "task-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    repository_id: "company/app".to_owned(),
                    workspace_id: "ws-task-1".to_owned(),
                    requested_tools: vec![
                        "repositories.read_file".to_owned(),
                        "checks.run".to_owned(),
                    ],
                    resource_constraints: ResourceConstraints {
                        repository_id: "company/app".to_owned(),
                        paths: vec!["src/auth.rs".to_owned()],
                        check_ids: vec!["unit-tests".to_owned()],
                    },
                    reason: "Need to inspect auth and run unit tests.".to_owned(),
                    expires_at_unix: 2_000,
                    correlation_id: "corr-2".to_owned(),
                },
                1_100,
            )
            .await
            .expect("create scope request");

        let bad_subset = store
            .approve_scope_extension(
                "req-1",
                "grant-bad",
                Some(vec!["checks.get_result".to_owned()]),
                999,
                -1001,
                3_600,
                "corr-3",
                1_200,
            )
            .await;
        assert!(matches!(bad_subset, Err(StoreError::InvalidScopeGrant(_))));

        let grant = store
            .approve_scope_extension(
                "req-1",
                "grant-1",
                Some(vec!["repositories.read_file".to_owned()]),
                999,
                -1001,
                3_600,
                "corr-4",
                1_200,
            )
            .await
            .expect("approve subset");
        assert_eq!(grant.granted_tools, vec!["repositories.read_file"]);
        assert_eq!(grant.expires_at_unix, 4_800);

        let active = store
            .active_granted_tools("task-1", "agent-1", 1_500)
            .await
            .expect("list active grants");
        assert_eq!(active, vec!["repositories.read_file"]);

        let expired = store
            .active_granted_tools("task-1", "agent-1", 4_800)
            .await
            .expect("list expired grants");
        assert!(expired.is_empty());

        let outcome = store
            .cancel_task("task-1", 101, "requester", -1001, "corr-5", 1_600)
            .await
            .expect("cancel task");
        assert!(matches!(
            outcome,
            CancelTaskOutcome::Cancelled {
                revoked_grants: 1,
                ..
            }
        ));

        let active_after_cancel = store
            .active_granted_tools("task-1", "agent-1", 1_601)
            .await
            .expect("grants revoked after cancel");
        assert!(active_after_cancel.is_empty());
    }

    const NOW: u64 = 1_800_000_000;

    fn orchestrated_task(task_id: &str) -> NewOrchestratedTask {
        NewOrchestratedTask {
            task_id: task_id.to_owned(),
            agent_id: format!("agent-{task_id}"),
            title: "Tenant task".to_owned(),
            description: "Task used by tenant isolation tests.".to_owned(),
            repository_id: "repo-1".to_owned(),
            project_id: None,
            workspace_id: format!("ws-{task_id}"),
            branch: format!("agent/{task_id}"),
            acceptance_criteria: vec!["Stays inside its tenant.".to_owned()],
            allowed_tools: vec!["tasks.get".to_owned(), "tasks.report_progress".to_owned()],
            expires_at_unix: NOW + 3_600,
            requested_by_user_id: 7,
            requested_chat_id: -100,
            correlation_id: format!("corr-{task_id}"),
        }
    }

    fn scope_request(task_id: &str, request_id: &str) -> NewScopeExtensionRequest {
        NewScopeExtensionRequest {
            request_id: request_id.to_owned(),
            task_id: task_id.to_owned(),
            agent_id: format!("agent-{task_id}"),
            repository_id: "repo-1".to_owned(),
            workspace_id: format!("ws-{task_id}"),
            requested_tools: vec!["repositories.read_file".to_owned()],
            resource_constraints: ResourceConstraints {
                repository_id: "repo-1".to_owned(),
                paths: vec!["src/lib.rs".to_owned()],
                check_ids: Vec::new(),
            },
            reason: "Needs one related file.".to_owned(),
            expires_at_unix: NOW + 600,
            correlation_id: format!("corr-{request_id}"),
        }
    }

    async fn two_tenants() -> (TaskStore, TaskStore) {
        let root = TaskStore::open_in_memory().await.expect("open database");
        let acme = root.for_tenant("acme").expect("valid tenant");
        let globex = root.for_tenant("globex").expect("valid tenant");
        (acme, globex)
    }

    #[test]
    fn tenant_ids_are_validated() {
        assert!(validate_tenant_id("acme").is_ok());
        assert!(validate_tenant_id("team-1_eu.west").is_ok());
        assert!(validate_tenant_id("").is_err());
        assert!(validate_tenant_id("has space").is_err());
        assert!(validate_tenant_id("a/b").is_err());
        assert!(validate_tenant_id(&"x".repeat(65)).is_err());
    }

    #[tokio::test]
    async fn tenant_cannot_read_or_cancel_another_tenants_task() {
        let (acme, globex) = two_tenants().await;
        acme.create_orchestrated_task(orchestrated_task("task-a"), NOW)
            .await
            .expect("create acme task");

        assert!(
            globex
                .get_task_for_orchestrator("task-a")
                .await
                .expect("read")
                .is_none()
        );
        assert!(
            globex
                .list_tasks_for_orchestrator(10)
                .await
                .expect("list")
                .is_empty()
        );
        assert!(
            globex
                .task_snapshot("task-a", "agent-task-a")
                .await
                .expect("snapshot")
                .is_none()
        );
        let cancel = globex
            .cancel_task("task-a", 9, "requester", -200, "corr-x", NOW)
            .await
            .expect("cancel call");
        assert!(matches!(cancel, CancelTaskOutcome::NotFound));
        assert!(matches!(
            globex
                .record_progress("task-a", "agent-task-a", "running", "hijack", None)
                .await,
            Err(StoreError::TaskNotFound)
        ));

        let summary = acme
            .get_task_for_orchestrator("task-a")
            .await
            .expect("read")
            .expect("owner still sees the task");
        assert_eq!(summary.task.status, "assigned");
        assert_eq!(acme.list_tasks_for_orchestrator(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn register_task_cannot_take_over_another_tenants_task_id() {
        let (acme, globex) = two_tenants().await;
        let context = task_context("task-shared", TaskStatus::Running);
        acme.register_task(&context).await.expect("acme registers");

        let mut hostile = task_context("task-shared", TaskStatus::Running);
        hostile.title = "Overwritten".to_owned();
        let result = globex.register_task(&hostile).await;
        assert!(matches!(result, Err(StoreError::DuplicateTaskId)));

        let snapshot = acme
            .task_snapshot("task-shared", "agent-task-shared")
            .await
            .expect("snapshot")
            .expect("task survives");
        assert_eq!(snapshot.task.title, "Persist task progress");
    }

    #[tokio::test]
    async fn task_quota_is_counted_per_tenant() {
        let (acme, globex) = two_tenants().await;
        for index in 0..MAX_TASKS {
            acme.create_orchestrated_task(orchestrated_task(&format!("task-a-{index}")), NOW)
                .await
                .expect("acme task within quota");
        }
        let over = acme
            .create_orchestrated_task(orchestrated_task("task-a-over"), NOW)
            .await;
        assert!(matches!(over, Err(StoreError::TaskCapacityReached)));

        globex
            .create_orchestrated_task(orchestrated_task("task-g-0"), NOW)
            .await
            .expect("another tenant is unaffected by acme's quota");
    }

    #[tokio::test]
    async fn scope_requests_grants_and_audit_are_tenant_scoped() {
        let (acme, globex) = two_tenants().await;
        acme.create_orchestrated_task(orchestrated_task("task-a"), NOW)
            .await
            .expect("create acme task");
        acme.create_scope_extension_request(scope_request("task-a", "req-a"), NOW)
            .await
            .expect("acme request");

        // Another tenant can neither see, approve, nor reject the request, and cannot file one
        // against a task it does not own.
        assert!(
            globex
                .get_scope_extension_request("req-a")
                .await
                .expect("read")
                .is_none()
        );
        let approve = globex
            .approve_scope_extension("req-a", "grant-x", None, 1, -200, 600, "corr-1", NOW)
            .await;
        assert!(matches!(approve, Err(StoreError::ScopeRequestNotFound)));
        let reject = globex
            .reject_scope_extension("req-a", None, 1, -200, "corr-2", NOW)
            .await;
        assert!(matches!(reject, Err(StoreError::ScopeRequestNotFound)));
        let foreign = globex
            .create_scope_extension_request(scope_request("task-a", "req-g"), NOW)
            .await;
        assert!(matches!(foreign, Err(StoreError::TaskNotFound)));

        acme.approve_scope_extension("req-a", "grant-a", None, 1, -100, 600, "corr-3", NOW)
            .await
            .expect("owner approves");

        assert!(
            globex
                .active_granted_tools("task-a", "agent-task-a", NOW)
                .await
                .expect("grants")
                .is_empty()
        );
        assert_eq!(
            acme.active_granted_tools("task-a", "agent-task-a", NOW)
                .await
                .expect("grants"),
            vec!["repositories.read_file".to_owned()]
        );

        assert!(
            globex
                .recent_audit_events(None, 50)
                .await
                .expect("audit")
                .is_empty()
        );
        assert!(!acme.recent_audit_events(None, 50).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn schema_v2_database_migrates_to_the_default_tenant() {
        let path = temporary_database_path();
        let connection = Connection::open(&path).await.expect("open raw database");
        connection
            .call(|connection| {
                connection.execute_batch(&format!(
                    "{SCHEMA_V2}
                     INSERT INTO tasks (
                        task_id, agent_id, status, title, description, repository_id,
                        workspace_id, branch, acceptance_criteria_json, expires_at_unix,
                        created_at_unix, updated_at_unix
                     ) VALUES (
                        'task-old', 'agent-old', 'running', 'Old', 'Pre-tenant row', 'repo-1',
                        'ws-old', 'agent/task-old', '[]', '4102444800', 1, 1
                     );
                     PRAGMA user_version = 2;"
                ))
            })
            .await
            .expect("create v2 database");
        drop(connection);

        let store = TaskStore::open(&path).await.expect("migrate on open");
        assert_eq!(store.tenant_id(), DEFAULT_TENANT_ID);
        assert!(
            store
                .task_snapshot("task-old", "agent-old")
                .await
                .expect("snapshot")
                .is_some(),
            "pre-existing rows belong to the default tenant"
        );
        let other = store.for_tenant("acme").expect("valid tenant");
        assert!(
            other
                .task_snapshot("task-old", "agent-old")
                .await
                .expect("snapshot")
                .is_none()
        );
        drop(other);
        drop(store);
        let _ = fs::remove_file(path);
    }
}

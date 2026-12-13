use std::{sync::Arc, time::SystemTime};

use rmcp::{
    ServerHandler, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_handler,
    tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::context::{TaskContext, ValidatedTaskContext};
use crate::storage::{StoreError, TaskSnapshot, TaskStore, is_active_agent_task_status};

const TASK_GET_TOOL: &str = "tasks.get";
const TASK_PROGRESS_TOOL: &str = "tasks.report_progress";
const MAX_PROGRESS_MESSAGE_LENGTH: usize = 2_000;
const MAX_BLOCKER_LENGTH: usize = 1_000;

#[derive(Clone)]
pub struct TaskServer {
    context: Arc<TaskContext>,
    store: TaskStore,
}

#[tool_router]
impl TaskServer {
    pub async fn new(context: ValidatedTaskContext, store: TaskStore) -> Result<Self, StoreError> {
        let context = context.into_inner();
        store.register_task(&context).await?;
        Ok(Self {
            context: Arc::new(context),
            store,
        })
    }

    #[tool(
        name = "tasks.get",
        description = "Read the task and repository scope bound to this MCP session."
    )]
    async fn get_task(&self) -> CallToolResult {
        let snapshot = match self.authorize_tool(TASK_GET_TOOL).await {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        let task = snapshot.task;
        let latest_progress = snapshot.latest_progress;
        CallToolResult::structured(json!({
            "task_id": task.task_id,
            "title": task.title,
            "description": task.description,
            "status": task.status,
            "repository_id": task.repository_id,
            "workspace_id": task.workspace_id,
            "branch": task.branch,
            "acceptance_criteria": task.acceptance_criteria,
            "latest_progress": latest_progress,
        }))
    }

    #[tool(
        name = "tasks.report_progress",
        description = "Validate and report progress for the task bound to this MCP session."
    )]
    async fn report_progress(
        &self,
        Parameters(input): Parameters<ProgressInput>,
    ) -> CallToolResult {
        if let Err(error) = self.authorize_tool(TASK_PROGRESS_TOOL).await {
            return error;
        }
        if let Err(message) = input.validate() {
            return tool_error("INVALID_ARGUMENT", message);
        }

        let receipt = match self
            .store
            .record_progress(
                &self.context.task_id,
                &self.context.agent_id,
                input.status.as_db_str(),
                &input.message,
                input.blocker.as_deref(),
            )
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                eprintln!("Could not persist task progress: {error}");
                return tool_error("STORAGE_ERROR", "Could not persist task progress.");
            }
        };

        CallToolResult::structured(json!({
            "accepted": true,
            "task_id": receipt.task_id,
            "agent_id": receipt.agent_id,
            "status": receipt.status,
            "message": receipt.message,
            "blocker": receipt.blocker,
            "durability": receipt.durability,
            "reported_at_unix": receipt.reported_at_unix,
        }))
    }
}

#[tool_handler(
    name = "presentor-mcp-boxchat",
    version = "0.1.0",
    instructions = "Task-scoped tools for the Presentor MCP BoxChat system."
)]
impl ServerHandler for TaskServer {}

impl TaskServer {
    async fn authorize_tool(&self, tool_name: &str) -> Result<TaskSnapshot, CallToolResult> {
        let now_unix = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
            .ok_or_else(|| tool_error("INTERNAL_ERROR", "System clock could not be validated."))?;

        if self.context.expires_at_unix <= now_unix {
            return Err(tool_error(
                "SESSION_EXPIRED",
                "The task-scoped MCP session has expired.",
            ));
        }

        let snapshot = match self
            .store
            .task_snapshot(&self.context.task_id, &self.context.agent_id)
            .await
        {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Err(tool_error(
                    "STORAGE_ERROR",
                    "The bound task is not in persistent storage.",
                ));
            }
            Err(error) => {
                eprintln!("Could not read persistent task state: {error}");
                return Err(tool_error(
                    "STORAGE_ERROR",
                    "Could not read persistent task state.",
                ));
            }
        };

        if !is_active_agent_task_status(&snapshot.task.status) {
            return Err(tool_error(
                "NOT_AUTHORIZED",
                "The bound task is no longer active.",
            ));
        }

        if self.context.allows_tool(tool_name) {
            return Ok(snapshot);
        }

        let granted_tools = self
            .store
            .active_granted_tools(&self.context.task_id, &self.context.agent_id, now_unix)
            .await
            .map_err(|error| {
                eprintln!("Could not verify active scope grants: {error}");
                tool_error("STORAGE_ERROR", "Could not verify active scope grants.")
            })?;

        if granted_tools.iter().any(|granted| granted == tool_name) {
            return Ok(snapshot);
        }

        Err(tool_error(
            "NOT_AUTHORIZED",
            "This tool is not allowed for the current task session.",
        ))
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgressStatus {
    Running,
    Blocked,
    ReadyForReview,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgressInput {
    /// Current state of work on the assigned task.
    pub status: ProgressStatus,
    /// Concise update, limited to 2,000 characters.
    pub message: String,
    /// Required when status is `blocked`.
    pub blocker: Option<String>,
}

impl ProgressInput {
    fn validate(&self) -> Result<(), &'static str> {
        if self.message.trim().is_empty() {
            return Err("message must not be empty");
        }
        if self.message.chars().count() > MAX_PROGRESS_MESSAGE_LENGTH {
            return Err("message exceeds 2,000 characters");
        }

        if let Some(blocker) = &self.blocker {
            if blocker.trim().is_empty() {
                return Err("blocker must not be empty when provided");
            }
            if blocker.chars().count() > MAX_BLOCKER_LENGTH {
                return Err("blocker exceeds 1,000 characters");
            }
        }

        if self.status == ProgressStatus::Blocked && self.blocker.is_none() {
            return Err("blocker is required when status is blocked");
        }

        Ok(())
    }
}

impl ProgressStatus {
    fn as_db_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::ReadyForReview => "ready_for_review",
        }
    }
}

fn tool_error(error_code: &str, message: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "error_code": error_code,
        "message": message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_context(allowed_tools: &[&str], expires_at_unix: u64) -> TaskContext {
        TaskContext {
            schema_version: 1,
            task_id: "task-123".to_owned(),
            agent_id: "agent-456".to_owned(),
            status: crate::context::TaskStatus::Running,
            title: "Implement task reporting".to_owned(),
            description: "Report progress for the assigned task.".to_owned(),
            repository_id: "repo-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            branch: "agent/task-123".to_owned(),
            acceptance_criteria: vec!["Progress is validated".to_owned()],
            allowed_tools: allowed_tools
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            expires_at_unix,
        }
    }

    fn valid_progress() -> ProgressInput {
        ProgressInput {
            status: ProgressStatus::Running,
            message: "Focused tests are running.".to_owned(),
            blocker: None,
        }
    }

    #[test]
    fn requires_a_blocker_reason_for_blocked_status() {
        let input = ProgressInput {
            status: ProgressStatus::Blocked,
            message: "Waiting for a decision.".to_owned(),
            blocker: None,
        };

        assert_eq!(
            input.validate(),
            Err("blocker is required when status is blocked")
        );
    }

    #[test]
    fn rejects_blank_progress_messages() {
        let input = ProgressInput {
            message: "  ".to_owned(),
            ..valid_progress()
        };

        assert_eq!(input.validate(), Err("message must not be empty"));
    }

    #[test]
    fn rejects_oversized_progress_messages() {
        let input = ProgressInput {
            message: "a".repeat(MAX_PROGRESS_MESSAGE_LENGTH + 1),
            ..valid_progress()
        };

        assert_eq!(input.validate(), Err("message exceeds 2,000 characters"));
    }

    #[test]
    fn accepts_valid_blocked_progress() {
        let input = ProgressInput {
            status: ProgressStatus::Blocked,
            message: "Need the API contract confirmed.".to_owned(),
            blocker: Some("Waiting for director decision.".to_owned()),
        };

        assert_eq!(input.validate(), Ok(()));
    }

    #[tokio::test]
    async fn denies_progress_when_the_tool_is_not_granted() {
        let context = task_context(&[TASK_GET_TOOL], u64::MAX)
            .validate_at(0)
            .expect("context is valid");
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = TaskServer::new(context, store)
            .await
            .expect("task is registered");

        let result = server.report_progress(Parameters(valid_progress())).await;

        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result
                .structured_content
                .and_then(|content| content.get("error_code").cloned())
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref(),
            Some("NOT_AUTHORIZED")
        );
    }

    #[tokio::test]
    async fn task_reads_return_progress_persisted_by_the_report_tool() {
        let context = task_context(&[TASK_GET_TOOL, TASK_PROGRESS_TOOL], u64::MAX)
            .validate_at(0)
            .expect("context is valid");
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = TaskServer::new(context, store)
            .await
            .expect("task is registered");
        let progress = ProgressInput {
            status: ProgressStatus::Blocked,
            message: "Waiting for a director decision.".to_owned(),
            blocker: Some("Approval is required.".to_owned()),
        };

        let report_result = server.report_progress(Parameters(progress)).await;
        assert_ne!(report_result.is_error, Some(true));

        let task_result = server.get_task().await;
        let task = task_result
            .structured_content
            .expect("task result has structured content");
        assert_eq!(task["status"], "blocked");
        assert_eq!(task["latest_progress"]["status"], "blocked");
        assert_eq!(
            task["latest_progress"]["message"],
            "Waiting for a director decision."
        );
        assert_eq!(task["latest_progress"]["durability"], "sqlite");
    }

    #[tokio::test]
    async fn denies_task_reads_for_an_expired_session() {
        let context = task_context(&[TASK_GET_TOOL], 1)
            .validate_at(0)
            .expect("context is valid at the supplied time");
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = TaskServer::new(context, store)
            .await
            .expect("task is registered");

        let result = server.get_task().await;

        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result
                .structured_content
                .and_then(|content| content.get("error_code").cloned())
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref(),
            Some("SESSION_EXPIRED")
        );
    }

    #[tokio::test]
    async fn honors_approved_scope_grant_and_revokes_on_cancel() {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs();
        let context = task_context(&[TASK_GET_TOOL], now + 3_600)
            .validate_at(now)
            .expect("context is valid");
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = TaskServer::new(context, store.clone())
            .await
            .expect("task is registered");

        let denied = server.report_progress(Parameters(valid_progress())).await;
        assert_eq!(denied.is_error, Some(true));

        store
            .create_scope_extension_request(
                crate::storage::NewScopeExtensionRequest {
                    request_id: "req-srv-1".to_owned(),
                    task_id: "task-123".to_owned(),
                    agent_id: "agent-456".to_owned(),
                    repository_id: "repo-1".to_owned(),
                    workspace_id: "workspace-1".to_owned(),
                    requested_tools: vec![TASK_PROGRESS_TOOL.to_owned()],
                    resource_constraints: crate::storage::ResourceConstraints {
                        repository_id: "repo-1".to_owned(),
                        paths: vec![],
                        check_ids: vec![],
                    },
                    reason: "Allow reporting progress.".to_owned(),
                    expires_at_unix: now + 600,
                    correlation_id: "corr-srv-1".to_owned(),
                },
                now,
            )
            .await
            .expect("create request");

        store
            .approve_scope_extension(
                "req-srv-1",
                "grant-srv-1",
                None,
                999,
                -1001,
                600,
                "corr-srv-2",
                now,
            )
            .await
            .expect("approve request");

        let allowed = server.report_progress(Parameters(valid_progress())).await;
        assert_ne!(allowed.is_error, Some(true));

        store
            .cancel_task("task-123", 100, "requester", -1001, "corr-srv-3", now)
            .await
            .expect("cancel task");

        let denied_after_cancel = server.get_task().await;
        assert_eq!(denied_after_cancel.is_error, Some(true));
        assert_eq!(
            denied_after_cancel
                .structured_content
                .and_then(|content| content.get("error_code").cloned())
                .and_then(|value| value.as_str().map(str::to_owned))
                .as_deref(),
            Some("NOT_AUTHORIZED")
        );
    }
}

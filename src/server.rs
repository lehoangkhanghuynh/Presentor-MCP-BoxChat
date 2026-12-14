use std::{
    fs::File,
    io::Read,
    path::{Component, Path},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};
use tokio::process::Command;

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
const SCOPE_REQUEST_TOOL: &str = "permissions.request_scope_extension";
const MAX_SCOPE_REASON_LENGTH: usize = 1_000;
const REPOSITORY_READ_TOOL: &str = "repositories.read_file";
const PUSH_REQUEST_TOOL: &str = "repositories.request_push";
const MAX_REPOSITORY_FILE_BYTES: usize = 64 * 1024;
const SUPPORTED_SCOPE_TOOLS: &[&str] = &[
    "tasks.get",
    "tasks.report_progress",
    "repositories.read_file",
    "repositories.list_changes",
    "checks.run",
    "checks.get_result",
];

#[derive(Clone)]
pub struct TaskServer {
    context: Arc<TaskContext>,
    store: TaskStore,
    request_sequence: Arc<AtomicU64>,
}

#[tool_router]
impl TaskServer {
    pub async fn new(context: ValidatedTaskContext, store: TaskStore) -> Result<Self, StoreError> {
        let context = context.into_inner();
        let store = store.for_tenant(&context.tenant_id)?;
        store.verify_task_context(&context).await?;
        Ok(Self {
            context: Arc::new(context),
            store,
            request_sequence: Arc::new(AtomicU64::new(1)),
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
        name = "repositories.read_file",
        description = "Read a bounded UTF-8 file from the current task's isolated repository workspace."
    )]
    async fn read_repository_file(
        &self,
        Parameters(input): Parameters<ReadFileInput>,
    ) -> CallToolResult {
        let snapshot = match self.authorize_tool(REPOSITORY_READ_TOOL).await {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        if let Err(message) = validate_repository_path(&input.path) {
            return tool_error("INVALID_ARGUMENT", message);
        }
        if !self.context.allows_tool(REPOSITORY_READ_TOOL) {
            let now = match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                Ok(duration) => duration.as_secs(),
                Err(_) => {
                    return tool_error("INTERNAL_ERROR", "System clock could not be validated.");
                }
            };
            match self
                .store
                .active_grant_allows_path(
                    &self.context.task_id,
                    &self.context.agent_id,
                    &input.path,
                    now,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return tool_error(
                        "NOT_AUTHORIZED",
                        "The requested path is outside the approved file scope.",
                    );
                }
                Err(error) => {
                    eprintln!("Could not verify file scope grant: {error}");
                    return tool_error(
                        "STORAGE_ERROR",
                        "Could not verify the approved file scope.",
                    );
                }
            }
        }
        let Some(workspace_root) = self.context.workspace_root.as_deref() else {
            return tool_error(
                "WORKSPACE_UNAVAILABLE",
                "No isolated task workspace is configured.",
            );
        };
        let root = match std::fs::canonicalize(workspace_root) {
            Ok(root) => root,
            Err(_) => {
                return tool_error(
                    "WORKSPACE_UNAVAILABLE",
                    "The task workspace is unavailable.",
                );
            }
        };
        let target = match std::fs::canonicalize(root.join(&input.path)) {
            Ok(target) if target.starts_with(&root) => target,
            Ok(_) => {
                return tool_error(
                    "PATH_OUTSIDE_WORKSPACE",
                    "The requested file resolves outside the task workspace.",
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return tool_error(
                    "RESOURCE_NOT_FOUND",
                    "The requested file does not exist in the task workspace.",
                );
            }
            Err(_) => {
                return tool_error(
                    "RESOURCE_UNAVAILABLE",
                    "The requested file could not be opened.",
                );
            }
        };
        let metadata = match std::fs::metadata(&target) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                return tool_error(
                    "INVALID_RESOURCE",
                    "The requested path is not a regular file.",
                );
            }
            Err(_) => {
                return tool_error(
                    "RESOURCE_UNAVAILABLE",
                    "The requested file could not be inspected.",
                );
            }
        };
        if metadata.len() > MAX_REPOSITORY_FILE_BYTES as u64 {
            return tool_error("RESOURCE_TOO_LARGE", "Files are limited to 65,536 bytes.");
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        if File::open(&target)
            .and_then(|file| {
                file.take((MAX_REPOSITORY_FILE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
            })
            .is_err()
        {
            return tool_error(
                "RESOURCE_UNAVAILABLE",
                "The requested file could not be read.",
            );
        }
        if bytes.len() > MAX_REPOSITORY_FILE_BYTES {
            return tool_error("RESOURCE_TOO_LARGE", "Files are limited to 65,536 bytes.");
        }
        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(_) => return tool_error("INVALID_ENCODING", "Only UTF-8 text files can be read."),
        };
        let bytes_read = content.len();
        CallToolResult::structured(json!({
            "path": input.path,
            "content": content,
            "bytes_read": bytes_read,
            "repository_id": snapshot.task.repository_id,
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

    #[tool(
        name = "permissions.request_scope_extension",
        description = "Request additional named tools for this task. Access remains denied until the configured director approves."
    )]
    async fn request_scope_extension(
        &self,
        Parameters(input): Parameters<ScopeExtensionInput>,
    ) -> CallToolResult {
        let snapshot = match self.authorize_tool(SCOPE_REQUEST_TOOL).await {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        if let Err(message) = input.validate(&self.context.repository_id) {
            return tool_error("INVALID_ARGUMENT", message);
        }
        let now_unix = match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_secs(),
            Err(_) => return tool_error("INTERNAL_ERROR", "System clock could not be validated."),
        };
        let request_id = scope_request_id(
            now_unix,
            self.request_sequence.fetch_add(1, Ordering::Relaxed),
        );
        let request = crate::storage::NewScopeExtensionRequest {
            request_id: request_id.clone(),
            task_id: self.context.task_id.clone(),
            agent_id: self.context.agent_id.clone(),
            repository_id: snapshot.task.repository_id,
            workspace_id: snapshot.task.workspace_id,
            requested_tools: input.requested_tools,
            resource_constraints: crate::storage::ResourceConstraints {
                repository_id: input.resource_constraints.repository_id,
                paths: input.resource_constraints.paths,
                check_ids: input.resource_constraints.check_ids,
            },
            reason: input.reason,
            expires_at_unix: now_unix.saturating_add(self.context.scope_request_ttl_seconds),
            correlation_id: format!("corr-{request_id}"),
        };
        match self
            .store
            .create_scope_extension_request(request, now_unix)
            .await
        {
            Ok(record) => CallToolResult::structured(json!({
                "request_id": record.request_id,
                "status": record.status,
                "expires_at_unix": record.expires_at_unix,
                "message": "Request is pending director approval; no additional access has been granted."
            })),
            Err(error) => {
                eprintln!("Could not persist scope extension request: {error}");
                tool_error(
                    "STORAGE_ERROR",
                    "Could not persist the scope extension request.",
                )
            }
        }
    }

    #[tool(
        name = "repositories.request_push",
        description = "Request director approval to push the clean, committed task branch and open a draft pull request. This tool never pushes code itself."
    )]
    async fn request_push(
        &self,
        Parameters(input): Parameters<PushRequestInput>,
    ) -> CallToolResult {
        let snapshot = match self.authorize_tool(PUSH_REQUEST_TOOL).await {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        if snapshot.task.status != "ready_for_review" {
            return tool_error(
                "TASK_NOT_READY",
                "Report ready_for_review before requesting a push.",
            );
        }
        if let Err(message) = input.validate() {
            return tool_error("INVALID_ARGUMENT", message);
        }
        let Some(workspace_root) = self.context.workspace_root.as_deref() else {
            return tool_error("WORKSPACE_UNAVAILABLE", "No task worktree is configured.");
        };
        let workspace_root = match std::fs::canonicalize(workspace_root) {
            Ok(path) if path.is_dir() => path,
            _ => return tool_error("WORKSPACE_UNAVAILABLE", "The task worktree is unavailable."),
        };
        let branch = match git_workspace_value(&workspace_root, &["branch", "--show-current"]).await
        {
            Ok(value) => value,
            Err(_) => {
                return tool_error("WORKSPACE_UNAVAILABLE", "Could not verify the task branch.");
            }
        };
        if branch != self.context.branch {
            return tool_error(
                "BRANCH_MISMATCH",
                "The worktree is not on the task's assigned branch.",
            );
        }
        let status = match git_workspace_value(
            &workspace_root,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .await
        {
            Ok(value) => value,
            Err(_) => {
                return tool_error(
                    "WORKSPACE_UNAVAILABLE",
                    "Could not inspect the task worktree.",
                );
            }
        };
        if !status.is_empty() {
            return tool_error(
                "WORKTREE_NOT_CLEAN",
                "Commit all intended changes and remove or ignore unintended files before requesting a push.",
            );
        }
        let head_sha = match git_workspace_value(&workspace_root, &["rev-parse", "HEAD"]).await {
            Ok(value) => value,
            Err(_) => {
                return tool_error("COMMIT_UNAVAILABLE", "Could not identify the task commit.");
            }
        };
        let base_sha = match git_workspace_value(&workspace_root, &["rev-parse", "HEAD^"]).await {
            Ok(value) => value,
            Err(_) => {
                return tool_error(
                    "COMMIT_UNAVAILABLE",
                    "The task branch must contain a commit based on its starting revision.",
                );
            }
        };
        if !valid_git_sha(&head_sha) || !valid_git_sha(&base_sha) {
            return tool_error("COMMIT_UNAVAILABLE", "Git returned an invalid commit ID.");
        }
        let changed_files =
            match git_workspace_value(&workspace_root, &["diff", "--name-only", "HEAD^", "HEAD"])
                .await
            {
                Ok(value) => value,
                Err(_) => {
                    return tool_error("COMMIT_UNAVAILABLE", "Could not inspect the task commit.");
                }
            };
        if changed_files.is_empty() {
            return tool_error(
                "EMPTY_COMMIT",
                "The task commit contains no changes to publish.",
            );
        }
        let now_unix = match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_secs(),
            Err(_) => return tool_error("INTERNAL_ERROR", "System clock could not be validated."),
        };
        let request_id = push_request_id(
            now_unix,
            self.request_sequence.fetch_add(1, Ordering::Relaxed),
        );
        let request = crate::storage::NewPushRequest {
            request_id: request_id.clone(),
            task_id: self.context.task_id.clone(),
            agent_id: self.context.agent_id.clone(),
            repository_id: snapshot.task.repository_id,
            branch,
            head_sha,
            base_sha,
            title: input.title,
            body: input.body,
            expires_at_unix: now_unix.saturating_add(self.context.scope_request_ttl_seconds),
            correlation_id: format!("corr-{request_id}"),
        };
        match self.store.create_push_request(request, now_unix).await {
            Ok(record) => CallToolResult::structured(json!({
                "request_id": record.request_id,
                "task_id": record.task_id,
                "repository_id": record.repository_id,
                "branch": record.branch,
                "head_sha": record.head_sha,
                "base_sha": record.base_sha,
                "status": record.status,
                "expires_at_unix": record.expires_at_unix,
                "message": "Push request is pending director approval. No GitHub write has happened."
            })),
            Err(error) => {
                eprintln!("Could not persist push request: {error}");
                tool_error("STORAGE_ERROR", "Could not persist the push request.")
            }
        }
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

        if tool_name == SCOPE_REQUEST_TOOL || tool_name == PUSH_REQUEST_TOOL {
            return Ok(snapshot);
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
pub struct ReadFileInput {
    /// Normalized path relative to the isolated task workspace.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PushRequestInput {
    /// Draft pull request title.
    pub title: String,
    /// Summary and validation notes shown to the director and in the draft PR.
    pub body: String,
}

impl PushRequestInput {
    fn validate(&self) -> Result<(), &'static str> {
        if self.title.trim().is_empty() || self.title.chars().count() > 200 {
            return Err("title must be 1..=200 characters");
        }
        if self.body.trim().is_empty() || self.body.chars().count() > 5_000 {
            return Err("body must be 1..=5,000 characters");
        }
        Ok(())
    }
}

async fn git_workspace_value(workspace: &Path, args: &[&str]) -> Result<String, ()> {
    let output = Command::new("git")
        .current_dir(workspace)
        .args(args)
        .output()
        .await
        .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    String::from_utf8(output.stdout)
        .map(|value| value.trim().to_owned())
        .map_err(|_| ())
}

fn valid_git_sha(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_repository_path(path: &str) -> Result<(), &'static str> {
    let parsed = Path::new(path);
    if path.trim().is_empty()
        || path.chars().count() > 512
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
        || parsed.is_absolute()
        || !parsed
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err("path must be a normalized relative path inside the task workspace");
    }
    Ok(())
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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopeExtensionInput {
    pub requested_tools: Vec<String>,
    pub resource_constraints: ScopeResourceConstraints,
    pub reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopeResourceConstraints {
    pub repository_id: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub check_ids: Vec<String>,
}

impl ScopeExtensionInput {
    fn validate(&self, task_repository: &str) -> Result<(), &'static str> {
        if self.requested_tools.is_empty() {
            return Err("at least one requested tool is required");
        }
        if self
            .requested_tools
            .iter()
            .any(|tool| tool.contains('*') || !SUPPORTED_SCOPE_TOOLS.contains(&tool.as_str()))
        {
            return Err("requested tools must be supported named tools without wildcards");
        }
        if self.resource_constraints.repository_id != task_repository {
            return Err("resource_constraints.repository_id must match the task repository");
        }
        if self.reason.trim().is_empty() || self.reason.chars().count() > MAX_SCOPE_REASON_LENGTH {
            return Err("reason must contain 1..=1,000 characters");
        }
        if self.resource_constraints.paths.len() > 50
            || self.resource_constraints.check_ids.len() > 50
        {
            return Err("at most 50 paths and 50 check IDs may be requested");
        }
        for path in &self.resource_constraints.paths {
            let parsed = Path::new(path);
            if path.trim().is_empty()
                || path.chars().count() > 512
                || path.contains('\\')
                || path.starts_with('/')
                || path.as_bytes().get(1) == Some(&b':')
                || parsed.is_absolute()
                || parsed.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                })
            {
                return Err(
                    "requested paths must be normalized relative paths inside the task workspace",
                );
            }
        }
        if self.resource_constraints.check_ids.iter().any(|check| {
            check.trim().is_empty() || check.contains('*') || check.chars().count() > 128
        }) {
            return Err("check IDs must be named values of at most 128 characters");
        }
        Ok(())
    }
}

fn scope_request_id(now_unix: u64, sequence: u64) -> String {
    format!("req-{now_unix}-{}-{sequence}", std::process::id())
}

fn push_request_id(now_unix: u64, sequence: u64) -> String {
    format!("push-{now_unix}-{}-{sequence}", std::process::id())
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
            tenant_id: "default".to_owned(),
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
            scope_request_ttl_seconds: 3_600,
            workspace_root: None,
        }
    }

    async fn registered_server(
        context: TaskContext,
        store: TaskStore,
        now_unix: u64,
    ) -> Result<TaskServer, StoreError> {
        store
            .for_tenant(&context.tenant_id)?
            .register_task(&context)
            .await?;
        let context = context
            .validate_at(now_unix)
            .expect("test task context is valid");
        TaskServer::new(context, store).await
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
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = registered_server(task_context(&[TASK_GET_TOOL], u64::MAX), store, 0)
            .await
            .expect("task context matches a registered task");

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
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = registered_server(
            task_context(&[TASK_GET_TOOL, TASK_PROGRESS_TOOL], u64::MAX),
            store,
            0,
        )
        .await
        .expect("task context matches a registered task");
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
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = registered_server(task_context(&[TASK_GET_TOOL], 1), store, 0)
            .await
            .expect("task context matches a registered task");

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
        let store = TaskStore::open_in_memory().await.expect("database opens");
        let server = registered_server(
            task_context(&[TASK_GET_TOOL], now + 3_600),
            store.clone(),
            now,
        )
        .await
        .expect("task context matches a registered task");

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

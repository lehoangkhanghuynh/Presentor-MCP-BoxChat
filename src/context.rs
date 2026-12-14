use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub(crate) const MAX_ID_LENGTH: usize = 128;
pub(crate) const MAX_TITLE_LENGTH: usize = 300;
pub(crate) const MAX_DESCRIPTION_LENGTH: usize = 5_000;
const MAX_ACCEPTANCE_CRITERIA: usize = 50;
const MAX_CRITERION_LENGTH: usize = 500;

fn default_scope_request_ttl_seconds() -> u64 {
    60 * 60
}

fn default_tenant_id() -> String {
    "default".to_owned()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskContext {
    pub schema_version: u32,
    #[serde(default = "default_tenant_id")]
    pub tenant_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub status: TaskStatus,
    pub title: String,
    pub description: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub branch: String,
    pub acceptance_criteria: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub expires_at_unix: u64,
    #[serde(default = "default_scope_request_ttl_seconds")]
    pub scope_request_ttl_seconds: u64,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Assigned,
    Running,
    Blocked,
    ReadyForReview,
}

impl TaskStatus {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            Self::Assigned => "assigned",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::ReadyForReview => "ready_for_review",
        }
    }
}

impl TaskContext {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let contents = fs::read_to_string(path)?;
        let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let context = serde_json::from_str(stripped)?;
        Ok(context)
    }

    pub fn validate_at(
        self,
        now_unix: u64,
    ) -> Result<ValidatedTaskContext, ContextValidationError> {
        if self.schema_version != 1 {
            return Err(ContextValidationError::UnsupportedSchemaVersion);
        }

        validate_id("task_id", &self.task_id)?;
        validate_tenant_id(&self.tenant_id)?;
        validate_id("agent_id", &self.agent_id)?;
        validate_id("repository_id", &self.repository_id)?;
        validate_id("workspace_id", &self.workspace_id)?;
        validate_text("title", &self.title, MAX_TITLE_LENGTH)?;
        validate_text("description", &self.description, MAX_DESCRIPTION_LENGTH)?;
        validate_text("branch", &self.branch, MAX_ID_LENGTH)?;

        if self.acceptance_criteria.len() > MAX_ACCEPTANCE_CRITERIA {
            return Err(ContextValidationError::TooManyAcceptanceCriteria);
        }
        for criterion in &self.acceptance_criteria {
            validate_text("acceptance criterion", criterion, MAX_CRITERION_LENGTH)?;
        }

        if self.allowed_tools.is_empty() {
            return Err(ContextValidationError::NoAllowedTools);
        }
        if self.scope_request_ttl_seconds == 0 || self.scope_request_ttl_seconds > 24 * 60 * 60 {
            return Err(ContextValidationError::InvalidScopeRequestTtl);
        }
        for tool in &self.allowed_tools {
            validate_id("allowed tool", tool)?;
        }

        if self.expires_at_unix <= now_unix {
            return Err(ContextValidationError::SessionExpired);
        }

        Ok(ValidatedTaskContext(self))
    }

    pub fn allows_tool(&self, tool_name: &str) -> bool {
        self.allowed_tools
            .iter()
            .any(|allowed| allowed == tool_name)
    }
}

fn validate_tenant_id(value: &str) -> Result<(), ContextValidationError> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(ContextValidationError::InvalidTenantId);
    }
    Ok(())
}

#[derive(Debug)]
pub struct ValidatedTaskContext(TaskContext);

impl ValidatedTaskContext {
    pub(crate) fn into_inner(self) -> TaskContext {
        self.0
    }
}

fn validate_id(field: &'static str, value: &str) -> Result<(), ContextValidationError> {
    validate_text(field, value, MAX_ID_LENGTH)
}

fn validate_text(
    field: &'static str,
    value: &str,
    max_length: usize,
) -> Result<(), ContextValidationError> {
    let length = value.chars().count();
    if value.trim().is_empty() {
        return Err(ContextValidationError::EmptyField(field));
    }
    if length > max_length {
        return Err(ContextValidationError::FieldTooLong(field));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum ContextValidationError {
    UnsupportedSchemaVersion,
    EmptyField(&'static str),
    FieldTooLong(&'static str),
    TooManyAcceptanceCriteria,
    NoAllowedTools,
    SessionExpired,
    InvalidScopeRequestTtl,
    InvalidTenantId,
}

impl std::fmt::Display for ContextValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion => {
                formatter.write_str("unsupported task context schema")
            }
            Self::EmptyField(field) => write!(formatter, "{field} must not be empty"),
            Self::FieldTooLong(field) => write!(formatter, "{field} exceeds its maximum length"),
            Self::TooManyAcceptanceCriteria => formatter.write_str("too many acceptance criteria"),
            Self::NoAllowedTools => formatter.write_str("at least one tool must be allowed"),
            Self::SessionExpired => formatter.write_str("task-scoped session has expired"),
            Self::InvalidScopeRequestTtl => {
                formatter.write_str("scope request TTL must be between 1 and 86400 seconds")
            }
            Self::InvalidTenantId => formatter.write_str("tenant ID is invalid"),
        }
    }
}

impl std::error::Error for ContextValidationError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_context() -> TaskContext {
        TaskContext {
            schema_version: 1,
            tenant_id: "default".to_owned(),
            task_id: "task-123".to_owned(),
            agent_id: "agent-456".to_owned(),
            status: TaskStatus::Running,
            title: "Implement task reporting".to_owned(),
            description: "Report progress for the assigned task.".to_owned(),
            repository_id: "repo-1".to_owned(),
            workspace_id: "workspace-1".to_owned(),
            branch: "agent/task-123".to_owned(),
            acceptance_criteria: vec!["Progress is validated".to_owned()],
            allowed_tools: vec!["tasks.get".to_owned()],
            expires_at_unix: 200,
            scope_request_ttl_seconds: 3600,
            workspace_root: None,
        }
    }

    #[test]
    fn accepts_a_valid_unexpired_context() {
        assert!(valid_context().validate_at(100).is_ok());
    }

    #[test]
    fn rejects_an_expired_context() {
        assert!(matches!(
            valid_context().validate_at(200),
            Err(ContextValidationError::SessionExpired)
        ));
    }

    #[test]
    fn rejects_unknown_context_fields() {
        let error = serde_json::from_str::<TaskContext>(
            r#"{
                "schema_version": 1,
                "task_id": "task-1",
                "agent_id": "agent-1",
                "status": "running",
                "title": "Title",
                "description": "Description",
                "repository_id": "repo-1",
                "workspace_id": "workspace-1",
                "branch": "agent/task-1",
                "acceptance_criteria": [],
                "allowed_tools": ["tasks.get"],
                "expires_at_unix": 200,
                "is_director": true
            }"#,
        )
        .expect_err("unknown authority fields must be rejected");

        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn checks_tool_permissions_by_exact_name() {
        let context = valid_context();

        assert!(context.allows_tool("tasks.get"));
        assert!(!context.allows_tool("tasks.get_all"));
    }
}

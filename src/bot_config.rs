use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::context::MAX_ID_LENGTH;

pub const DEFAULT_TASK_TTL_SECONDS: u64 = 4 * 60 * 60;
pub const DEFAULT_SCOPE_EXTENSION_TTL_SECONDS: u64 = 60 * 60;
pub const DEFAULT_SCOPE_REQUEST_TTL_SECONDS: u64 = 60 * 60;
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
pub const DEFAULT_ASK_COOLDOWN_SECONDS: u64 = 20;
const MAX_TASK_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
const MAX_SCOPE_REQUEST_TTL_SECONDS: u64 = 24 * 60 * 60;
const MAX_ASK_COOLDOWN_SECONDS: u64 = 3_600;
const MAX_CONCURRENT_TASKS: usize = 4;

fn default_task_ttl_seconds() -> u64 {
    DEFAULT_TASK_TTL_SECONDS
}

fn default_scope_extension_ttl_seconds() -> u64 {
    DEFAULT_SCOPE_EXTENSION_TTL_SECONDS
}

fn default_scope_request_ttl_seconds() -> u64 {
    DEFAULT_SCOPE_REQUEST_TTL_SECONDS
}

fn default_allowed_tools() -> Vec<String> {
    vec!["tasks.get".to_owned(), "tasks.report_progress".to_owned()]
}

fn default_gemini_model() -> String {
    DEFAULT_GEMINI_MODEL.to_owned()
}

fn default_ask_cooldown_seconds() -> u64 {
    DEFAULT_ASK_COOLDOWN_SECONDS
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BotConfig {
    pub schema_version: u32,
    /// Additional tenant policies. Legacy top-level access and repository
    /// settings continue to define the built-in `default` tenant.
    #[serde(default)]
    pub tenants: Vec<TenantConfig>,
    pub allowed_chat_ids: Vec<i64>,
    #[serde(default)]
    pub community_chat_ids: Vec<i64>,
    pub director_chat_id: i64,
    pub director_user_id: i64,
    #[serde(default)]
    pub approver_user_ids: Vec<i64>,
    pub requester_user_ids: Vec<i64>,
    #[serde(default)]
    pub viewer_user_ids: Vec<i64>,
    pub default_repository_id: String,
    pub allowed_repositories: Vec<String>,
    pub default_agent_id: String,
    #[serde(default = "default_allowed_tools")]
    pub default_allowed_tools: Vec<String>,
    #[serde(default = "default_task_ttl_seconds")]
    pub task_ttl_seconds: u64,
    #[serde(default = "default_scope_extension_ttl_seconds")]
    pub scope_extension_ttl_seconds: u64,
    #[serde(default = "default_scope_request_ttl_seconds")]
    pub scope_request_ttl_seconds: u64,
    #[serde(default)]
    pub context_output_dir: Option<PathBuf>,
    #[serde(default)]
    pub repo_root: Option<PathBuf>,
    #[serde(default)]
    pub agent_runner: Option<CodexRunnerConfig>,
    #[serde(default = "default_gemini_model")]
    pub gemini_model: String,
    #[serde(default = "default_ask_cooldown_seconds")]
    pub ask_cooldown_seconds: u64,
}

/// Tenant identity and access policy selected from the authenticated Telegram
/// chat ID. Tenant IDs are never accepted from command text or agent input.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TenantConfig {
    pub tenant_id: String,
    pub allowed_chat_ids: Vec<i64>,
    #[serde(default)]
    pub community_chat_ids: Vec<i64>,
    pub director_chat_id: i64,
    pub director_user_id: i64,
    #[serde(default)]
    pub approver_user_ids: Vec<i64>,
    pub requester_user_ids: Vec<i64>,
    #[serde(default)]
    pub viewer_user_ids: Vec<i64>,
    pub default_repository_id: String,
    pub allowed_repositories: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodexRunnerConfig {
    #[serde(default = "default_codex_executable")]
    pub executable: PathBuf,
    pub workspace_root: PathBuf,
    #[serde(default = "default_max_concurrent_tasks")]
    pub max_concurrent_tasks: usize,
    #[serde(default)]
    pub graphify_mcp: Option<GraphifyMcpConfig>,
}

/// Local Graphify MCP stdio adapter for a repository-local graph file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GraphifyMcpConfig {
    pub executable: PathBuf,
    pub graph_path: PathBuf,
}

fn default_codex_executable() -> PathBuf {
    PathBuf::from("codex")
}

fn default_max_concurrent_tasks() -> usize {
    2
}

impl BotConfig {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let contents = fs::read_to_string(path)?;
        let stripped = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let config: Self = serde_json::from_str(stripped)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), BotConfigError> {
        if self.schema_version != 1 {
            return Err(BotConfigError::UnsupportedSchemaVersion);
        }
        if self.allowed_chat_ids.is_empty() || self.allowed_chat_ids.contains(&0) {
            return Err(BotConfigError::InvalidAllowlist("allowed_chat_ids"));
        }
        if self.community_chat_ids.contains(&0) {
            return Err(BotConfigError::InvalidAllowlist("community_chat_ids"));
        }
        if self.director_chat_id == 0 || !self.allowed_chat_ids.contains(&self.director_chat_id) {
            return Err(BotConfigError::InvalidDirectorChat);
        }
        if self.director_user_id <= 0 {
            return Err(BotConfigError::InvalidAllowlist("director_user_id"));
        }
        if self.requester_user_ids.is_empty() || self.requester_user_ids.iter().any(|&id| id <= 0) {
            return Err(BotConfigError::InvalidAllowlist("requester_user_ids"));
        }
        if self.approver_user_ids.iter().any(|&id| id <= 0) {
            return Err(BotConfigError::InvalidAllowlist("approver_user_ids"));
        }
        if self.viewer_user_ids.iter().any(|&id| id <= 0) {
            return Err(BotConfigError::InvalidAllowlist("viewer_user_ids"));
        }
        validate_identifier("default_repository_id", &self.default_repository_id)?;
        validate_identifier("default_agent_id", &self.default_agent_id)?;

        if self.allowed_repositories.is_empty() {
            return Err(BotConfigError::InvalidAllowlist("allowed_repositories"));
        }
        for repo in &self.allowed_repositories {
            validate_identifier("allowed_repositories", repo)?;
        }
        if !self
            .allowed_repositories
            .iter()
            .any(|repo| repo == &self.default_repository_id)
        {
            return Err(BotConfigError::DefaultRepositoryNotAllowed);
        }

        if let Some(runner) = &self.agent_runner {
            if self.repo_root.is_none() {
                return Err(BotConfigError::RunnerNeedsRepoRoot);
            }
            if self.context_output_dir.is_none() {
                return Err(BotConfigError::RunnerNeedsContextDir);
            }
            if runner.executable.as_os_str().is_empty()
                || runner.workspace_root.as_os_str().is_empty()
                || runner.max_concurrent_tasks == 0
                || runner.max_concurrent_tasks > MAX_CONCURRENT_TASKS
                || runner.graphify_mcp.as_ref().is_some_and(|graphify| {
                    graphify.executable.as_os_str().is_empty()
                        || graphify.graph_path.as_os_str().is_empty()
                })
            {
                return Err(BotConfigError::InvalidRunnerConfig);
            }
            if self
                .tenants
                .iter()
                .any(|tenant| tenant.default_repository_id != self.default_repository_id)
            {
                return Err(BotConfigError::RunnerTenantRepositoryMismatch);
            }
        }

        if self.default_allowed_tools.is_empty() {
            return Err(BotConfigError::InvalidAllowlist("default_allowed_tools"));
        }
        for tool in &self.default_allowed_tools {
            validate_identifier("default_allowed_tools", tool)?;
            if tool.contains('*') {
                return Err(BotConfigError::WildcardNotAllowed);
            }
        }

        if self.task_ttl_seconds == 0 || self.task_ttl_seconds > MAX_TASK_TTL_SECONDS {
            return Err(BotConfigError::InvalidTtl("task_ttl_seconds"));
        }
        if self.scope_extension_ttl_seconds == 0
            || self.scope_extension_ttl_seconds > self.task_ttl_seconds
        {
            return Err(BotConfigError::InvalidTtl("scope_extension_ttl_seconds"));
        }
        if self.scope_request_ttl_seconds == 0
            || self.scope_request_ttl_seconds > MAX_SCOPE_REQUEST_TTL_SECONDS
        {
            return Err(BotConfigError::InvalidTtl("scope_request_ttl_seconds"));
        }
        validate_identifier("gemini_model", &self.gemini_model)?;
        if self.gemini_model.contains('/') || self.gemini_model.contains("..") {
            return Err(BotConfigError::InvalidIdentifier("gemini_model"));
        }
        if self.ask_cooldown_seconds > MAX_ASK_COOLDOWN_SECONDS {
            return Err(BotConfigError::InvalidTtl("ask_cooldown_seconds"));
        }

        let mut tenant_ids = std::collections::HashSet::new();
        let mut chat_ids = self
            .allowed_chat_ids
            .iter()
            .chain(&self.community_chat_ids)
            .copied()
            .collect::<std::collections::HashSet<_>>();
        for tenant in &self.tenants {
            validate_tenant_config(tenant)?;
            if !tenant_ids.insert(&tenant.tenant_id) || tenant.tenant_id == "default" {
                return Err(BotConfigError::DuplicateTenant);
            }
            for chat_id in tenant
                .allowed_chat_ids
                .iter()
                .chain(&tenant.community_chat_ids)
            {
                if !chat_ids.insert(*chat_id) {
                    return Err(BotConfigError::DuplicateTenantChat);
                }
            }
        }

        Ok(())
    }

    pub fn tenant_id_for_chat(&self, chat_id: i64) -> Option<&str> {
        self.tenant_config_for_chat(chat_id)
            .map(|tenant| tenant.tenant_id.as_str())
            .or_else(|| self.is_legacy_chat_allowed(chat_id).then_some("default"))
    }

    pub fn tenant_ids(&self) -> Vec<&str> {
        std::iter::once("default")
            .chain(self.tenants.iter().map(|tenant| tenant.tenant_id.as_str()))
            .collect()
    }

    pub fn director_chat_for_tenant(&self, tenant_id: &str) -> Option<i64> {
        if tenant_id == "default" {
            Some(self.director_chat_id)
        } else {
            self.tenants
                .iter()
                .find(|tenant| tenant.tenant_id == tenant_id)
                .map(|tenant| tenant.director_chat_id)
        }
    }

    pub fn default_repository_for_tenant(&self, tenant_id: &str) -> Option<&str> {
        if tenant_id == "default" {
            Some(self.default_repository_id.as_str())
        } else {
            self.tenants
                .iter()
                .find(|tenant| tenant.tenant_id == tenant_id)
                .map(|tenant| tenant.default_repository_id.as_str())
        }
    }

    pub fn is_repository_allowed_for_tenant(&self, tenant_id: &str, repository_id: &str) -> bool {
        if tenant_id == "default" {
            self.is_repository_allowed(repository_id)
        } else {
            self.tenants.iter().any(|tenant| {
                tenant.tenant_id == tenant_id
                    && tenant
                        .allowed_repositories
                        .iter()
                        .any(|repo| repo == repository_id)
            })
        }
    }

    pub fn is_chat_allowed(&self, chat_id: i64) -> bool {
        self.is_legacy_chat_allowed(chat_id)
            || self.tenants.iter().any(|tenant| {
                tenant.allowed_chat_ids.contains(&chat_id)
                    || tenant.community_chat_ids.contains(&chat_id)
            })
    }

    pub fn is_community_chat(&self, chat_id: i64) -> bool {
        self.community_chat_ids.contains(&chat_id)
            || self
                .tenants
                .iter()
                .any(|tenant| tenant.community_chat_ids.contains(&chat_id))
    }

    pub fn is_director(&self, chat_id: i64, user_id: i64) -> bool {
        (chat_id == self.director_chat_id && user_id == self.director_user_id)
            || self.tenants.iter().any(|tenant| {
                chat_id == tenant.director_chat_id && user_id == tenant.director_user_id
            })
    }

    pub fn can_create_or_cancel_task(&self, chat_id: i64, user_id: i64) -> bool {
        if let Some(tenant) = self.tenant_config_for_chat(chat_id) {
            return tenant.allowed_chat_ids.contains(&chat_id)
                && tenant.requester_user_ids.contains(&user_id);
        }
        self.allowed_chat_ids.contains(&chat_id) && self.requester_user_ids.contains(&user_id)
    }

    pub fn can_read_tasks(&self, chat_id: i64, user_id: i64) -> bool {
        if let Some(tenant) = self.tenant_config_for_chat(chat_id) {
            if tenant.community_chat_ids.contains(&chat_id) {
                return user_id > 0;
            }
            return tenant.allowed_chat_ids.contains(&chat_id)
                && (tenant.director_user_id == user_id
                    || tenant.approver_user_ids.contains(&user_id)
                    || tenant.requester_user_ids.contains(&user_id)
                    || tenant.viewer_user_ids.contains(&user_id));
        }
        if self.is_community_chat(chat_id) && user_id > 0 {
            return true;
        }
        if !self.allowed_chat_ids.contains(&chat_id) {
            return false;
        }
        user_id == self.director_user_id
            || self.approver_user_ids.contains(&user_id)
            || self.requester_user_ids.contains(&user_id)
            || self.viewer_user_ids.contains(&user_id)
    }

    pub fn role_label(&self, chat_id: i64, user_id: i64) -> Option<&'static str> {
        if !self.is_chat_allowed(chat_id) || user_id <= 0 {
            return None;
        }
        if self.is_director(chat_id, user_id) {
            return Some("director");
        }
        if let Some(tenant) = self.tenant_config_for_chat(chat_id) {
            if tenant.allowed_chat_ids.contains(&chat_id) {
                if tenant.requester_user_ids.contains(&user_id) {
                    return Some("requester");
                }
                if tenant.approver_user_ids.contains(&user_id) {
                    return Some("approver");
                }
                if tenant.viewer_user_ids.contains(&user_id) || user_id == tenant.director_user_id {
                    return Some("viewer");
                }
            }
            return tenant
                .community_chat_ids
                .contains(&chat_id)
                .then_some("community_viewer");
        }
        if self.allowed_chat_ids.contains(&chat_id) {
            if self.requester_user_ids.contains(&user_id) {
                return Some("requester");
            }
            if self.approver_user_ids.contains(&user_id) {
                return Some("approver");
            }
            if self.viewer_user_ids.contains(&user_id) || user_id == self.director_user_id {
                return Some("viewer");
            }
        }
        if self.is_community_chat(chat_id) {
            return Some("community_viewer");
        }
        None
    }

    pub fn is_repository_allowed(&self, repository_id: &str) -> bool {
        self.allowed_repositories
            .iter()
            .any(|repo| repo == repository_id)
    }

    fn is_legacy_chat_allowed(&self, chat_id: i64) -> bool {
        self.allowed_chat_ids.contains(&chat_id) || self.community_chat_ids.contains(&chat_id)
    }

    fn tenant_config_for_chat(&self, chat_id: i64) -> Option<&TenantConfig> {
        self.tenants.iter().find(|tenant| {
            tenant.allowed_chat_ids.contains(&chat_id)
                || tenant.community_chat_ids.contains(&chat_id)
        })
    }
}

fn validate_tenant_config(tenant: &TenantConfig) -> Result<(), BotConfigError> {
    if tenant.tenant_id.is_empty()
        || tenant.tenant_id == "default"
        || tenant.tenant_id.len() > 64
        || !tenant
            .tenant_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(BotConfigError::InvalidIdentifier("tenant_id"));
    }
    if tenant.allowed_chat_ids.is_empty()
        || tenant.allowed_chat_ids.contains(&0)
        || tenant.community_chat_ids.contains(&0)
    {
        return Err(BotConfigError::InvalidAllowlist("tenant chat IDs"));
    }
    if tenant.director_user_id <= 0
        || tenant.director_chat_id == 0
        || !tenant.allowed_chat_ids.contains(&tenant.director_chat_id)
    {
        return Err(BotConfigError::InvalidDirectorChat);
    }
    if tenant.requester_user_ids.is_empty()
        || tenant
            .requester_user_ids
            .iter()
            .any(|&user_id| user_id <= 0)
        || tenant.approver_user_ids.iter().any(|&user_id| user_id <= 0)
        || tenant.viewer_user_ids.iter().any(|&user_id| user_id <= 0)
    {
        return Err(BotConfigError::InvalidAllowlist("tenant user IDs"));
    }
    validate_identifier(
        "tenant default_repository_id",
        &tenant.default_repository_id,
    )?;
    if tenant.allowed_repositories.is_empty() {
        return Err(BotConfigError::InvalidAllowlist(
            "tenant allowed_repositories",
        ));
    }
    for repository in &tenant.allowed_repositories {
        validate_identifier("tenant allowed_repositories", repository)?;
    }
    if !tenant
        .allowed_repositories
        .contains(&tenant.default_repository_id)
    {
        return Err(BotConfigError::DefaultRepositoryNotAllowed);
    }
    Ok(())
}

fn validate_identifier(field: &'static str, value: &str) -> Result<(), BotConfigError> {
    if value.trim().is_empty() || value.chars().count() > MAX_ID_LENGTH {
        return Err(BotConfigError::InvalidIdentifier(field));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum BotConfigError {
    UnsupportedSchemaVersion,
    InvalidAllowlist(&'static str),
    InvalidDirectorChat,
    InvalidIdentifier(&'static str),
    DefaultRepositoryNotAllowed,
    WildcardNotAllowed,
    InvalidTtl(&'static str),
    RunnerNeedsRepoRoot,
    RunnerNeedsContextDir,
    InvalidRunnerConfig,
    RunnerTenantRepositoryMismatch,
    DuplicateTenant,
    DuplicateTenantChat,
}

impl std::fmt::Display for BotConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion => {
                formatter.write_str("unsupported bot config schema version")
            }
            Self::InvalidAllowlist(field) => {
                write!(
                    formatter,
                    "{field} contains invalid or empty allowlist entries"
                )
            }
            Self::InvalidDirectorChat => formatter
                .write_str("director_chat_id must be non-zero and listed in allowed_chat_ids"),
            Self::InvalidIdentifier(field) => {
                write!(
                    formatter,
                    "{field} must be a non-empty identifier up to 128 characters"
                )
            }
            Self::DefaultRepositoryNotAllowed => {
                formatter.write_str("default_repository_id must be listed in allowed_repositories")
            }
            Self::WildcardNotAllowed => {
                formatter.write_str("wildcard tool patterns are not allowed")
            }
            Self::InvalidTtl(field) => write!(formatter, "{field} is outside allowed TTL bounds"),
            Self::RunnerNeedsRepoRoot => {
                formatter.write_str("agent_runner requires repo_root for the default repository")
            }
            Self::RunnerNeedsContextDir => {
                formatter.write_str("agent_runner requires context_output_dir")
            }
            Self::InvalidRunnerConfig => {
                formatter.write_str(
                    "agent_runner executable, workspace_root, concurrency, and configured Graphify values are invalid",
                )
            }
            Self::RunnerTenantRepositoryMismatch => formatter.write_str(
                "the current single-repository runner requires each tenant to use default_repository_id",
            ),
            Self::DuplicateTenant => formatter.write_str("tenant IDs must be unique"),
            Self::DuplicateTenantChat => formatter.write_str("a Telegram chat may belong to only one tenant"),
        }
    }
}

impl std::error::Error for BotConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> BotConfig {
        BotConfig {
            schema_version: 1,
            tenants: Vec::new(),
            allowed_chat_ids: vec![-1001234567890],
            community_chat_ids: vec![],
            director_chat_id: -1001234567890,
            director_user_id: 1001,
            approver_user_ids: vec![1002],
            requester_user_ids: vec![1003],
            viewer_user_ids: vec![1004],
            default_repository_id: "company/app".to_owned(),
            allowed_repositories: vec!["company/app".to_owned()],
            default_agent_id: "agent-default".to_owned(),
            default_allowed_tools: default_allowed_tools(),
            task_ttl_seconds: DEFAULT_TASK_TTL_SECONDS,
            scope_extension_ttl_seconds: DEFAULT_SCOPE_EXTENSION_TTL_SECONDS,
            scope_request_ttl_seconds: DEFAULT_SCOPE_REQUEST_TTL_SECONDS,
            context_output_dir: None,
            repo_root: None,
            agent_runner: None,
            gemini_model: DEFAULT_GEMINI_MODEL.to_owned(),
            ask_cooldown_seconds: DEFAULT_ASK_COOLDOWN_SECONDS,
        }
    }

    #[test]
    fn validates_valid_config() {
        assert!(sample_config().validate().is_ok());
    }

    #[test]
    fn rejects_director_chat_outside_allowlist() {
        let mut config = sample_config();
        config.director_chat_id = -100999;
        assert_eq!(config.validate(), Err(BotConfigError::InvalidDirectorChat));
    }

    #[test]
    fn enforces_director_identity_and_group_for_approvals() {
        let config = sample_config();
        assert!(config.is_director(-1001234567890, 1001));
        assert!(!config.is_director(-1001234567890, 1003));
        assert!(!config.is_director(-1000000, 1001));
    }

    #[test]
    fn rejects_wildcard_default_tools() {
        let mut config = sample_config();
        config.default_allowed_tools = vec!["*".to_owned()];
        assert_eq!(config.validate(), Err(BotConfigError::WildcardNotAllowed));
    }

    #[test]
    fn community_chat_grants_read_only_role_without_management_rights() {
        let mut config = sample_config();
        config.community_chat_ids = vec![-100777];
        assert!(config.is_chat_allowed(-100777));
        assert!(config.can_read_tasks(-100777, 999999));
        assert!(!config.can_create_or_cancel_task(-100777, 999999));
        assert!(!config.can_create_or_cancel_task(-100777, 1003));
        assert!(!config.is_director(-100777, 1001));
        assert_eq!(config.role_label(-100777, 999999), Some("community_viewer"));
    }
}

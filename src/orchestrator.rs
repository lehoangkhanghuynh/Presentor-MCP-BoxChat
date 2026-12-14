use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    ai_explainer::{BaAgent, BaExplainRequest},
    bot_config::BotConfig,
    context::{TaskContext, TaskStatus},
    gateway::{AuthorizedCommand, BotCommand, BotGateway, GatewayError, IncomingTelegramMessage},
    github::GitHubAdapter,
    repo_context::build_repo_snapshot,
    runner::CodexTaskRunner,
    storage::{
        CancelTaskOutcome, NewAuditEvent, NewOrchestratedTask, NewProject,
        NewScopeExtensionRequest, OrchestratedTaskSummary, PushRequestDecision, PushRequestRecord,
        ResourceConstraints, ScopeExtensionRequestRecord, StoreError, TaskStore,
    },
};

const SUPPORTED_EXTENSION_TOOLS: &[&str] = &[
    "tasks.get",
    "tasks.report_progress",
    "repositories.read_file",
    "repositories.list_changes",
    "checks.run",
    "checks.get_result",
];

const MAX_TITLE_SUMMARY_CHARS: usize = 80;
const MAX_EXTENSION_REASON_CHARS: usize = 1_000;
const MAX_RATE_LIMIT_ENTRIES: usize = 1_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundReply {
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct ScopeExtensionSubmission {
    pub tenant_id: String,
    pub task_id: String,
    pub agent_id: String,
    pub repository_id: String,
    pub workspace_id: String,
    pub requested_tools: Vec<String>,
    pub resource_constraints: ResourceConstraints,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct TenantNotification<T> {
    pub tenant_id: String,
    pub chat_id: i64,
    pub request: T,
}

pub struct Orchestrator {
    config: BotConfig,
    store: TaskStore,
    sequence: AtomicU64,
    ba_agent: Option<Arc<dyn BaAgent>>,
    ask_last_seen: Mutex<HashMap<(String, i64), u64>>,
    runner: Option<Arc<CodexTaskRunner>>,
    github: Option<Arc<GitHubAdapter>>,
}

impl Orchestrator {
    pub fn new(config: BotConfig, store: TaskStore) -> Result<Self, Box<dyn std::error::Error>> {
        config.validate()?;
        let runner = if config.agent_runner.is_some() {
            Some(Arc::new(CodexTaskRunner::new(&config, store.clone())?))
        } else {
            None
        };
        Ok(Self {
            config,
            store,
            sequence: AtomicU64::new(1),
            ba_agent: None,
            ask_last_seen: Mutex::new(HashMap::new()),
            runner,
            github: None,
        })
    }

    pub fn with_github_adapter(mut self, github: Arc<GitHubAdapter>) -> Self {
        self.github = Some(github);
        self
    }

    pub fn with_ba_agent(mut self, ba_agent: Arc<dyn BaAgent>) -> Self {
        self.ba_agent = Some(ba_agent);
        self
    }

    pub fn config(&self) -> &BotConfig {
        &self.config
    }

    pub async fn pending_scope_extension_notifications(
        &self,
    ) -> Result<Vec<TenantNotification<ScopeExtensionRequestRecord>>, StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        let mut notifications = Vec::new();
        for tenant_id in self.config.tenant_ids() {
            let store = self.store.for_tenant(tenant_id)?;
            let Some(chat_id) = self.config.director_chat_for_tenant(tenant_id) else {
                continue;
            };
            notifications.extend(
                store
                    .pending_scope_extension_notifications(now_unix)
                    .await?
                    .into_iter()
                    .map(|request| TenantNotification {
                        tenant_id: tenant_id.to_owned(),
                        chat_id,
                        request,
                    }),
            );
        }
        Ok(notifications)
    }

    pub async fn mark_scope_extension_notification_sent(
        &self,
        tenant_id: &str,
        request_id: &str,
    ) -> Result<bool, StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        self.store
            .for_tenant(tenant_id)?
            .mark_scope_extension_notification_sent(request_id, now_unix)
            .await
    }

    pub async fn pending_push_request_notifications(
        &self,
    ) -> Result<Vec<TenantNotification<PushRequestRecord>>, StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        let mut notifications = Vec::new();
        for tenant_id in self.config.tenant_ids() {
            let store = self.store.for_tenant(tenant_id)?;
            let Some(chat_id) = self.config.director_chat_for_tenant(tenant_id) else {
                continue;
            };
            notifications.extend(
                store
                    .pending_push_request_notifications(now_unix)
                    .await?
                    .into_iter()
                    .map(|request| TenantNotification {
                        tenant_id: tenant_id.to_owned(),
                        chat_id,
                        request,
                    }),
            );
        }
        Ok(notifications)
    }

    pub async fn mark_push_request_notification_sent(
        &self,
        tenant_id: &str,
        request_id: &str,
    ) -> Result<bool, StoreError> {
        let now_unix = current_unix_time().map_err(StoreError::Io)?;
        self.store
            .for_tenant(tenant_id)?
            .mark_push_request_notification_sent(request_id, now_unix)
            .await
    }

    pub fn format_push_request_prompt(request: &PushRequestRecord) -> String {
        let summary = request.body.chars().take(800).collect::<String>();
        let summary = if request.body.chars().count() > 800 {
            format!("{summary}...")
        } else {
            summary
        };
        format!(
            "GitHub push approval requested\n\
             Request ID: {}\n\
             Task: {}\n\
             Repository: {}\n\
             Branch: {}\n\
             Commit: {}\n\
             Base commit: {}\n\
             Draft PR title: {}\n\
             Summary: {}\n\
             Expires (unix): {}\n\
             Approve with /push approve {} or reject with /push reject {} [reason].",
            request.request_id,
            request.task_id,
            request.repository_id,
            request.branch,
            request.head_sha,
            request.base_sha,
            request.title,
            summary,
            request.expires_at_unix,
            request.request_id,
            request.request_id,
        )
    }

    pub async fn handle_message(&self, message: &IncomingTelegramMessage) -> Option<OutboundReply> {
        let now_unix = current_unix_time().unwrap_or(0);
        let tenant_id = self.config.tenant_id_for_chat(message.chat_id);
        match BotGateway::authorize_and_parse(&self.config, message) {
            Ok(authorized) => Some(self.execute_command(authorized, now_unix).await),
            Err(GatewayError::UnauthorizedChat) => {
                if let Some(tenant_id) = tenant_id
                    && let Ok(store) = self.store.for_tenant(tenant_id)
                {
                    let _ = store
                        .record_audit_event(NewAuditEvent {
                            correlation_id: self.next_id("corr", now_unix),
                            task_id: None,
                            agent_id: None,
                            actor_user_id: Some(message.sender_user_id),
                            actor_role: None,
                            chat_id: Some(message.chat_id),
                            event_type: "gateway.denied".to_owned(),
                            resource_id: None,
                            outcome: "denied".to_owned(),
                            detail: Some("Chat is not in the allowlist".to_owned()),
                            created_at_unix: now_unix,
                        })
                        .await;
                }
                None
            }
            Err(GatewayError::NotACommand) => None,
            Err(
                error @ (GatewayError::UnauthorizedUser | GatewayError::InsufficientRole { .. }),
            ) => {
                if let Some(tenant_id) = tenant_id
                    && let Ok(store) = self.store.for_tenant(tenant_id)
                {
                    let _ = store
                        .record_audit_event(NewAuditEvent {
                            correlation_id: self.next_id("corr", now_unix),
                            task_id: None,
                            agent_id: None,
                            actor_user_id: Some(message.sender_user_id),
                            actor_role: self
                                .config
                                .role_label(message.chat_id, message.sender_user_id)
                                .map(str::to_owned),
                            chat_id: Some(message.chat_id),
                            event_type: "gateway.denied".to_owned(),
                            resource_id: None,
                            outcome: "denied".to_owned(),
                            detail: Some(error.to_string()),
                            created_at_unix: now_unix,
                        })
                        .await;
                }
                Some(OutboundReply {
                    chat_id: message.chat_id,
                    reply_to_message_id: Some(message.message_id),
                    text: format!("Access denied: {error}"),
                })
            }
            Err(error) => Some(OutboundReply {
                chat_id: message.chat_id,
                reply_to_message_id: Some(message.message_id),
                text: format!("Invalid command: {error}"),
            }),
        }
    }

    pub async fn submit_scope_extension_request(
        &self,
        submission: ScopeExtensionSubmission,
    ) -> Result<ScopeExtensionRequestRecord, OrchestratorError> {
        if submission.requested_tools.is_empty() {
            return Err(OrchestratorError::InvalidRequest(
                "at least one requested tool is required",
            ));
        }
        if submission.reason.trim().is_empty()
            || submission.reason.chars().count() > MAX_EXTENSION_REASON_CHARS
        {
            return Err(OrchestratorError::InvalidRequest(
                "reason must be 1..=1,000 characters",
            ));
        }
        if submission.resource_constraints.repository_id != submission.repository_id {
            return Err(OrchestratorError::InvalidRequest(
                "resource_constraints.repository_id must match the task repository",
            ));
        }
        for tool in &submission.requested_tools {
            if tool.contains('*') || !SUPPORTED_EXTENSION_TOOLS.contains(&tool.as_str()) {
                return Err(OrchestratorError::InvalidRequest(
                    "requested tool is unsupported or uses wildcards",
                ));
            }
        }

        let now_unix = current_unix_time().map_err(|_| OrchestratorError::ClockUnavailable)?;
        let request_id = self.next_id("req", now_unix);
        let correlation_id = self.next_id("corr", now_unix);
        let expires_at_unix = now_unix.saturating_add(self.config.scope_request_ttl_seconds);

        self.store
            .for_tenant(&submission.tenant_id)
            .map_err(OrchestratorError::Store)?
            .create_scope_extension_request(
                NewScopeExtensionRequest {
                    request_id,
                    task_id: submission.task_id,
                    agent_id: submission.agent_id,
                    repository_id: submission.repository_id,
                    workspace_id: submission.workspace_id,
                    requested_tools: submission.requested_tools,
                    resource_constraints: submission.resource_constraints,
                    reason: submission.reason,
                    expires_at_unix,
                    correlation_id,
                },
                now_unix,
            )
            .await
            .map_err(OrchestratorError::Store)
    }

    pub fn format_scope_extension_prompt(request: &ScopeExtensionRequestRecord) -> String {
        let paths = if request.resource_constraints.paths.is_empty() {
            "(none)".to_owned()
        } else {
            request.resource_constraints.paths.join(", ")
        };
        let checks = if request.resource_constraints.check_ids.is_empty() {
            "(none)".to_owned()
        } else {
            request.resource_constraints.check_ids.join(", ")
        };

        format!(
            "Scope Extension Approval Required\n\
             Request ID: {}\n\
             Task ID: {}\n\
             Agent ID: {}\n\
             Repository: {}\n\
             Workspace: {}\n\
             Requested tools: {}\n\
             Paths: {}\n\
             Checks: {}\n\
             Reason: {}\n\
             Expires (unix): {}\n\n\
             Director actions:\n\
             /approve {}\n\
             /approve {} tools=<comma-separated-subset>\n\
             /reject {} <reason>",
            request.request_id,
            request.task_id,
            request.agent_id,
            request.repository_id,
            request.workspace_id,
            request.requested_tools.join(", "),
            paths,
            checks,
            request.reason,
            request.expires_at_unix,
            request.request_id,
            request.request_id,
            request.request_id,
        )
    }

    async fn execute_command(&self, authorized: AuthorizedCommand, now_unix: u64) -> OutboundReply {
        let tenant_id = authorized.tenant_id.clone();
        let store = match self.store.for_tenant(&tenant_id) {
            Ok(store) => store,
            Err(error) => {
                return OutboundReply {
                    chat_id: authorized.chat_id,
                    reply_to_message_id: Some(authorized.message_id),
                    text: format!("Could not select the tenant store: {error}"),
                };
            }
        };
        let reply_text = match authorized.command {
            BotCommand::Help => self.format_help(authorized.actor_role),
            BotCommand::CreateTask {
                project_id,
                repository_id,
                description,
            } => {
                self.handle_create_task(
                    &store,
                    &tenant_id,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    project_id,
                    repository_id,
                    description,
                    now_unix,
                )
                .await
            }
            BotCommand::CreateProject {
                repository_id,
                name,
                goal,
            } => {
                self.handle_create_project(
                    &store,
                    &tenant_id,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    repository_id,
                    name,
                    goal,
                    now_unix,
                )
                .await
            }
            BotCommand::ProjectStatus { project_id } => {
                self.handle_project_status(&store, &project_id).await
            }
            BotCommand::PushDecision {
                request_id,
                approve,
                reason,
            } => {
                self.handle_push_decision(
                    &store,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    &request_id,
                    approve,
                    reason,
                    now_unix,
                )
                .await
            }
            BotCommand::Status { task_id } => self.handle_status(&store, task_id).await,
            BotCommand::Report { task_id } => self.handle_report(&store, task_id).await,
            BotCommand::Ask { question } => {
                self.handle_ask(
                    &store,
                    &tenant_id,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    authorized.actor_role,
                    question,
                    now_unix,
                )
                .await
            }
            BotCommand::Cancel { task_id } => {
                self.handle_cancel(
                    &store,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    authorized.actor_role,
                    &task_id,
                    now_unix,
                )
                .await
            }
            BotCommand::Approve { request_id, tools } => {
                self.handle_approve(
                    &store,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    &request_id,
                    tools,
                    now_unix,
                )
                .await
            }
            BotCommand::Reject { request_id, reason } => {
                self.handle_reject(
                    &store,
                    authorized.chat_id,
                    authorized.actor_user_id,
                    &request_id,
                    reason,
                    now_unix,
                )
                .await
            }
        };

        OutboundReply {
            chat_id: authorized.chat_id,
            reply_to_message_id: Some(authorized.message_id),
            text: reply_text,
        }
    }

    fn format_help(&self, actor_role: &str) -> String {
        format!(
            "Presentor MCP BoxChat (your role: {actor_role})\n\
             Commands:\n\
             /ask [question] (or /ba, /explain) — Ask the BA Agent about repo progress & plans\n\
             /status [task-id] — View task status and ownership\n\
             /project create [repo=<repository_id>] <name> | <goal> — Create a project\n\
             /project status <project-id> — View project and work item status\n\
             /push approve <request-id> — Approve this exact task branch push (director only)\n\
             /push reject <request-id> [reason] — Reject a push request (director only)\n\
             /report [task-id] — Request progress/completion summary\n\
             /task [project=<project-id>] [repo=<repository_id>] <description> — Create a work item (requester)\n\
             /cancel <task-id> — Cancel an active task and revoke grants (requester)\n\
             /approve <request-id> [tools=t1,t2] — Director approval in director group\n\
             /reject <request-id> [reason] — Director rejection in director group"
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_create_task(
        &self,
        store: &TaskStore,
        tenant_id: &str,
        chat_id: i64,
        actor_user_id: i64,
        project_id: Option<String>,
        repository_id: Option<String>,
        description: String,
        now_unix: u64,
    ) -> String {
        let project = match project_id.as_deref() {
            Some(project_id) => match store.project_snapshot(project_id).await {
                Ok(Some(project)) => Some(project),
                Ok(None) => return format!("Project '{project_id}' was not found."),
                Err(error) => return format!("Could not read project: {error}"),
            },
            None => None,
        };
        let repository_id = repository_id
            .or_else(|| project.as_ref().map(|p| p.project.repository_id.clone()))
            .unwrap_or_else(|| {
                self.config
                    .default_repository_for_tenant(tenant_id)
                    .unwrap_or_default()
                    .to_owned()
            });
        if let Some(project) = &project
            && project.project.repository_id != repository_id
        {
            return "Task rejected: repository must match the project's repository.".to_owned();
        }
        if !self
            .config
            .is_repository_allowed_for_tenant(tenant_id, &repository_id)
        {
            return format!(
                "Task rejected: repository '{repository_id}' is not in allowed_repositories."
            );
        }
        if self.runner.is_some()
            && repository_id
                != self
                    .config
                    .default_repository_for_tenant(tenant_id)
                    .unwrap_or_default()
        {
            return "Task rejected: the configured agent runner maps only the default repository to a local checkout.".to_owned();
        }

        let task_id = self.next_id("task", now_unix);
        let correlation_id = self.next_id("corr", now_unix);
        let workspace_id = format!("ws-{task_id}");
        let branch = format!("agent/{task_id}");
        let title = summarize_title(&description);
        let task_description = match &project {
            Some(project) => format!(
                "Project: {} ({})\nProject goal: {}\n\nWork item: {}",
                project.project.name, project.project.project_id, project.project.goal, description
            ),
            None => description,
        };
        let expires_at_unix = now_unix.saturating_add(self.config.task_ttl_seconds);
        let agent_id = self.config.default_agent_id.clone();
        let allowed_tools = self.config.default_allowed_tools.clone();
        let acceptance_criteria = vec![
            "Report meaningful progress updates through tasks.report_progress.".to_owned(),
            "Leave task ready_for_review with validation summary and remaining risks.".to_owned(),
        ];

        let summary = match store
            .create_orchestrated_task(
                NewOrchestratedTask {
                    task_id: task_id.clone(),
                    agent_id: agent_id.clone(),
                    title: title.clone(),
                    description: task_description.clone(),
                    repository_id: repository_id.clone(),
                    project_id: project_id.clone(),
                    workspace_id: workspace_id.clone(),
                    branch: branch.clone(),
                    acceptance_criteria: acceptance_criteria.clone(),
                    allowed_tools: allowed_tools.clone(),
                    expires_at_unix,
                    requested_by_user_id: actor_user_id,
                    requested_chat_id: chat_id,
                    correlation_id,
                },
                now_unix,
            )
            .await
        {
            Ok(summary) => summary,
            Err(error) => return format!("Could not create task: {error}"),
        };

        let mut task_context_for_runner = None;
        let context_note = if let Some(dir) = &self.config.context_output_dir {
            let context = TaskContext {
                schema_version: 1,
                tenant_id: tenant_id.to_owned(),
                task_id: summary.task.task_id.clone(),
                agent_id: summary.task.agent_id.clone(),
                status: TaskStatus::Assigned,
                title: summary.task.title.clone(),
                description: summary.task.description.clone(),
                repository_id: summary.task.repository_id.clone(),
                workspace_id: summary.task.workspace_id.clone(),
                branch: summary.task.branch.clone(),
                acceptance_criteria: summary.task.acceptance_criteria.clone(),
                allowed_tools: summary.allowed_tools.clone(),
                expires_at_unix: summary.expires_at_unix,
                scope_request_ttl_seconds: self.config.scope_request_ttl_seconds,
                workspace_root: None,
            };
            match write_task_context_file(dir, &context) {
                Ok(()) => {
                    task_context_for_runner = Some(context);
                    format!("\nContext file written for task {}.", summary.task.task_id)
                }
                Err(error) => {
                    eprintln!("Failed to write task context file: {error}");
                    "\nWarning: task recorded in SQLite, but context file write failed.".to_owned()
                }
            }
        } else {
            String::new()
        };

        if let (Some(runner), Some(context)) = (&self.runner, task_context_for_runner) {
            runner.start(context);
        }

        format!(
            "Task created\n\
             Task ID: {}\n\
             Status: {}\n\
             Repository: {}\n\
             Branch: {}\n\
             Agent: {}\n\
             Tools: {}\n\
             Expires (unix): {}{}",
            summary.task.task_id,
            summary.task.status,
            summary.task.repository_id,
            summary.task.branch,
            summary.task.agent_id,
            summary.allowed_tools.join(", "),
            summary.expires_at_unix,
            context_note,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_create_project(
        &self,
        store: &TaskStore,
        tenant_id: &str,
        chat_id: i64,
        actor_user_id: i64,
        repository_id: Option<String>,
        name: String,
        goal: String,
        now_unix: u64,
    ) -> String {
        let repository_id = repository_id.unwrap_or_else(|| {
            self.config
                .default_repository_for_tenant(tenant_id)
                .unwrap_or_default()
                .to_owned()
        });
        if !self
            .config
            .is_repository_allowed_for_tenant(tenant_id, &repository_id)
        {
            return format!(
                "Project rejected: repository '{repository_id}' is not in allowed_repositories."
            );
        }
        if self.runner.is_some()
            && repository_id
                != self
                    .config
                    .default_repository_for_tenant(tenant_id)
                    .unwrap_or_default()
        {
            return "Project rejected: the configured agent runner maps only the default repository to a local checkout.".to_owned();
        }
        let project_id = self.next_id("project", now_unix);
        let actor_role = self
            .config
            .role_label(chat_id, actor_user_id)
            .unwrap_or("unknown")
            .to_owned();
        match store
            .create_project(
                NewProject {
                    project_id: project_id.clone(),
                    repository_id: repository_id.clone(),
                    name: name.clone(),
                    goal,
                    created_by_user_id: actor_user_id,
                    actor_role,
                    requested_chat_id: chat_id,
                    correlation_id: self.next_id("corr", now_unix),
                },
                now_unix,
            )
            .await
        {
            Ok(()) => format!(
                "Project created\nProject ID: {project_id}\nName: {name}\nRepository: {repository_id}\nAdd work items with /task project={project_id} <description>\nView progress with /project status {project_id}"
            ),
            Err(error) => format!("Could not create project: {error}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_push_decision(
        &self,
        store: &TaskStore,
        chat_id: i64,
        actor_user_id: i64,
        request_id: &str,
        approve: bool,
        reason: Option<String>,
        now_unix: u64,
    ) -> String {
        if !self.config.is_director(chat_id, actor_user_id) {
            return "Push approval denied: only the configured director in the director group may decide this request.".to_owned();
        }
        let request = match store
            .decide_push_request(PushRequestDecision {
                request_id: request_id.to_owned(),
                approve,
                director_user_id: actor_user_id,
                director_chat_id: chat_id,
                decision_note: reason.clone(),
                correlation_id: self.next_id("corr", now_unix),
                now_unix,
            })
            .await
        {
            Ok(request) => request,
            Err(error) => return format!("Could not decide push request '{request_id}': {error}"),
        };
        if !approve {
            let reason = reason
                .filter(|reason| !reason.trim().is_empty())
                .map(|reason| format!(". Reason: {reason}"))
                .unwrap_or_default();
            return format!("Push request {} rejected{reason}.", request.request_id);
        }
        if request.status == "completed" {
            return format!(
                "Push already completed for request {}. Pull request: {}",
                request.request_id,
                request
                    .pull_request_url
                    .as_deref()
                    .unwrap_or("URL unavailable")
            );
        }
        let Some(github) = &self.github else {
            return format!(
                "Approval recorded for request {}. Push is waiting because GitHub integration is disabled; configure GITHUB_TOKEN and retry /push approve {}.",
                request.request_id, request.request_id
            );
        };
        let Some(runner) = &self.runner else {
            return format!(
                "Approval recorded for request {}. Push is waiting because no trusted task worktree is available.",
                request.request_id
            );
        };
        let worktree = match runner.workspace_for_task(&request.task_id).await {
            Ok(worktree) => worktree,
            Err(_) => {
                return format!(
                    "Approval is recorded, but task worktree {} is unavailable. The request remains approved and can be retried after the worktree is restored.",
                    request.task_id
                );
            }
        };
        let pull_request_url = match github
            .push_and_open_pull_request(&crate::github::ApprovedPush {
                repository_id: request.repository_id.clone(),
                worktree,
                branch: request.branch.clone(),
                head_sha: request.head_sha.clone(),
                base_sha: request.base_sha.clone(),
                title: request.title.clone(),
                body: request.body.clone(),
            })
            .await
        {
            Ok(url) => url,
            Err(error) => {
                return format!(
                    "Push was approved but GitHub could not complete request {}: {error}. The approval remains bound to commit {} and can be retried with /push approve {}.",
                    request.request_id, request.head_sha, request.request_id
                );
            }
        };
        if let Err(error) = store
            .complete_push_request(&request.request_id, &pull_request_url, now_unix)
            .await
        {
            return format!(
                "Branch was pushed and the draft pull request was opened at {pull_request_url}, but the completion record could not be saved: {error}."
            );
        }
        format!(
            "Approved task branch was pushed and a draft pull request was opened: {pull_request_url}\nThe configured director must review and merge it on GitHub."
        )
    }

    async fn handle_project_status(&self, store: &TaskStore, project_id: &str) -> String {
        let snapshot = match store.project_snapshot(project_id).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return format!("Project '{project_id}' was not found."),
            Err(error) => return format!("Could not read project status: {error}"),
        };
        let items = &snapshot.work_items;
        let status = if items.is_empty() {
            "planning"
        } else if items
            .iter()
            .any(|item| matches!(item.status.as_str(), "blocked" | "failed" | "cancelled"))
        {
            "needs_attention"
        } else if items.iter().all(|item| item.status == "completed") {
            "completed"
        } else if items
            .iter()
            .all(|item| matches!(item.status.as_str(), "completed" | "ready_for_review"))
        {
            "ready_for_review"
        } else {
            "in_progress"
        };
        let mut lines = vec![
            format!(
                "Project: {} ({})",
                snapshot.project.name, snapshot.project.project_id
            ),
            format!(
                "Status: {status} | Repository: {}",
                snapshot.project.repository_id
            ),
            format!(
                "Goal: {}{}",
                snapshot.project.goal.chars().take(500).collect::<String>(),
                if snapshot.project.goal.chars().count() > 500 {
                    "..."
                } else {
                    ""
                }
            ),
            format!("Work items: {}", items.len()),
        ];
        for item in items.iter().take(8) {
            let progress = item
                .latest_progress
                .as_ref()
                .map(|p| format!(" | {}", p.message.chars().take(100).collect::<String>()))
                .unwrap_or_default();
            lines.push(format!(
                "- {} | {} | {} | {}{}",
                item.task_id, item.status, item.title, item.branch, progress
            ));
        }
        if items.len() > 8 {
            lines.push(format!("... and {} more work items", items.len() - 8));
        }
        lines.join("\n")
    }

    async fn handle_status(&self, store: &TaskStore, task_id: Option<String>) -> String {
        match task_id {
            Some(task_id) => match store.get_task_for_orchestrator(&task_id).await {
                Ok(Some(summary)) => format_task_status(&summary),
                Ok(None) => format!("Task '{task_id}' was not found."),
                Err(error) => format!("Could not read task status: {error}"),
            },
            None => match store.list_tasks_for_orchestrator(10).await {
                Ok(tasks) if tasks.is_empty() => "No tasks recorded yet.".to_owned(),
                Ok(tasks) => {
                    let mut lines = vec![format!("Tasks (showing {}):", tasks.len())];
                    for summary in tasks {
                        lines.push(format!(
                            "- {} | {} | repo: {} | agent: {} | grants: {} | pending: {}",
                            summary.task.task_id,
                            summary.task.status,
                            summary.task.repository_id,
                            summary.task.agent_id,
                            summary.active_grants_count,
                            summary.pending_requests_count
                        ));
                    }
                    lines.join("\n")
                }
                Err(error) => format!("Could not list tasks: {error}"),
            },
        }
    }

    async fn handle_report(&self, store: &TaskStore, task_id: Option<String>) -> String {
        let summary = match task_id {
            Some(task_id) => match store.get_task_for_orchestrator(&task_id).await {
                Ok(Some(summary)) => summary,
                Ok(None) => return format!("Task '{task_id}' was not found."),
                Err(error) => return format!("Could not load task report: {error}"),
            },
            None => match store.list_tasks_for_orchestrator(1).await {
                Ok(mut tasks) => match tasks.pop() {
                    Some(summary) => summary,
                    None => return "No tasks recorded yet.".to_owned(),
                },
                Err(error) => return format!("Could not load task report: {error}"),
            },
        };

        let outcome = match &summary.latest_progress {
            Some(progress) => progress.message.as_str(),
            None => "No progress update reported by the assigned agent yet.",
        };
        let blocker = summary
            .latest_progress
            .as_ref()
            .and_then(|progress| progress.blocker.as_deref())
            .unwrap_or("None");
        let next_step = match summary.task.status.as_str() {
            "ready_for_review" => "Human review and pull-request decision required.",
            "blocked" => "Resolve the reported blocker or approve/reject pending requests.",
            "cancelled" => "Task was cancelled; no further agent action.",
            "completed" => "Completed.",
            _ => "Await agent progress update or validation checks.",
        };

        format!(
            "Task Report: {}\n\
             Outcome: {}\n\
             Code reference: {} ({})\n\
             Status: {} (agent: {}, active grants: {}, pending approvals: {})\n\
             Risks or blockers: {}\n\
             Next step: {}",
            summary.task.task_id,
            outcome,
            summary.task.repository_id,
            summary.task.branch,
            summary.task.status,
            summary.task.agent_id,
            summary.active_grants_count,
            summary.pending_requests_count,
            blocker,
            next_step
        )
    }

    async fn handle_cancel(
        &self,
        store: &TaskStore,
        chat_id: i64,
        actor_user_id: i64,
        actor_role: &str,
        task_id: &str,
        now_unix: u64,
    ) -> String {
        let correlation_id = self.next_id("corr", now_unix);
        match store
            .cancel_task(
                task_id,
                actor_user_id,
                actor_role,
                chat_id,
                &correlation_id,
                now_unix,
            )
            .await
        {
            Ok(CancelTaskOutcome::Cancelled {
                task_id,
                revoked_grants,
                revoked_requests,
            }) => {
                if let Some(runner) = &self.runner {
                    runner.cancel(&task_id);
                }
                format!(
                    "Task '{task_id}' cancelled. Revoked {revoked_grants} active grant(s) and {revoked_requests} pending request(s)."
                )
            }
            Ok(CancelTaskOutcome::AlreadyTerminal { task_id, status }) => {
                format!("Task '{task_id}' is already in terminal state '{status}'.")
            }
            Ok(CancelTaskOutcome::NotFound) => format!("Task '{task_id}' was not found."),
            Err(error) => format!("Could not cancel task '{task_id}': {error}"),
        }
    }

    async fn handle_approve(
        &self,
        store: &TaskStore,
        chat_id: i64,
        actor_user_id: i64,
        request_id: &str,
        tools: Option<Vec<String>>,
        now_unix: u64,
    ) -> String {
        if !self.config.is_director(chat_id, actor_user_id) {
            return "Approval denied: only the configured director in the director group may approve scope extensions."
                .to_owned();
        }
        let grant_id = self.next_id("grant", now_unix);
        let correlation_id = self.next_id("corr", now_unix);
        match store
            .approve_scope_extension(
                request_id,
                &grant_id,
                tools,
                actor_user_id,
                chat_id,
                self.config.scope_extension_ttl_seconds,
                &correlation_id,
                now_unix,
            )
            .await
        {
            Ok(grant) => format!(
                "Scope extension approved\n\
                 Request ID: {}\n\
                 Grant ID: {}\n\
                 Task ID: {}\n\
                 Agent ID: {}\n\
                 Repository: {}\n\
                 Granted tools: {}\n\
                 Expires (unix): {}",
                grant.request_id,
                grant.grant_id,
                grant.task_id,
                grant.agent_id,
                grant.repository_id,
                grant.granted_tools.join(", "),
                grant.expires_at_unix
            ),
            Err(error) => format!("Could not approve request '{request_id}': {error}"),
        }
    }

    async fn handle_reject(
        &self,
        store: &TaskStore,
        chat_id: i64,
        actor_user_id: i64,
        request_id: &str,
        reason: Option<String>,
        now_unix: u64,
    ) -> String {
        if !self.config.is_director(chat_id, actor_user_id) {
            return "Rejection denied: only the configured director in the director group may reject scope extensions."
                .to_owned();
        }
        let correlation_id = self.next_id("corr", now_unix);
        match store
            .reject_scope_extension(
                request_id,
                reason,
                actor_user_id,
                chat_id,
                &correlation_id,
                now_unix,
            )
            .await
        {
            Ok(record) => format!(
                "Scope extension rejected: {} (task {}, status {})",
                record.request_id, record.task_id, record.status
            ),
            Err(error) => format!("Could not reject request '{request_id}': {error}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_ask(
        &self,
        store: &TaskStore,
        tenant_id: &str,
        chat_id: i64,
        actor_user_id: i64,
        actor_role: &str,
        question: String,
        now_unix: u64,
    ) -> String {
        let Some(ba_agent) = &self.ba_agent else {
            return "BA Agent chưa được bật (cần cấu hình biến môi trường GEMINI_API_KEY để dùng /ask)."
                .to_owned();
        };

        if let Some(wait_seconds) =
            self.check_and_record_ask_cooldown(tenant_id, actor_user_id, now_unix)
        {
            let _ = store
                .record_audit_event(NewAuditEvent {
                    correlation_id: self.next_id("corr", now_unix),
                    task_id: None,
                    agent_id: None,
                    actor_user_id: Some(actor_user_id),
                    actor_role: Some(actor_role.to_owned()),
                    chat_id: Some(chat_id),
                    event_type: "ba_agent.rate_limited".to_owned(),
                    resource_id: None,
                    outcome: "rate_limited".to_owned(),
                    detail: Some(format!("Cooldown {wait_seconds}s remaining")),
                    created_at_unix: now_unix,
                })
                .await;
            return format!(
                "Bạn vừa hỏi gần đây — vui lòng đợi {wait_seconds} giây nữa rồi dùng /ask lại."
            );
        }

        let repo_snapshot = self
            .config
            .default_repository_for_tenant(tenant_id)
            .filter(|repository_id| *repository_id == self.config.default_repository_id)
            .and(self.config.repo_root.as_deref())
            .and_then(|root| match build_repo_snapshot(root, &question) {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    eprintln!("Could not read repo_root for BA Agent: {error}");
                    None
                }
            });

        let task_summaries = match store.list_tasks_for_orchestrator(15).await {
            Ok(tasks) => tasks
                .into_iter()
                .map(|summary| {
                    let latest = summary
                        .latest_progress
                        .as_ref()
                        .map(|p| format!(" | latest ({}): {}", p.status, p.message))
                        .unwrap_or_default();
                    format!(
                        "{} | {} | {} | branch: {}{}",
                        summary.task.task_id,
                        summary.task.status,
                        summary.task.title,
                        summary.task.branch,
                        latest
                    )
                })
                .collect(),
            Err(error) => {
                eprintln!("Could not load tasks for BA Agent: {error}");
                Vec::new()
            }
        };

        let request = BaExplainRequest {
            question,
            repository_id: self
                .config
                .default_repository_for_tenant(tenant_id)
                .unwrap_or_default()
                .to_owned(),
            task_summaries,
            repo_snapshot,
        };

        match ba_agent.explain(request).await {
            Ok(answer) => {
                let _ = store
                    .record_audit_event(NewAuditEvent {
                        correlation_id: self.next_id("corr", now_unix),
                        task_id: None,
                        agent_id: None,
                        actor_user_id: Some(actor_user_id),
                        actor_role: Some(actor_role.to_owned()),
                        chat_id: Some(chat_id),
                        event_type: "ba_agent.answered".to_owned(),
                        resource_id: self
                            .config
                            .default_repository_for_tenant(tenant_id)
                            .map(str::to_owned),
                        outcome: "succeeded".to_owned(),
                        detail: None,
                        created_at_unix: now_unix,
                    })
                    .await;
                answer
            }
            Err(error) => {
                eprintln!("BA Agent request failed: {error}");
                let _ = store
                    .record_audit_event(NewAuditEvent {
                        correlation_id: self.next_id("corr", now_unix),
                        task_id: None,
                        agent_id: None,
                        actor_user_id: Some(actor_user_id),
                        actor_role: Some(actor_role.to_owned()),
                        chat_id: Some(chat_id),
                        event_type: "ba_agent.failed".to_owned(),
                        resource_id: self
                            .config
                            .default_repository_for_tenant(tenant_id)
                            .map(str::to_owned),
                        outcome: "failed".to_owned(),
                        detail: Some(error.to_string()),
                        created_at_unix: now_unix,
                    })
                    .await;
                format!("BA Agent tạm thời không trả lời được: {error}")
            }
        }
    }

    fn check_and_record_ask_cooldown(
        &self,
        tenant_id: &str,
        user_id: i64,
        now_unix: u64,
    ) -> Option<u64> {
        let cooldown = self.config.ask_cooldown_seconds;
        if cooldown == 0 {
            return None;
        }
        let mut guard = self.ask_last_seen.lock().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id.to_owned(), user_id);
        if let Some(&last) = guard.get(&key) {
            let elapsed = now_unix.saturating_sub(last);
            if elapsed < cooldown {
                return Some(cooldown - elapsed);
            }
        }
        if guard.len() >= MAX_RATE_LIMIT_ENTRIES {
            guard.retain(|_, &mut ts| now_unix.saturating_sub(ts) < cooldown);
        }
        guard.insert(key, now_unix);
        None
    }

    fn next_id(&self, prefix: &str, now_unix: u64) -> String {
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{now_unix}-{seq}")
    }
}

#[derive(Debug)]
pub enum OrchestratorError {
    InvalidRequest(&'static str),
    ClockUnavailable,
    Store(StoreError),
}

impl std::fmt::Display for OrchestratorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(message) => formatter.write_str(message),
            Self::ClockUnavailable => formatter.write_str("system clock unavailable"),
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for OrchestratorError {}

fn format_task_status(summary: &OrchestratedTaskSummary) -> String {
    let progress_line = match &summary.latest_progress {
        Some(progress) => format!(
            "Latest progress ({}): {}",
            progress.status, progress.message
        ),
        None => "Latest progress: none yet".to_owned(),
    };
    format!(
        "Task: {}\n\
         Title: {}\n\
         Status: {}\n\
         Repository: {} (branch: {})\n\
         Agent: {}\n\
         Base tools: {}\n\
         Active scope grants: {} | Pending requests: {}\n\
         Expires (unix): {}\n\
         {}",
        summary.task.task_id,
        summary.task.title,
        summary.task.status,
        summary.task.repository_id,
        summary.task.branch,
        summary.task.agent_id,
        summary.allowed_tools.join(", "),
        summary.active_grants_count,
        summary.pending_requests_count,
        summary.expires_at_unix,
        progress_line
    )
}

fn summarize_title(description: &str) -> String {
    let first_line = description.lines().next().unwrap_or(description).trim();
    let mut title = String::new();
    for ch in first_line.chars().take(MAX_TITLE_SUMMARY_CHARS) {
        title.push(ch);
    }
    if first_line.chars().count() > MAX_TITLE_SUMMARY_CHARS {
        title.push_str("...");
    }
    title
}

fn write_task_context_file(dir: &Path, context: &TaskContext) -> Result<(), std::io::Error> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.context.json", context.task_id));
    let json = serde_json::to_string_pretty(context)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    fs::write(path, json)
}

fn current_unix_time() -> Result<u64, std::io::Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| std::io::Error::other(format!("system clock before Unix epoch: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_explainer::{AiExplainerError, BoxFuture};
    use crate::bot_config::{
        DEFAULT_ASK_COOLDOWN_SECONDS, DEFAULT_GEMINI_MODEL, DEFAULT_SCOPE_EXTENSION_TTL_SECONDS,
        DEFAULT_SCOPE_REQUEST_TTL_SECONDS, DEFAULT_TASK_TTL_SECONDS,
    };

    fn test_config() -> BotConfig {
        BotConfig {
            schema_version: 1,
            tenants: Vec::new(),
            allowed_chat_ids: vec![-1001, -1002],
            community_chat_ids: vec![-1003],
            director_chat_id: -1001,
            director_user_id: 10,
            approver_user_ids: vec![20],
            requester_user_ids: vec![30],
            viewer_user_ids: vec![40],
            default_repository_id: "company/app".to_owned(),
            allowed_repositories: vec!["company/app".to_owned()],
            default_agent_id: "agent-1".to_owned(),
            default_allowed_tools: vec!["tasks.get".to_owned(), "tasks.report_progress".to_owned()],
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

    struct MockBaAgent {
        captured: Mutex<Vec<BaExplainRequest>>,
    }

    impl MockBaAgent {
        fn new() -> Self {
            Self {
                captured: Mutex::new(Vec::new()),
            }
        }
    }

    impl BaAgent for MockBaAgent {
        fn explain(
            &self,
            request: BaExplainRequest,
        ) -> BoxFuture<'_, Result<String, AiExplainerError>> {
            Box::pin(async move {
                let q = request.question.clone();
                self.captured.lock().expect("lock").push(request);
                Ok(format!("BA Summary for: {q}"))
            })
        }
    }

    fn msg(chat_id: i64, user_id: i64, text: &str) -> IncomingTelegramMessage {
        IncomingTelegramMessage {
            update_id: 1,
            message_id: 2,
            chat_id,
            sender_user_id: user_id,
            text: text.to_owned(),
        }
    }

    #[tokio::test]
    async fn end_to_end_task_creation_status_scope_approval_and_cancel() {
        let store = TaskStore::open_in_memory().await.expect("open db");
        let orchestrator =
            Orchestrator::new(test_config(), store.clone()).expect("init orchestrator");

        let denied = orchestrator
            .handle_message(&msg(-9999, 30, "/task Unauthorized chat"))
            .await;
        assert!(denied.is_none());

        let created = orchestrator
            .handle_message(&msg(-1001, 30, "/task Fix expired login token"))
            .await
            .expect("requester receives reply");
        assert!(created.text.contains("Task created"));

        let tasks = store
            .list_tasks_for_orchestrator(5)
            .await
            .expect("list tasks");
        assert_eq!(tasks.len(), 1);
        let task_id = tasks[0].task.task_id.clone();

        let status = orchestrator
            .handle_message(&msg(-1002, 40, &format!("/status {task_id}")))
            .await
            .expect("viewer receives status");
        assert!(status.text.contains("Fix expired login token"));

        let req = orchestrator
            .submit_scope_extension_request(ScopeExtensionSubmission {
                tenant_id: "default".to_owned(),
                task_id: task_id.clone(),
                agent_id: "agent-1".to_owned(),
                repository_id: "company/app".to_owned(),
                workspace_id: format!("ws-{task_id}"),
                requested_tools: vec!["repositories.read_file".to_owned(), "checks.run".to_owned()],
                resource_constraints: ResourceConstraints {
                    repository_id: "company/app".to_owned(),
                    paths: vec!["src/auth.rs".to_owned()],
                    check_ids: vec!["unit-tests".to_owned()],
                },
                reason: "Need auth file and unit test run.".to_owned(),
            })
            .await
            .expect("submit scope request");

        let wrong_actor_approve = orchestrator
            .handle_message(&msg(-1001, 30, &format!("/approve {}", req.request_id)))
            .await
            .expect("denial reply");
        assert!(wrong_actor_approve.text.contains("Access denied"));

        let wrong_chat_approve = orchestrator
            .handle_message(&msg(-1002, 10, &format!("/approve {}", req.request_id)))
            .await
            .expect("denial reply");
        assert!(wrong_chat_approve.text.contains("Access denied"));

        let approved = orchestrator
            .handle_message(&msg(
                -1001,
                10,
                &format!("/approve {} tools=repositories.read_file", req.request_id),
            ))
            .await
            .expect("director approval reply");
        assert!(approved.text.contains("Scope extension approved"));
        assert!(approved.text.contains("repositories.read_file"));

        let now = current_unix_time().expect("system clock");
        let granted = store
            .active_granted_tools(&task_id, "agent-1", now)
            .await
            .expect("query active grants");
        assert_eq!(granted, vec!["repositories.read_file"]);

        let cancelled = orchestrator
            .handle_message(&msg(-1001, 30, &format!("/cancel {task_id}")))
            .await
            .expect("cancel reply");
        assert!(cancelled.text.contains("cancelled"));
        assert!(cancelled.text.contains("Revoked 1 active grant"));
    }

    #[tokio::test]
    async fn rejects_disallowed_repository_and_wildcard_scope_requests() {
        let store = TaskStore::open_in_memory().await.expect("open db");
        let orchestrator = Orchestrator::new(test_config(), store).expect("init orchestrator");

        let reply = orchestrator
            .handle_message(&msg(-1001, 30, "/task repo=other/secret Steal code"))
            .await
            .expect("rejection reply");
        assert!(reply.text.contains("not in allowed_repositories"));

        let invalid_req = orchestrator
            .submit_scope_extension_request(ScopeExtensionSubmission {
                tenant_id: "default".to_owned(),
                task_id: "task-none".to_owned(),
                agent_id: "agent-1".to_owned(),
                repository_id: "company/app".to_owned(),
                workspace_id: "ws-1".to_owned(),
                requested_tools: vec!["*".to_owned()],
                resource_constraints: ResourceConstraints {
                    repository_id: "company/app".to_owned(),
                    paths: vec![],
                    check_ids: vec![],
                },
                reason: "Wildcard".to_owned(),
            })
            .await;
        assert!(matches!(
            invalid_req,
            Err(OrchestratorError::InvalidRequest(_))
        ));
    }

    #[tokio::test]
    async fn community_ask_invokes_ba_agent_and_enforces_cooldown() {
        let store = TaskStore::open_in_memory().await.expect("open db");
        let mock_agent = Arc::new(MockBaAgent::new());
        let orchestrator = Orchestrator::new(test_config(), store)
            .expect("init orchestrator")
            .with_ba_agent(Arc::clone(&mock_agent) as Arc<dyn BaAgent>);

        orchestrator
            .handle_message(&msg(-1001, 30, "/task Add BA explainer"))
            .await
            .expect("create task");

        let reply = orchestrator
            .handle_message(&msg(-1003, 777, "/ask Đã làm được gì rồi?"))
            .await
            .expect("community user gets BA reply");
        assert!(reply.text.contains("BA Summary for: Đã làm được gì rồi?"));

        {
            let captured = mock_agent.captured.lock().expect("lock captured");
            assert_eq!(captured.len(), 1);
            assert_eq!(captured[0].task_summaries.len(), 1);
            assert!(captured[0].task_summaries[0].contains("Add BA explainer"));
        }

        let rate_limited = orchestrator
            .handle_message(&msg(-1003, 777, "/ask Hỏi lại ngay"))
            .await
            .expect("rate limit reply");
        assert!(rate_limited.text.contains("giây"));
    }
}

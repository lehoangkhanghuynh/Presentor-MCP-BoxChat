use crate::bot_config::BotConfig;
use crate::context::{MAX_DESCRIPTION_LENGTH, MAX_ID_LENGTH};

const MAX_REASON_LENGTH: usize = 1_000;
const MAX_ASK_QUESTION_LENGTH: usize = 1_000;
const DEFAULT_BA_OVERVIEW_QUESTION: &str = "Tóm tắt những gì repository đã làm được, kiến trúc hiện tại và các hạng mục chuẩn bị làm tiếp theo.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingTelegramMessage {
    pub update_id: i64,
    pub message_id: i64,
    pub chat_id: i64,
    pub sender_user_id: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotCommand {
    Help,
    CreateTask {
        project_id: Option<String>,
        repository_id: Option<String>,
        description: String,
    },
    CreateProject {
        repository_id: Option<String>,
        name: String,
        goal: String,
    },
    ProjectStatus {
        project_id: String,
    },
    PushDecision {
        request_id: String,
        approve: bool,
        reason: Option<String>,
    },
    Status {
        task_id: Option<String>,
    },
    Report {
        task_id: Option<String>,
    },
    Ask {
        question: String,
    },
    Cancel {
        task_id: String,
    },
    Approve {
        request_id: String,
        tools: Option<Vec<String>>,
    },
    Reject {
        request_id: String,
        reason: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizedCommand {
    pub tenant_id: String,
    pub chat_id: i64,
    pub message_id: i64,
    pub actor_user_id: i64,
    pub actor_role: &'static str,
    pub command: BotCommand,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayError {
    UnauthorizedChat,
    UnauthorizedUser,
    InsufficientRole {
        required_role: &'static str,
        command: &'static str,
    },
    NotACommand,
    UnknownCommand(String),
    InvalidCommand(&'static str),
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnauthorizedChat => formatter.write_str("chat is not in the allowlist"),
            Self::UnauthorizedUser => formatter.write_str("sender is not in the user allowlist"),
            Self::InsufficientRole {
                required_role,
                command,
            } => write!(
                formatter,
                "permission denied: {command} requires the {required_role} role"
            ),
            Self::NotACommand => formatter.write_str("message is not a bot command"),
            Self::UnknownCommand(cmd) => write!(formatter, "unknown command: {cmd}"),
            Self::InvalidCommand(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for GatewayError {}

pub struct BotGateway;

impl BotGateway {
    pub fn authorize_and_parse(
        config: &BotConfig,
        message: &IncomingTelegramMessage,
    ) -> Result<AuthorizedCommand, GatewayError> {
        if !config.is_chat_allowed(message.chat_id) {
            return Err(GatewayError::UnauthorizedChat);
        }
        let Some(actor_role) = config.role_label(message.chat_id, message.sender_user_id) else {
            return Err(GatewayError::UnauthorizedUser);
        };

        let command = parse_command(&message.text)?;

        match &command {
            BotCommand::Help
            | BotCommand::Status { .. }
            | BotCommand::ProjectStatus { .. }
            | BotCommand::Report { .. }
            | BotCommand::Ask { .. } => {
                if !config.can_read_tasks(message.chat_id, message.sender_user_id) {
                    return Err(GatewayError::InsufficientRole {
                        required_role: "viewer",
                        command: command.name(),
                    });
                }
            }
            BotCommand::CreateTask { .. }
            | BotCommand::CreateProject { .. }
            | BotCommand::Cancel { .. } => {
                if !config.can_create_or_cancel_task(message.chat_id, message.sender_user_id) {
                    return Err(GatewayError::InsufficientRole {
                        required_role: "requester",
                        command: command.name(),
                    });
                }
            }
            BotCommand::Approve { .. } | BotCommand::Reject { .. } => {
                if !config.is_director(message.chat_id, message.sender_user_id) {
                    return Err(GatewayError::InsufficientRole {
                        required_role: "director (in configured director group)",
                        command: command.name(),
                    });
                }
            }
            BotCommand::PushDecision { .. } => {
                if !config.is_director(message.chat_id, message.sender_user_id) {
                    return Err(GatewayError::InsufficientRole {
                        required_role: "director (in configured director group)",
                        command: command.name(),
                    });
                }
            }
        }

        Ok(AuthorizedCommand {
            tenant_id: config
                .tenant_id_for_chat(message.chat_id)
                .ok_or(GatewayError::UnauthorizedChat)?
                .to_owned(),
            chat_id: message.chat_id,
            message_id: message.message_id,
            actor_user_id: message.sender_user_id,
            actor_role,
            command,
        })
    }
}

impl BotCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Help => "/help",
            Self::CreateTask { .. } => "/task",
            Self::CreateProject { .. } | Self::ProjectStatus { .. } => "/project",
            Self::PushDecision { .. } => "/push",
            Self::Status { .. } => "/status",
            Self::Report { .. } => "/report",
            Self::Ask { .. } => "/ask",
            Self::Cancel { .. } => "/cancel",
            Self::Approve { .. } => "/approve",
            Self::Reject { .. } => "/reject",
        }
    }
}

pub fn parse_command(raw_text: &str) -> Result<BotCommand, GatewayError> {
    let trimmed = raw_text.trim();
    if !trimmed.starts_with('/') {
        return Err(GatewayError::NotACommand);
    }

    let (head, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((head, rest)) => (head, rest.trim()),
        None => (trimmed, ""),
    };
    let command_name = head
        .split_once('@')
        .map_or(head, |(name, _bot)| name)
        .to_ascii_lowercase();

    match command_name.as_str() {
        "/help" | "/start" => Ok(BotCommand::Help),
        "/task" => parse_task_command(rest),
        "/project" => parse_project_command(rest),
        "/push" => parse_push_command(rest),
        "/status" => Ok(BotCommand::Status {
            task_id: parse_optional_id(rest, "usage: /status [task-id]")?,
        }),
        "/report" => Ok(BotCommand::Report {
            task_id: parse_optional_id(rest, "usage: /report [task-id]")?,
        }),
        "/ask" | "/explain" | "/ba" => parse_ask_command(rest),
        "/cancel" => Ok(BotCommand::Cancel {
            task_id: parse_required_id(rest, "usage: /cancel <task-id>")?,
        }),
        "/approve" => parse_approve_command(rest),
        "/reject" => parse_reject_command(rest),
        _ => Err(GatewayError::UnknownCommand(command_name)),
    }
}

fn parse_task_command(rest: &str) -> Result<BotCommand, GatewayError> {
    if rest.is_empty() {
        return Err(GatewayError::InvalidCommand(
            "usage: /task [project=<project-id>] [repo=<repository_id>] <description>",
        ));
    }

    let mut project_id = None;
    let mut repository_id = None;
    let mut remaining = rest;
    while let Some((token, tail)) = remaining.split_once(char::is_whitespace) {
        if let Some(id) = token.strip_prefix("project=") {
            validate_id_token(id, "project_id must be 1..=128 non-whitespace chars")?;
            project_id = Some(id.to_owned());
            remaining = tail.trim_start();
        } else if let Some(id) = token.strip_prefix("repo=") {
            validate_id_token(id, "repository_id must be 1..=128 non-whitespace chars")?;
            repository_id = Some(id.to_owned());
            remaining = tail.trim_start();
        } else {
            break;
        }
    }
    if !remaining.contains(char::is_whitespace)
        && (remaining.starts_with("project=") || remaining.starts_with("repo="))
    {
        return Err(GatewayError::InvalidCommand(
            "task description must not be empty",
        ));
    }
    let description = remaining.trim();

    if description.is_empty() {
        return Err(GatewayError::InvalidCommand(
            "task description must not be empty",
        ));
    }
    if description.chars().count() > MAX_DESCRIPTION_LENGTH {
        return Err(GatewayError::InvalidCommand(
            "task description exceeds 5,000 characters",
        ));
    }
    if is_command_word(description) {
        return Err(GatewayError::InvalidCommand(
            "that looks like a command name, not a task. Use /status to list tasks, or /task <description of the work> to create one",
        ));
    }

    Ok(BotCommand::CreateTask {
        project_id,
        repository_id,
        description: description.to_owned(),
    })
}

/// A one-word description that is itself a command name (for example `/task status`)
/// is almost certainly a mistyped command, so it must not create a task.
fn is_command_word(description: &str) -> bool {
    const COMMAND_WORDS: &[&str] = &[
        "help", "start", "task", "project", "push", "status", "report", "ask", "explain", "ba",
        "cancel", "approve", "reject",
    ];
    if description.contains(char::is_whitespace) {
        return false;
    }
    let word = description.trim_start_matches('/').to_ascii_lowercase();
    COMMAND_WORDS.contains(&word.as_str())
}

fn parse_project_command(rest: &str) -> Result<BotCommand, GatewayError> {
    let Some((action, args)) = rest.split_once(char::is_whitespace) else {
        return Err(GatewayError::InvalidCommand(
            "usage: /project create [repo=<repository_id>] <name> | <goal> OR /project status <project-id>",
        ));
    };
    let args = args.trim();
    match action.to_ascii_lowercase().as_str() {
        "status" => Ok(BotCommand::ProjectStatus {
            project_id: parse_required_id(args, "usage: /project status <project-id>")?,
        }),
        "create" => {
            let Some((header, goal)) = args.split_once('|') else {
                return Err(GatewayError::InvalidCommand(
                    "usage: /project create [repo=<repository_id>] <name> | <goal>",
                ));
            };
            let header = header.trim();
            let (repository_id, name) = if let Some(after_repo) = header.strip_prefix("repo=") {
                let Some((repo, name)) = after_repo.split_once(char::is_whitespace) else {
                    return Err(GatewayError::InvalidCommand(
                        "project name is required after repo=<repository_id>",
                    ));
                };
                validate_id_token(repo, "repository_id must be 1..=128 non-whitespace chars")?;
                (Some(repo.to_owned()), name.trim())
            } else {
                (None, header)
            };
            let goal = goal.trim();
            if name.is_empty() || name.chars().count() > 120 {
                return Err(GatewayError::InvalidCommand(
                    "project name must be 1..=120 characters",
                ));
            }
            if goal.is_empty() || goal.chars().count() > MAX_DESCRIPTION_LENGTH {
                return Err(GatewayError::InvalidCommand(
                    "project goal must be 1..=5,000 characters",
                ));
            }
            Ok(BotCommand::CreateProject {
                repository_id,
                name: name.to_owned(),
                goal: goal.to_owned(),
            })
        }
        _ => Err(GatewayError::InvalidCommand(
            "project action must be create or status",
        )),
    }
}

fn parse_push_command(rest: &str) -> Result<BotCommand, GatewayError> {
    let Some((action, args)) = rest.split_once(char::is_whitespace) else {
        return Err(GatewayError::InvalidCommand(
            "usage: /push approve <request-id> OR /push reject <request-id> [reason]",
        ));
    };
    let args = args.trim();
    let approve = match action.to_ascii_lowercase().as_str() {
        "approve" => true,
        "reject" => false,
        _ => {
            return Err(GatewayError::InvalidCommand(
                "push action must be approve or reject",
            ));
        }
    };
    let (request_id, reason) = if approve {
        let request_id = parse_required_id(args, "usage: /push approve <request-id>")?;
        (request_id, None)
    } else {
        let (request_id, reason) = match args.split_once(char::is_whitespace) {
            Some((request_id, reason)) => (request_id, Some(reason.trim())),
            None => (args, None),
        };
        validate_id_token(request_id, "usage: /push reject <request-id> [reason]")?;
        let reason = match reason {
            Some(reason) if reason.chars().count() > MAX_REASON_LENGTH => {
                return Err(GatewayError::InvalidCommand(
                    "rejection reason exceeds 1,000 characters",
                ));
            }
            Some("") => None,
            Some(reason) => Some(reason.to_owned()),
            None => None,
        };
        (request_id.to_owned(), reason)
    };
    Ok(BotCommand::PushDecision {
        request_id,
        approve,
        reason,
    })
}

fn parse_approve_command(rest: &str) -> Result<BotCommand, GatewayError> {
    if rest.is_empty() {
        return Err(GatewayError::InvalidCommand(
            "usage: /approve <request-id> [tools=tool1,tool2]",
        ));
    }

    let mut parts = rest.split_whitespace();
    let request_id = parts
        .next()
        .ok_or(GatewayError::InvalidCommand("missing request_id"))?;
    validate_id_token(request_id, "request_id must be 1..=128 chars")?;

    let tools = match (parts.next(), parts.next()) {
        (None, _) => None,
        (Some(tools_arg), None) => {
            let Some(list_str) = tools_arg.strip_prefix("tools=") else {
                return Err(GatewayError::InvalidCommand(
                    "usage: /approve <request-id> [tools=tool1,tool2]",
                ));
            };
            let tools: Vec<String> = list_str
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect();
            if tools.is_empty() {
                return Err(GatewayError::InvalidCommand(
                    "tools= must specify at least one tool name",
                ));
            }
            for tool in &tools {
                if tool.contains('*') {
                    return Err(GatewayError::InvalidCommand(
                        "wildcards are not allowed in /approve",
                    ));
                }
                validate_id_token(tool, "invalid tool name in tools=")?;
            }
            Some(tools)
        }
        (Some(_), Some(_)) => {
            return Err(GatewayError::InvalidCommand(
                "usage: /approve <request-id> [tools=tool1,tool2]",
            ));
        }
    };

    Ok(BotCommand::Approve {
        request_id: request_id.to_owned(),
        tools,
    })
}

fn parse_reject_command(rest: &str) -> Result<BotCommand, GatewayError> {
    if rest.is_empty() {
        return Err(GatewayError::InvalidCommand(
            "usage: /reject <request-id> [reason]",
        ));
    }
    let (request_id, reason) = match rest.split_once(char::is_whitespace) {
        Some((id, reason)) => (id.trim(), Some(reason.trim())),
        None => (rest.trim(), None),
    };
    validate_id_token(request_id, "request_id must be 1..=128 chars")?;
    let reason = match reason {
        Some("") => None,
        Some(text) if text.chars().count() > MAX_REASON_LENGTH => {
            return Err(GatewayError::InvalidCommand(
                "rejection reason exceeds 1,000 characters",
            ));
        }
        Some(text) => Some(text.to_owned()),
        None => None,
    };

    Ok(BotCommand::Reject {
        request_id: request_id.to_owned(),
        reason,
    })
}

fn parse_ask_command(rest: &str) -> Result<BotCommand, GatewayError> {
    if rest.is_empty() {
        return Ok(BotCommand::Ask {
            question: DEFAULT_BA_OVERVIEW_QUESTION.to_owned(),
        });
    }
    if rest.chars().count() > MAX_ASK_QUESTION_LENGTH {
        return Err(GatewayError::InvalidCommand(
            "question exceeds 1,000 characters",
        ));
    }
    Ok(BotCommand::Ask {
        question: rest.to_owned(),
    })
}

fn parse_optional_id(
    rest: &str,
    usage_error: &'static str,
) -> Result<Option<String>, GatewayError> {
    if rest.is_empty() {
        return Ok(None);
    }
    let mut parts = rest.split_whitespace();
    let Some(id) = parts.next() else {
        return Ok(None);
    };
    if parts.next().is_some() {
        return Err(GatewayError::InvalidCommand(usage_error));
    }
    validate_id_token(id, usage_error)?;
    Ok(Some(id.to_owned()))
}

fn parse_required_id(rest: &str, usage_error: &'static str) -> Result<String, GatewayError> {
    parse_optional_id(rest, usage_error)?.ok_or(GatewayError::InvalidCommand(usage_error))
}

fn validate_id_token(value: &str, err: &'static str) -> Result<(), GatewayError> {
    if value.is_empty()
        || value.chars().count() > MAX_ID_LENGTH
        || value.contains(char::is_whitespace)
    {
        return Err(GatewayError::InvalidCommand(err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
            allowed_repositories: vec!["company/app".to_owned(), "company/docs".to_owned()],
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

    fn msg(chat_id: i64, user_id: i64, text: &str) -> IncomingTelegramMessage {
        IncomingTelegramMessage {
            update_id: 1,
            message_id: 2,
            chat_id,
            sender_user_id: user_id,
            text: text.to_owned(),
        }
    }

    #[test]
    fn rejects_unlisted_chat_and_user() {
        let config = test_config();
        assert_eq!(
            BotGateway::authorize_and_parse(&config, &msg(-9999, 30, "/status")),
            Err(GatewayError::UnauthorizedChat)
        );
        assert_eq!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 9999, "/status")),
            Err(GatewayError::UnauthorizedUser)
        );
    }

    #[test]
    fn task_with_only_a_command_word_is_rejected() {
        for text in [
            "/task status",
            "/task /status",
            "/task Report",
            "/task cancel",
        ] {
            assert!(
                matches!(parse_command(text), Err(GatewayError::InvalidCommand(_))),
                "{text} must not create a task"
            );
        }
        assert!(matches!(
            parse_command("/task status page shows wrong count"),
            Ok(BotCommand::CreateTask { .. })
        ));
        assert!(matches!(
            parse_command("/task Fix login"),
            Ok(BotCommand::CreateTask { .. })
        ));
    }

    #[test]
    fn viewer_cannot_create_or_cancel_tasks() {
        let config = test_config();
        assert!(matches!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 40, "/task Fix bug")),
            Err(GatewayError::InsufficientRole {
                required_role: "requester",
                command: "/task"
            })
        ));
        assert!(BotGateway::authorize_and_parse(&config, &msg(-1001, 40, "/status")).is_ok());
    }

    #[test]
    fn only_director_in_director_group_can_approve_or_reject() {
        let config = test_config();
        assert!(matches!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 30, "/approve req-1")),
            Err(GatewayError::InsufficientRole { .. })
        ));
        assert!(matches!(
            BotGateway::authorize_and_parse(&config, &msg(-1002, 10, "/approve req-1")),
            Err(GatewayError::InsufficientRole { .. })
        ));
        assert!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 10, "/approve req-1")).is_ok()
        );
    }

    #[test]
    fn ignores_casual_conversation() {
        let config = test_config();
        assert_eq!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 10, "yes, go ahead")),
            Err(GatewayError::NotACommand)
        );
    }

    #[test]
    fn parses_task_with_optional_repo_and_approve_subset() {
        let config = test_config();
        let created = BotGateway::authorize_and_parse(
            &config,
            &msg(-1001, 30, "/task@bot repo=company/docs Update README"),
        )
        .expect("valid task command");
        assert_eq!(
            created.command,
            BotCommand::CreateTask {
                project_id: None,
                repository_id: Some("company/docs".to_owned()),
                description: "Update README".to_owned(),
            }
        );

        let approved = BotGateway::authorize_and_parse(
            &config,
            &msg(
                -1001,
                10,
                "/approve req-42 tools=repositories.read_file,checks.run",
            ),
        )
        .expect("valid approve command");
        assert_eq!(
            approved.command,
            BotCommand::Approve {
                request_id: "req-42".to_owned(),
                tools: Some(vec![
                    "repositories.read_file".to_owned(),
                    "checks.run".to_owned()
                ]),
            }
        );
    }

    #[test]
    fn rejects_wildcard_in_approve_command() {
        let config = test_config();
        assert!(matches!(
            BotGateway::authorize_and_parse(&config, &msg(-1001, 10, "/approve req-42 tools=*")),
            Err(GatewayError::InvalidCommand(_))
        ));
    }

    #[test]
    fn community_chat_allows_ask_and_blocks_task_creation() {
        let config = test_config();
        let ask = BotGateway::authorize_and_parse(
            &config,
            &msg(-1003, 555_555, "/ask Repo đã làm được gì?"),
        )
        .expect("community user can /ask");
        assert_eq!(ask.actor_role, "community_viewer");
        assert_eq!(
            ask.command,
            BotCommand::Ask {
                question: "Repo đã làm được gì?".to_owned()
            }
        );

        let bare_ba = BotGateway::authorize_and_parse(&config, &msg(-1003, 555_555, "/ba"))
            .expect("community user can /ba");
        assert!(matches!(bare_ba.command, BotCommand::Ask { .. }));

        assert!(matches!(
            BotGateway::authorize_and_parse(&config, &msg(-1003, 555_555, "/task Inject")),
            Err(GatewayError::InsufficientRole {
                required_role: "requester",
                command: "/task"
            })
        ));
    }
}

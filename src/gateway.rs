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
        repository_id: Option<String>,
        description: String,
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
            | BotCommand::Report { .. }
            | BotCommand::Ask { .. } => {
                if !config.can_read_tasks(message.chat_id, message.sender_user_id) {
                    return Err(GatewayError::InsufficientRole {
                        required_role: "viewer",
                        command: command.name(),
                    });
                }
            }
            BotCommand::CreateTask { .. } | BotCommand::Cancel { .. } => {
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
        }

        Ok(AuthorizedCommand {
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
            "usage: /task [repo=<repository_id>] <description>",
        ));
    }

    let (repository_id, description) = if let Some(after_prefix) = rest.strip_prefix("repo=") {
        let Some((repo, desc)) = after_prefix.split_once(char::is_whitespace) else {
            return Err(GatewayError::InvalidCommand(
                "usage: /task repo=<repository_id> <description>",
            ));
        };
        validate_id_token(repo, "repository_id must be 1..=128 non-whitespace chars")?;
        (Some(repo.to_owned()), desc.trim())
    } else {
        (None, rest)
    };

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

    Ok(BotCommand::CreateTask {
        repository_id,
        description: description.to_owned(),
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

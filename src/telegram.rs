use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use reqwest::Client;
use serde::Deserialize;
use serde_json::json;

use crate::{
    gateway::IncomingTelegramMessage,
    orchestrator::{Orchestrator, OutboundReply},
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_POLL_TIMEOUT_SECONDS: u64 = 25;
const HTTP_TIMEOUT_BUFFER_SECONDS: u64 = 10;
const ERROR_BACKOFF_DURATION: Duration = Duration::from_secs(3);
const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4_000;

pub trait TelegramApi: Send + Sync {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u64,
    ) -> BoxFuture<'_, Result<Vec<TelegramUpdate>, TelegramError>>;

    fn send_message(&self, reply: &OutboundReply) -> BoxFuture<'_, Result<(), TelegramError>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelegramUpdate {
    Message(IncomingTelegramMessage),
    Ignored { update_id: i64 },
}

impl TelegramUpdate {
    pub fn update_id(&self) -> i64 {
        match self {
            Self::Message(msg) => msg.update_id,
            Self::Ignored { update_id } => *update_id,
        }
    }
}

#[derive(Clone)]
pub struct ReqwestTelegramClient {
    http: Client,
    base_url: String,
    bot_token: String,
}

impl std::fmt::Debug for ReqwestTelegramClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReqwestTelegramClient")
            .field("base_url", &self.base_url)
            .field("bot_token", &"[REDACTED]")
            .finish()
    }
}

impl ReqwestTelegramClient {
    pub fn new(bot_token: String) -> Result<Self, TelegramError> {
        Self::with_base_url("https://api.telegram.org".to_owned(), bot_token)
    }

    pub fn with_base_url(base_url: String, bot_token: String) -> Result<Self, TelegramError> {
        let trimmed_token = bot_token.trim();
        if trimmed_token.is_empty() {
            return Err(TelegramError::InvalidConfig(
                "TELEGRAM_BOT_TOKEN must not be empty",
            ));
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(
                DEFAULT_POLL_TIMEOUT_SECONDS + HTTP_TIMEOUT_BUFFER_SECONDS,
            ))
            .build()
            .map_err(|error| {
                TelegramError::Transport(sanitize_error(&error.to_string(), trimmed_token))
            })?;

        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            bot_token: trimmed_token.to_owned(),
        })
    }

    fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, self.bot_token, method)
    }
}

impl TelegramApi for ReqwestTelegramClient {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u64,
    ) -> BoxFuture<'_, Result<Vec<TelegramUpdate>, TelegramError>> {
        Box::pin(async move {
            let mut body = json!({
                "timeout": timeout_seconds,
                "allowed_updates": ["message"]
            });
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
            }

            let response = self
                .http
                .post(self.endpoint("getUpdates"))
                .json(&body)
                .send()
                .await
                .map_err(|error| {
                    TelegramError::Transport(sanitize_error(&error.to_string(), &self.bot_token))
                })?;

            let status = response.status();
            let payload: TelegramApiResponse<Vec<RawUpdate>> =
                response.json().await.map_err(|error| {
                    TelegramError::InvalidResponse(sanitize_error(
                        &error.to_string(),
                        &self.bot_token,
                    ))
                })?;

            if !status.is_success() || !payload.ok {
                return Err(TelegramError::ApiRejected(
                    payload
                        .description
                        .unwrap_or_else(|| format!("HTTP {status}")),
                ));
            }

            let updates = payload
                .result
                .unwrap_or_default()
                .into_iter()
                .map(map_raw_update)
                .collect();
            Ok(updates)
        })
    }

    fn send_message(&self, reply: &OutboundReply) -> BoxFuture<'_, Result<(), TelegramError>> {
        let reply = reply.clone();
        Box::pin(async move {
            let safe_text = truncate_telegram_text(&reply.text);
            let mut body = json!({
                "chat_id": reply.chat_id,
                "text": safe_text,
            });
            if let Some(reply_to_message_id) = reply.reply_to_message_id {
                body["reply_to_message_id"] = json!(reply_to_message_id);
            }

            let response = self
                .http
                .post(self.endpoint("sendMessage"))
                .json(&body)
                .send()
                .await
                .map_err(|error| {
                    TelegramError::Transport(sanitize_error(&error.to_string(), &self.bot_token))
                })?;

            let status = response.status();
            let payload: TelegramApiResponse<serde_json::Value> =
                response.json().await.map_err(|error| {
                    TelegramError::InvalidResponse(sanitize_error(
                        &error.to_string(),
                        &self.bot_token,
                    ))
                })?;

            if !status.is_success() || !payload.ok {
                return Err(TelegramError::ApiRejected(
                    payload
                        .description
                        .unwrap_or_else(|| format!("HTTP {status}")),
                ));
            }
            Ok(())
        })
    }
}

pub struct TelegramBotRunner<A: TelegramApi> {
    api: Arc<A>,
    orchestrator: Arc<Orchestrator>,
    poll_timeout_seconds: u64,
}

impl<A: TelegramApi> TelegramBotRunner<A> {
    pub fn new(api: Arc<A>, orchestrator: Arc<Orchestrator>) -> Self {
        Self {
            api,
            orchestrator,
            poll_timeout_seconds: DEFAULT_POLL_TIMEOUT_SECONDS,
        }
    }

    pub async fn poll_once(&self, offset: &mut Option<i64>) -> Result<usize, TelegramError> {
        let updates = self
            .api
            .get_updates(*offset, self.poll_timeout_seconds)
            .await?;
        let count = updates.len();

        for update in updates {
            let next_offset = update.update_id().saturating_add(1);
            *offset = Some(next_offset);

            if let TelegramUpdate::Message(message) = update
                && let Some(reply) = self.orchestrator.handle_message(&message).await
                && let Err(error) = self.api.send_message(&reply).await
            {
                eprintln!(
                    "Failed to deliver Telegram reply to chat {}: {error}",
                    reply.chat_id
                );
            }
        }

        match self
            .orchestrator
            .pending_scope_extension_notifications()
            .await
        {
            Ok(requests) => {
                for notification in requests {
                    let reply = OutboundReply {
                        chat_id: notification.chat_id,
                        reply_to_message_id: None,
                        text: Orchestrator::format_scope_extension_prompt(&notification.request),
                    };
                    match self.api.send_message(&reply).await {
                        Ok(()) => {
                            if let Err(error) = self
                                .orchestrator
                                .mark_scope_extension_notification_sent(
                                    &notification.tenant_id,
                                    &notification.request.request_id,
                                )
                                .await
                            {
                                eprintln!(
                                    "Could not mark scope request notification as sent: {error}"
                                );
                            }
                        }
                        Err(error) => eprintln!(
                            "Failed to deliver scope request {} to director chat: {error}",
                            notification.request.request_id
                        ),
                    }
                }
            }
            Err(error) => eprintln!("Could not load pending scope request notifications: {error}"),
        }

        match self.orchestrator.pending_push_request_notifications().await {
            Ok(requests) => {
                for request in requests {
                    let reply = OutboundReply {
                        chat_id: request.chat_id,
                        reply_to_message_id: None,
                        text: Orchestrator::format_push_request_prompt(&request.request),
                    };
                    match self.api.send_message(&reply).await {
                        Ok(()) => {
                            if let Err(error) = self
                                .orchestrator
                                .mark_push_request_notification_sent(
                                    &request.tenant_id,
                                    &request.request.request_id,
                                )
                                .await
                            {
                                eprintln!(
                                    "Could not mark push request notification as sent: {error}"
                                );
                            }
                        }
                        Err(error) => eprintln!(
                            "Failed to deliver push request {} to director chat: {error}",
                            request.request.request_id
                        ),
                    }
                }
            }
            Err(error) => eprintln!("Could not load pending push request notifications: {error}"),
        }

        Ok(count)
    }

    pub async fn run_until_shutdown<F>(&self, shutdown: F)
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut offset: Option<i64> = None;

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    eprintln!("Telegram orchestrator shutting down");
                    break;
                }
                result = self.poll_once(&mut offset) => {
                    if let Err(error) = result {
                        eprintln!("Telegram polling error: {error}");
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(ERROR_BACKOFF_DURATION) => {}
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TelegramError {
    InvalidConfig(&'static str),
    Transport(String),
    InvalidResponse(String),
    ApiRejected(String),
}

impl std::fmt::Display for TelegramError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(message) => formatter.write_str(message),
            Self::Transport(message) => {
                write!(formatter, "Telegram HTTP transport error: {message}")
            }
            Self::InvalidResponse(message) => {
                write!(formatter, "invalid Telegram API response: {message}")
            }
            Self::ApiRejected(message) => {
                write!(formatter, "Telegram API rejected request: {message}")
            }
        }
    }
}

impl std::error::Error for TelegramError {}

#[derive(Deserialize)]
struct TelegramApiResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct RawUpdate {
    update_id: i64,
    message: Option<RawMessage>,
}

#[derive(Deserialize)]
struct RawMessage {
    message_id: i64,
    chat: RawChat,
    from: Option<RawUser>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct RawChat {
    id: i64,
}

#[derive(Deserialize)]
struct RawUser {
    id: i64,
}

fn map_raw_update(raw: RawUpdate) -> TelegramUpdate {
    let update_id = raw.update_id;
    let Some(message) = raw.message else {
        return TelegramUpdate::Ignored { update_id };
    };
    let (Some(from), Some(text)) = (message.from, message.text) else {
        return TelegramUpdate::Ignored { update_id };
    };

    TelegramUpdate::Message(IncomingTelegramMessage {
        update_id,
        message_id: message.message_id,
        chat_id: message.chat.id,
        sender_user_id: from.id,
        text,
    })
}

fn sanitize_error(message: &str, token: &str) -> String {
    if token.is_empty() {
        message.to_owned()
    } else {
        message.replace(token, "[REDACTED]")
    }
}

fn truncate_telegram_text(text: &str) -> String {
    if text.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(TELEGRAM_MAX_MESSAGE_CHARS - 16).collect();
    out.push_str("\n... [truncated]");
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{
        bot_config::{
            BotConfig, DEFAULT_ASK_COOLDOWN_SECONDS, DEFAULT_GEMINI_MODEL,
            DEFAULT_SCOPE_EXTENSION_TTL_SECONDS, DEFAULT_SCOPE_REQUEST_TTL_SECONDS,
            DEFAULT_TASK_TTL_SECONDS,
        },
        storage::TaskStore,
    };

    struct MockTelegramApi {
        incoming: Mutex<Vec<TelegramUpdate>>,
        sent: Mutex<Vec<OutboundReply>>,
    }

    impl MockTelegramApi {
        fn new(updates: Vec<TelegramUpdate>) -> Self {
            Self {
                incoming: Mutex::new(updates),
                sent: Mutex::new(Vec::new()),
            }
        }
    }

    impl TelegramApi for MockTelegramApi {
        fn get_updates(
            &self,
            _offset: Option<i64>,
            _timeout_seconds: u64,
        ) -> BoxFuture<'_, Result<Vec<TelegramUpdate>, TelegramError>> {
            Box::pin(async move {
                let mut guard = self.incoming.lock().expect("lock incoming");
                let drained = guard.drain(..).collect();
                Ok(drained)
            })
        }

        fn send_message(&self, reply: &OutboundReply) -> BoxFuture<'_, Result<(), TelegramError>> {
            let reply = reply.clone();
            Box::pin(async move {
                self.sent.lock().expect("lock sent").push(reply);
                Ok(())
            })
        }
    }

    fn test_config() -> BotConfig {
        BotConfig {
            schema_version: 1,
            tenants: Vec::new(),
            allowed_chat_ids: vec![-1001],
            community_chat_ids: vec![],
            director_chat_id: -1001,
            director_user_id: 10,
            approver_user_ids: vec![],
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

    #[test]
    fn redacts_bot_token_from_errors_and_debug() {
        let client = ReqwestTelegramClient::new("123456:SECRET_TOKEN".to_owned()).expect("client");
        let debug_text = format!("{client:?}");
        assert!(!debug_text.contains("SECRET_TOKEN"));
        assert!(debug_text.contains("[REDACTED]"));

        let sanitized = sanitize_error(
            "request failed for https://api.telegram.org/bot123456:SECRET_TOKEN/getUpdates",
            "123456:SECRET_TOKEN",
        );
        assert!(!sanitized.contains("SECRET_TOKEN"));
        assert!(sanitized.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn runner_processes_updates_advances_offset_and_sends_replies() {
        let store = TaskStore::open_in_memory().await.expect("open db");
        let orchestrator =
            Arc::new(Orchestrator::new(test_config(), store).expect("init orchestrator"));
        let api = Arc::new(MockTelegramApi::new(vec![
            TelegramUpdate::Ignored { update_id: 10 },
            TelegramUpdate::Message(IncomingTelegramMessage {
                update_id: 11,
                message_id: 50,
                chat_id: -1001,
                sender_user_id: 30,
                text: "/task Implement health check".to_owned(),
            }),
            TelegramUpdate::Message(IncomingTelegramMessage {
                update_id: 12,
                message_id: 51,
                chat_id: -1001,
                sender_user_id: 40,
                text: "/status".to_owned(),
            }),
        ]));

        let runner = TelegramBotRunner::new(Arc::clone(&api), orchestrator);
        let mut offset = None;
        let count = runner.poll_once(&mut offset).await.expect("poll updates");

        assert_eq!(count, 3);
        assert_eq!(offset, Some(13));
        let sent = api.sent.lock().expect("lock sent");
        assert_eq!(sent.len(), 2);
        assert!(sent[0].text.contains("Task created"));
        assert!(sent[1].text.contains("Tasks (showing 1):"));
    }
}

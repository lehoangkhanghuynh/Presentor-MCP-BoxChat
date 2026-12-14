use std::{env, error::Error, io, path::PathBuf, process, sync::Arc};

use presentor_mcp_boxchat::{
    ai_explainer::{BaAgent, GeminiBaAgent},
    bot_config::BotConfig,
    github::{GitHubAdapter, askpass_response},
    orchestrator::Orchestrator,
    storage::{TaskStore, database_path_from},
    telegram::{ReqwestTelegramClient, TelegramBotRunner},
};

#[tokio::main]
async fn main() {
    if handle_git_askpass() {
        return;
    }
    if let Err(error) = run().await {
        eprintln!("Telegram orchestrator failed: {error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let config_path = bot_config_path_from(env::args_os().skip(1))?;
    let config = BotConfig::load(&config_path)?;
    let bot_token = env::var("TELEGRAM_BOT_TOKEN").map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "TELEGRAM_BOT_TOKEN environment variable is required",
        )
    })?;
    let telegram_client = Arc::new(ReqwestTelegramClient::new(bot_token)?);
    let database_path = database_path_from(env::var_os("PRESENTOR_MCP_DATABASE_PATH"))?;
    let store = TaskStore::open(&database_path).await?;

    let mut orchestrator = Orchestrator::new(config.clone(), store)?;
    if let Some(github) = GitHubAdapter::from_env()? {
        eprintln!("GitHub push approval integration enabled");
        orchestrator = orchestrator.with_github_adapter(Arc::new(github));
    } else {
        eprintln!("GITHUB_TOKEN not set; approved GitHub pushes are disabled");
    }
    match env::var("GEMINI_API_KEY") {
        Ok(api_key) if !api_key.trim().is_empty() => {
            let ba_agent = GeminiBaAgent::new(config.gemini_model.clone(), api_key)?;
            eprintln!("BA Agent enabled with Gemini model {}", config.gemini_model);
            orchestrator = orchestrator.with_ba_agent(Arc::new(ba_agent) as Arc<dyn BaAgent>);
        }
        _ => {
            eprintln!("GEMINI_API_KEY not set; /ask BA Agent is disabled");
        }
    }

    let runner = TelegramBotRunner::new(telegram_client, Arc::new(orchestrator));

    eprintln!("Starting Telegram Bot & Orchestrator");
    runner
        .run_until_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    Ok(())
}

fn handle_git_askpass() -> bool {
    if env::var("PRESENTOR_GIT_ASKPASS").as_deref() != Ok("1") {
        return false;
    }
    let prompt = env::args_os()
        .nth(1)
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    if !prompt.to_ascii_lowercase().contains("github.com") {
        return false;
    }
    let token = env::var("GITHUB_TOKEN").unwrap_or_default();
    if token.is_empty() {
        return false;
    }
    let response = askpass_response(&prompt, &token);
    if response.is_empty() {
        return false;
    }
    println!("{response}");
    true
}

fn bot_config_path_from(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<PathBuf, io::Error> {
    let mut args = args.into_iter();
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--config" => Ok(path.into()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: orchestrator --config <bot-config.json>",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_config_argument() {
        let error = bot_config_path_from([]).expect_err("missing args must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn reads_config_argument() {
        let path = bot_config_path_from(["--config".into(), "bot-config.json".into()])
            .expect("valid args");
        assert_eq!(path, PathBuf::from("bot-config.json"));
    }
}

use std::{
    env,
    error::Error,
    ffi::OsString,
    io,
    path::PathBuf,
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use presentor_mcp_boxchat::{context::TaskContext, server::TaskServer, storage::TaskStore};
use rmcp::{ServiceExt, transport::stdio};

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("MCP server failed: {error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let context_path = task_context_path()?;
    let context = TaskContext::load(&context_path)?;
    let now = current_unix_time()?;
    let context = context.validate_at(now)?;
    let database_path = database_path_from(env::var_os("PRESENTOR_MCP_DATABASE_PATH"))?;
    let store = TaskStore::open(&database_path).await?;

    eprintln!("Starting task-scoped MCP server");

    let service = TaskServer::new(context, store)
        .await?
        .serve(stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

fn task_context_path() -> Result<PathBuf, io::Error> {
    task_context_path_from(env::args_os().skip(1))
}

fn task_context_path_from(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<PathBuf, io::Error> {
    let mut args = args.into_iter();
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--task-context" => Ok(path.into()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: presentor_mcp_boxchat --task-context <trusted-context.json>",
        )),
    }
}

fn database_path_from(value: Option<OsString>) -> Result<PathBuf, io::Error> {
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

    #[test]
    fn requires_exactly_one_task_context_argument() {
        let error = task_context_path_from([]).expect_err("missing arguments must fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn reads_the_task_context_argument() {
        let path = task_context_path_from(["--task-context".into(), "task-context.json".into()])
            .expect("valid arguments must provide a path");

        assert_eq!(path, PathBuf::from("task-context.json"));
    }

    #[test]
    fn defaults_the_database_to_a_local_data_directory() {
        let path = database_path_from(None).expect("default database path is valid");

        assert_eq!(path, PathBuf::from("data").join("task-state.sqlite3"));
    }

    #[test]
    fn rejects_an_empty_database_path() {
        let error = database_path_from(Some(OsString::new()))
            .expect_err("an empty database path must fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

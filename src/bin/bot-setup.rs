use std::{error::Error, fs, net::SocketAddr, path::PathBuf, process, sync::Arc};

use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use tokio::net::TcpListener;

const ADDRESS: &str = "127.0.0.1:8765";
const PAGE: &str = include_str!("../../bot_setup.html");

#[derive(Clone)]
struct AppState {
    config_path: PathBuf,
    csrf_token: Arc<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupForm {
    csrf_token: String,
    group_chat_id: i64,
    telegram_user_id: i64,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("Local bot setup failed: {error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let config_path = std::env::current_dir()?.join("bot-config.local.json");
    let state = AppState {
        config_path,
        csrf_token: Arc::new(new_csrf_token().map_err(|_| "failed to create local setup token")?),
    };
    let app = Router::new()
        .route("/", get(index))
        .route("/save", post(save))
        .layer(DefaultBodyLimit::max(2 * 1024))
        .with_state(state);
    let address: SocketAddr = ADDRESS.parse()?;
    let listener = TcpListener::bind(address).await?;
    eprintln!("Local bot setup is available at http://{ADDRESS}");
    axum::serve(listener, app).await?;
    Ok(())
}

fn new_csrf_token() -> Result<String, ring::error::Unspecified> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new().fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

async fn index(State(state): State<AppState>) -> Response {
    let page = PAGE.replace("{{CSRF_TOKEN}}", state.csrf_token.as_str());
    secure_response(StatusCode::OK, Html(page))
}

async fn save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    if !is_loopback_host(&headers) {
        return secure_response(
            StatusCode::FORBIDDEN,
            Html(
                "<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><title>Địa chỉ không hợp lệ</title><p>Hãy mở đúng địa chỉ http://127.0.0.1:8765.</p></html>",
            ),
        );
    }
    if form.csrf_token != *state.csrf_token {
        return secure_response(
            StatusCode::FORBIDDEN,
            Html(
                "<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><title>Trang setup đã cũ</title><p>Mã bảo vệ không khớp. Tải lại http://127.0.0.1:8765 rồi thử lại.</p></html>",
            ),
        );
    }
    if form.group_chat_id == 0 || form.telegram_user_id <= 0 {
        return secure_response(
            StatusCode::BAD_REQUEST,
            Html(
                "<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><title>ID không hợp lệ</title><p>Chat ID phải khác 0 và Telegram user ID phải là số dương.</p><p><a href=\"/\">Quay lại</a></p></html>",
            ),
        );
    }

    match write_config(
        &state.config_path,
        form.group_chat_id,
        form.telegram_user_id,
    ) {
        Ok(()) => secure_response(
            StatusCode::OK,
            Html(
                "<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Đã lưu cấu hình</title><h1>Đã lưu cấu hình Telegram</h1><p>File bot-config.local.json đã cập nhật. Token không được lưu trong file này.</p><p>Đóng tiến trình setup, đặt TELEGRAM_BOT_TOKEN trong PowerShell rồi chạy bot.</p></html>",
            ),
        ),
        Err(_) => secure_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(
                "<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><title>Không lưu được</title><p>Không thể lưu bot-config.local.json. Kiểm tra quyền ghi và cấu hình hiện tại.</p><p><a href=\"/\">Quay lại</a></p></html>",
            ),
        ),
    }
}

fn is_loopback_host(headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    matches!(host, "127.0.0.1:8765" | "localhost:8765")
}

fn secure_response(status: StatusCode, body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
            .parse()
            .expect("static header"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().expect("static header"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        "DENY".parse().expect("static header"),
    );
    response
}

fn write_config(
    path: &PathBuf,
    group_chat_id: i64,
    telegram_user_id: i64,
) -> Result<(), Box<dyn Error>> {
    let source = fs::read_to_string(path)?;
    let mut value: serde_json::Value = serde_json::from_str(&source)?;
    let object = value
        .as_object_mut()
        .ok_or("config must be a JSON object")?;
    object.insert(
        "allowed_chat_ids".to_owned(),
        serde_json::json!([group_chat_id]),
    );
    object.insert("community_chat_ids".to_owned(), serde_json::json!([]));
    object.insert(
        "director_chat_id".to_owned(),
        serde_json::json!(group_chat_id),
    );
    object.insert(
        "director_user_id".to_owned(),
        serde_json::json!(telegram_user_id),
    );
    object.insert(
        "approver_user_ids".to_owned(),
        serde_json::json!([telegram_user_id]),
    );
    object.insert(
        "requester_user_ids".to_owned(),
        serde_json::json!([telegram_user_id]),
    );
    object.insert("viewer_user_ids".to_owned(), serde_json::json!([]));

    let config: presentor_mcp_boxchat::bot_config::BotConfig = serde_json::from_value(value)?;
    config.validate()?;
    let serialized = serde_json::to_vec_pretty(&config)?;
    let temporary_path = path.with_extension("local.json.tmp");
    fs::write(&temporary_path, serialized)?;
    fs::rename(temporary_path, path)?;
    Ok(())
}

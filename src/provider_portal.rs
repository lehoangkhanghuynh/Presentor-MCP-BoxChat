use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Form, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use tokio_rusqlite::{Connection, OptionalExtension, params, rusqlite};
use zeroize::{Zeroize, Zeroizing};

const MAX_TENANT_ID_LENGTH: usize = 64;
const MAX_API_KEY_LENGTH: usize = 4_096;
const MAX_MODEL_LENGTH: usize = 128;
const MAX_INVITE_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
const HTML_PAGE: &str = include_str!("provider_portal.html");

#[derive(Clone)]
pub struct ProviderPortal {
    connection: Connection,
    encryption_key: Arc<Zeroizing<[u8; 32]>>,
}

pub struct ProviderCredential {
    pub tenant_id: String,
    pub provider: ProviderId,
    pub model: String,
    pub api_key: Zeroizing<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Openai,
    Gemini,
    Anthropic,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Anthropic => "anthropic",
        }
    }
}

impl ProviderPortal {
    pub async fn open(database_path: &Path, encryption_key: [u8; 32]) -> Result<Self, PortalError> {
        if let Some(parent) = database_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|_| PortalError::Database)?;
        }
        let connection = Connection::open(database_path)
            .await
            .map_err(|_| PortalError::Database)?;
        connection
            .call(|connection| -> rusqlite::Result<()> {
                connection.execute_batch(
                    r#"
                    PRAGMA page_size = 4096;
                    PRAGMA max_page_count = 8192;
                    PRAGMA journal_mode = WAL;
                    PRAGMA secure_delete = ON;
                    CREATE TABLE IF NOT EXISTS provider_portal_invites (
                        token_hash BLOB PRIMARY KEY NOT NULL,
                        tenant_id TEXT NOT NULL,
                        expires_at_unix INTEGER NOT NULL CHECK (expires_at_unix >= 0),
                        used_at_unix INTEGER
                    );
                    CREATE INDEX IF NOT EXISTS idx_provider_invites_tenant_expiry
                        ON provider_portal_invites(tenant_id, expires_at_unix);
                    CREATE TABLE IF NOT EXISTS provider_credentials (
                        tenant_id TEXT NOT NULL,
                        provider TEXT NOT NULL CHECK (provider IN ('openai', 'gemini', 'anthropic')),
                        model TEXT NOT NULL,
                        key_nonce BLOB NOT NULL,
                        key_ciphertext BLOB NOT NULL,
                        updated_at_unix INTEGER NOT NULL CHECK (updated_at_unix >= 0),
                        PRIMARY KEY (tenant_id, provider)
                    );
                    "#,
                )?;
                Ok(())
            })
            .await
            .map_err(|_| PortalError::Database)?;
        restrict_database_permissions(database_path)?;

        Ok(Self {
            connection,
            encryption_key: Arc::new(Zeroizing::new(encryption_key)),
        })
    }

    pub async fn create_invite(
        &self,
        tenant_id: &str,
        ttl_seconds: u64,
    ) -> Result<String, PortalError> {
        validate_tenant_id(tenant_id)?;
        if ttl_seconds == 0 || ttl_seconds > MAX_INVITE_TTL_SECONDS {
            return Err(PortalError::InvalidInput);
        }
        let now = i64::try_from(current_unix_time()?).map_err(|_| PortalError::Clock)?;
        let expires_at = now
            .checked_add(i64::try_from(ttl_seconds).map_err(|_| PortalError::InvalidInput)?)
            .ok_or(PortalError::InvalidInput)?;
        let mut random = [0_u8; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| PortalError::Crypto)?;
        let invite = encode_hex(&random);
        let normalized_invite = Zeroizing::new(invite.to_ascii_lowercase());
        let token_hash = digest(&SHA256, normalized_invite.as_bytes())
            .as_ref()
            .to_vec();
        let tenant_id = tenant_id.to_owned();
        self.connection
            .call(move |connection| {
                let transaction = connection.transaction()?;
                transaction.execute(
                    "DELETE FROM provider_portal_invites WHERE used_at_unix IS NOT NULL OR expires_at_unix <= ?1",
                    [now],
                )?;
                let invite_count: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM provider_portal_invites WHERE tenant_id = ?1",
                    [&tenant_id],
                    |row| row.get(0),
                )?;
                let total_invites: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM provider_portal_invites",
                    [],
                    |row| row.get(0),
                )?;
                if invite_count >= 20 || total_invites >= 10_000 {
                    return Err(rusqlite::Error::ExecuteReturnedResults);
                }
                transaction.execute(
                    "INSERT INTO provider_portal_invites (token_hash, tenant_id, expires_at_unix) VALUES (?1, ?2, ?3)",
                    params![token_hash, tenant_id, expires_at],
                )?;
                transaction.commit()
            })
            .await
            .map_err(|_| PortalError::Database)?;
        Ok(invite)
    }

    pub async fn save_credential(
        &self,
        invite: &str,
        provider: ProviderId,
        model: &str,
        api_key: &str,
    ) -> Result<(), PortalError> {
        validate_invite(invite)?;
        let model = model.trim();
        let api_key = api_key.trim();
        if model.is_empty()
            || model.chars().count() > MAX_MODEL_LENGTH
            || model.chars().any(char::is_control)
            || api_key.is_empty()
            || api_key.len() > MAX_API_KEY_LENGTH
            || api_key.chars().any(char::is_control)
        {
            return Err(PortalError::InvalidInput);
        }

        let normalized_invite = Zeroizing::new(invite.to_ascii_lowercase());
        let token_hash = digest(&SHA256, normalized_invite.as_bytes())
            .as_ref()
            .to_vec();
        let lookup_hash = token_hash.clone();
        let now = i64::try_from(current_unix_time()?).map_err(|_| PortalError::Clock)?;
        let invite_row = self
            .connection
            .call(move |connection| {
                connection
                    .query_row(
                        "SELECT tenant_id, expires_at_unix, used_at_unix FROM provider_portal_invites WHERE token_hash = ?1",
                        [lookup_hash],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, Option<i64>>(2)?,
                            ))
                        },
                    )
                    .optional()
            })
            .await
            .map_err(|_| PortalError::Database)?
            .filter(|(_, expires_at, used_at)| *expires_at > now && used_at.is_none())
            .ok_or(PortalError::InvalidInvite)?;

        let (tenant_id, _, _) = invite_row;
        let model = model.to_owned();
        let provider_name = provider.as_str().to_owned();
        let (nonce, ciphertext) = encrypt_key(
            &self.encryption_key,
            &tenant_id,
            &provider_name,
            &model,
            api_key.as_bytes(),
        )?;
        let key_ciphertext = ciphertext;
        let key_nonce = nonce.to_vec();
        let changed = self
            .connection
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let used = transaction.execute(
                    "UPDATE provider_portal_invites SET used_at_unix = ?1 WHERE token_hash = ?2 AND used_at_unix IS NULL AND expires_at_unix > ?1",
                    params![now, token_hash],
                )?;
                if used != 1 {
                    transaction.rollback()?;
                    return Ok(false);
                }
                let credential_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM provider_credentials WHERE tenant_id = ?1 AND provider = ?2)",
                    params![tenant_id, provider_name],
                    |row| row.get(0),
                )?;
                if !credential_exists {
                    let credential_count: i64 = transaction.query_row(
                        "SELECT COUNT(*) FROM provider_credentials",
                        [],
                        |row| row.get(0),
                    )?;
                    if credential_count >= 5_000 {
                        return Err(rusqlite::Error::ExecuteReturnedResults);
                    }
                }
                transaction.execute(
                    r#"
                    INSERT INTO provider_credentials
                        (tenant_id, provider, model, key_nonce, key_ciphertext, updated_at_unix)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                    ON CONFLICT(tenant_id, provider) DO UPDATE SET
                        model = excluded.model,
                        key_nonce = excluded.key_nonce,
                        key_ciphertext = excluded.key_ciphertext,
                        updated_at_unix = excluded.updated_at_unix
                    "#,
                    params![tenant_id, provider_name, model, key_nonce, key_ciphertext, now],
                )?;
                transaction.commit()?;
                Ok(true)
            })
            .await
            .map_err(|_| PortalError::Database)?;
        if changed {
            Ok(())
        } else {
            Err(PortalError::InvalidInvite)
        }
    }

    pub async fn credential(
        &self,
        tenant_id: &str,
        provider: ProviderId,
    ) -> Result<Option<ProviderCredential>, PortalError> {
        validate_tenant_id(tenant_id)?;
        let tenant_id_owned = tenant_id.to_owned();
        let provider_name = provider.as_str().to_owned();
        let lookup_tenant_id = tenant_id_owned.clone();
        let lookup_provider = provider_name.clone();
        let stored = self
            .connection
            .call(move |connection| {
                connection
                    .query_row(
                        "SELECT model, key_nonce, key_ciphertext FROM provider_credentials WHERE tenant_id = ?1 AND provider = ?2",
                        params![lookup_tenant_id, lookup_provider],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Vec<u8>>(1)?,
                                row.get::<_, Vec<u8>>(2)?,
                            ))
                        },
                    )
                    .optional()
            })
            .await
            .map_err(|_| PortalError::Database)?;
        let Some((model, nonce, ciphertext)) = stored else {
            return Ok(None);
        };
        let api_key = decrypt_key(
            &self.encryption_key,
            &tenant_id_owned,
            &provider_name,
            &model,
            &nonce,
            ciphertext,
        )?;
        Ok(Some(ProviderCredential {
            tenant_id: tenant_id_owned,
            provider,
            model,
            api_key: Zeroizing::new(api_key),
        }))
    }
}

pub async fn serve_https(
    portal: ProviderPortal,
    bind_address: SocketAddr,
    certificate_path: &Path,
    private_key_path: &Path,
) -> Result<(), PortalError> {
    if !bind_address.ip().is_loopback()
        && std::env::var("PRESENTOR_PROVIDER_ALLOW_PUBLIC_BIND")
            .ok()
            .as_deref()
            != Some("true")
    {
        return Err(PortalError::PublicBindingDisabled);
    }
    let tls =
        axum_server::tls_rustls::RustlsConfig::from_pem_file(certificate_path, private_key_path)
            .await
            .map_err(|_| PortalError::TlsConfiguration)?;
    let app = Router::new()
        .route("/", get(index))
        .route("/api/credentials", post(register_credential))
        .layer(DefaultBodyLimit::max(8 * 1024))
        .layer(middleware::from_fn(security_headers))
        .with_state(portal);
    axum_server::bind_rustls(bind_address, tls)
        .serve(app.into_make_service())
        .await
        .map_err(|_| PortalError::Server)
}

async fn index() -> Html<&'static str> {
    Html(HTML_PAGE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialSubmission {
    invite_code: String,
    provider: ProviderId,
    model: String,
    api_key: String,
}

async fn register_credential(
    State(portal): State<ProviderPortal>,
    Form(mut submission): Form<CredentialSubmission>,
) -> Response {
    let result = portal
        .save_credential(
            &submission.invite_code,
            submission.provider,
            &submission.model,
            &submission.api_key,
        )
        .await;
    submission.invite_code.zeroize();
    submission.api_key.zeroize();
    match result {
        Ok(()) => (
            StatusCode::CREATED,
            Html("<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Đã lưu</title><p>Đã lưu kết nối. Mã thiết lập đã được sử dụng.</p></html>"),
        )
            .into_response(),
        Err(PortalError::InvalidInvite) => (
            StatusCode::UNAUTHORIZED,
            Html("<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Mã không hợp lệ</title><p>Mã thiết lập không hợp lệ, đã hết hạn hoặc đã được dùng.</p></html>"),
        )
            .into_response(),
        Err(PortalError::InvalidInput) => (
            StatusCode::BAD_REQUEST,
            Html("<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Thông tin không hợp lệ</title><p>Kiểm tra provider, model và API key.</p></html>"),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("<!doctype html><html lang=\"vi\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>Lỗi</title><p>Không thể lưu kết nối.</p></html>"),
        )
            .into_response(),
    }
}

async fn security_headers(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );
    response
}

fn encrypt_key(
    master_key: &[u8; 32],
    tenant_id: &str,
    provider: &str,
    model: &str,
    plaintext: &[u8],
) -> Result<([u8; 12], Vec<u8>), PortalError> {
    let unbound = UnboundKey::new(&AES_256_GCM, master_key).map_err(|_| PortalError::Crypto)?;
    let key = LessSafeKey::new(unbound);
    let mut nonce = [0_u8; 12];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| PortalError::Crypto)?;
    let mut ciphertext = plaintext.to_vec();
    let aad = credential_aad(tenant_id, provider, model);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad.as_slice()),
        &mut ciphertext,
    )
    .map_err(|_| PortalError::Crypto)?;
    Ok((nonce, ciphertext))
}

fn decrypt_key(
    master_key: &[u8; 32],
    tenant_id: &str,
    provider: &str,
    model: &str,
    nonce: &[u8],
    mut ciphertext: Vec<u8>,
) -> Result<String, PortalError> {
    let nonce: [u8; 12] = nonce.try_into().map_err(|_| PortalError::Crypto)?;
    let unbound = UnboundKey::new(&AES_256_GCM, master_key).map_err(|_| PortalError::Crypto)?;
    let key = LessSafeKey::new(unbound);
    let aad = credential_aad(tenant_id, provider, model);
    let plaintext_length = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_slice()),
            &mut ciphertext,
        )
        .map_err(|_| PortalError::Crypto)?
        .len();
    ciphertext.truncate(plaintext_length);
    String::from_utf8(ciphertext).map_err(|_| PortalError::Crypto)
}

fn credential_aad(tenant_id: &str, provider: &str, model: &str) -> Vec<u8> {
    format!("presentor-provider-key-v1\0{tenant_id}\0{provider}\0{model}").into_bytes()
}

#[cfg(unix)]
fn restrict_database_permissions(database_path: &Path) -> Result<(), PortalError> {
    use std::os::unix::fs::PermissionsExt;

    for path in [
        database_path.to_owned(),
        PathBuf::from(format!("{}-wal", database_path.display())),
        PathBuf::from(format!("{}-shm", database_path.display())),
    ] {
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|_| PortalError::Database)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_database_permissions(_database_path: &Path) -> Result<(), PortalError> {
    Ok(())
}

pub fn encryption_key_from_hex(value: &str) -> Result<[u8; 32], PortalError> {
    let bytes = decode_hex(value.trim()).ok_or(PortalError::Crypto)?;
    bytes.try_into().map_err(|_| PortalError::Crypto)
}

pub fn generate_encryption_key_hex() -> Result<String, PortalError> {
    let mut key = Zeroizing::new([0_u8; 32]);
    SystemRandom::new()
        .fill(&mut *key)
        .map_err(|_| PortalError::Crypto)?;
    Ok(encode_hex(&*key))
}

pub fn database_path_from_env() -> Result<PathBuf, PortalError> {
    let value = std::env::var_os("PRESENTOR_PROVIDER_DATABASE_PATH")
        .ok_or(PortalError::MissingConfiguration)?;
    if value.is_empty() {
        return Err(PortalError::MissingConfiguration);
    }
    Ok(PathBuf::from(value))
}

pub fn encryption_key_from_env() -> Result<[u8; 32], PortalError> {
    let value = Zeroizing::new(
        std::env::var("PRESENTOR_PROVIDER_KEY_ENCRYPTION_KEY")
            .map_err(|_| PortalError::MissingConfiguration)?,
    );
    encryption_key_from_hex(&value)
}

pub fn parse_bind_address(value: &str) -> Result<SocketAddr, PortalError> {
    value.parse().map_err(|_| PortalError::InvalidInput)
}

pub fn current_unix_time() -> Result<u64, PortalError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| PortalError::Clock)
}

fn validate_tenant_id(tenant_id: &str) -> Result<(), PortalError> {
    let bytes = tenant_id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_TENANT_ID_LENGTH
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
    {
        return Err(PortalError::InvalidInput);
    }
    Ok(())
}

fn validate_invite(invite: &str) -> Result<(), PortalError> {
    if invite.len() != 64 || !invite.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PortalError::InvalidInvite);
    }
    Ok(())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if value.len() != 64 || !value.is_ascii() {
        return None;
    }
    value
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)? as u8;
            let low = (pair[1] as char).to_digit(16)? as u8;
            Some((high << 4) | low)
        })
        .collect()
}

#[derive(Debug)]
pub enum PortalError {
    InvalidInput,
    InvalidInvite,
    MissingConfiguration,
    Database,
    Crypto,
    TlsConfiguration,
    PublicBindingDisabled,
    Server,
    Clock,
}

impl std::fmt::Display for PortalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidInput => "invalid provider portal input",
            Self::InvalidInvite => "setup code is invalid, expired, or already used",
            Self::MissingConfiguration => "provider portal configuration is missing",
            Self::Database => "provider credential storage is unavailable",
            Self::Crypto => "provider credential encryption failed",
            Self::TlsConfiguration => "HTTPS certificate configuration is unavailable",
            Self::PublicBindingDisabled => {
                "public binding is disabled without explicit configuration"
            }
            Self::Server => "provider portal server failed",
            Self::Clock => "system clock could not be validated",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for PortalError {}

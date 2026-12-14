use std::{env, error::Error, path::PathBuf, process};

use presentor_mcp_boxchat::provider_portal::{
    ProviderPortal, database_path_from_env, encryption_key_from_env, generate_encryption_key_hex,
    parse_bind_address, serve_https,
};

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("Provider portal failed: {error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let command = args.next().and_then(|value| value.into_string().ok());
    match command.as_deref() {
        Some("generate-encryption-key") if args.next().is_none() => {
            println!("{}", generate_encryption_key_hex()?);
        }
        Some("create-invite") => {
            let tenant_id = args
                .next()
                .and_then(|value| value.into_string().ok())
                .ok_or("usage: provider-portal create-invite <tenant-id> [ttl-seconds]")?;
            let ttl_seconds = args
                .next()
                .map(|value| value.into_string().map_err(|_| "invalid TTL"))
                .transpose()?
                .map(|value| value.parse::<u64>())
                .transpose()?
                .unwrap_or(24 * 60 * 60);
            if args.next().is_some() {
                return Err(
                    "usage: provider-portal create-invite <tenant-id> [ttl-seconds]".into(),
                );
            }
            let portal = portal_from_environment().await?;
            let code = portal.create_invite(&tenant_id, ttl_seconds).await?;
            println!("{code}");
        }
        Some("serve") => {
            let bind = args
                .next()
                .and_then(|value| value.into_string().ok())
                .unwrap_or_else(|| "127.0.0.1:8443".to_owned());
            if args.next().is_some() {
                return Err("usage: provider-portal serve [bind-address]".into());
            }
            let certificate = env::var_os("PRESENTOR_PROVIDER_TLS_CERT")
                .map(PathBuf::from)
                .ok_or("PRESENTOR_PROVIDER_TLS_CERT is required")?;
            let private_key = env::var_os("PRESENTOR_PROVIDER_TLS_KEY")
                .map(PathBuf::from)
                .ok_or("PRESENTOR_PROVIDER_TLS_KEY is required")?;
            let portal = portal_from_environment().await?;
            let address = parse_bind_address(&bind)?;
            eprintln!("Starting provider portal on {address}");
            serve_https(portal, address, &certificate, &private_key).await?;
        }
        _ => {
            return Err(
                "usage: provider-portal <generate-encryption-key|create-invite|serve>".into(),
            );
        }
    }
    Ok(())
}

async fn portal_from_environment() -> Result<ProviderPortal, Box<dyn Error>> {
    let database = database_path_from_env()?;
    let encryption_key = encryption_key_from_env()?;
    Ok(ProviderPortal::open(&database, encryption_key).await?)
}

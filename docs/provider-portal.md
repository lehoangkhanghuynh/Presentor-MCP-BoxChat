# Tenant provider credential portal

The `provider-portal` binary serves a small HTTPS page for tenant administrators
to register one API credential for OpenAI, Gemini, or Anthropic. It does not
accept credentials through Telegram. The portal stores API keys encrypted in a
separate SQLite database. A 32-byte `PRESENTOR_PROVIDER_KEY_ENCRYPTION_KEY`
must be supplied as 64 hexadecimal characters; keep it in a secret manager and
back it up separately from the database. Losing this key makes the stored
credentials unrecoverable.

## Provision and run

1. Generate an encryption key locally with `provider-portal
   generate-encryption-key`; store its output in the runtime secret manager.
2. Set `PRESENTOR_PROVIDER_DATABASE_PATH` to a persistent path and
   `PRESENTOR_PROVIDER_KEY_ENCRYPTION_KEY` to that stored key.
3. Issue a short-lived, single-use code for a tenant:

   ```powershell
   provider-portal create-invite <tenant-id> 86400
   ```

   The default expiry is 24 hours; the maximum is 7 days. The code is printed
   once and only its SHA-256 digest is stored. Deliver it to the tenant
   administrator through an approved private channel; do not post it in a group.
4. Set `PRESENTOR_PROVIDER_TLS_CERT` and `PRESENTOR_PROVIDER_TLS_KEY` to the
   certificate and private key paths, then run:

   ```powershell
   provider-portal serve 127.0.0.1:8443
   ```

   The service binds to loopback by default. Public binding is rejected unless
   `PRESENTOR_PROVIDER_ALLOW_PUBLIC_BIND=true` is explicitly set. This opt-in
   is not production approval: do not expose the portal publicly until tenant
   authentication, key management, abuse controls, audit events, and deployment
   isolation have been reviewed. Never expose it over plain HTTP.

5. Give the tenant administrator the HTTPS page URL and one-time code. The
   administrator selects a provider, enters its model and API key, and submits
   the form. The code is consumed atomically; use a new invite to replace a
   credential.

The portal accepts keys up to 4,096 bytes and model names up to 128 characters.
It does not call the provider to test a key, so setup does not make a billable
request. At most 20 pending invites per tenant and 5,000 provider credentials
are retained.

## Current boundary

Credentials are encrypted with AES-256-GCM, with tenant, provider, and model
bound as authenticated data. Plaintext API keys are not returned by the web
API, logged, or passed to the agent subprocess. The server decrypts a key only
when the trusted application requests that tenant's credential.

This is the credential intake component. The Telegram gateway still uses the
single-tenant bot configuration, and the Codex CLI runner still uses the host's
Codex login. Per-tenant Telegram group mapping and provider-backed task
execution are not implemented yet. A saved key is therefore not yet selected
by a task runner.

The Codex runner now supports the built-in Ponytail skill and an optional local
Graphify MCP connection. This does not connect the tenant's selected provider
key to a model runtime or register custom tenant MCP agents. See
[`agent-skills.md`](agent-skills.md) for the exact setup and current boundary.

The current encryption master key is supplied through an environment variable.
This protects a copied credential database when the key is stored separately,
but not against a compromised host or process that can read the environment.
Production should replace this mechanism with a managed KMS or secret manager,
add key rotation and access auditing, and run the portal under a restricted
service identity.

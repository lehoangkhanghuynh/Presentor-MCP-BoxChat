# Custom MCP Contract

**Status:** Initial design  
**Scope:** First version of the MCP interface owned by this project  
**Implementation:** Rust stdio prototype. `tasks.get`,
`tasks.report_progress`, `permissions.request_scope_extension`, and
`repositories.request_push` are implemented with bounded SQLite persistence.
The Telegram orchestrator delivers push requests to the director, records the
director's decision, and uses the trusted GitHub adapter to push an approved
task branch and open a draft PR (see `README.md`).

**Tenancy:** the SQLite schema (v6) tags every row with a `tenant_id` and the
store enforces it, so a session can only read or change its own tenant's tasks,
projects, progress, scope requests, grants, push requests, and audit events.
The gateway resolves tenant identity from the configured Telegram chat ID. The
orchestrator writes that identity into the trusted task context, and the MCP
server scopes its store to that tenant and verifies the context matches an
already-created active task before serving tools. Legacy contexts without a
tenant ID resolve to `default`.

This document defines the first tool contract for the project's own MCP
service. It does not configure or depend on an MCP server from another
repository. The MCP protocol is the agent-to-tool interface; task authorization,
repository access, and provider integrations are implemented and operated by
this system. The implementation uses the Rust MCP SDK only for protocol
handling; tool behavior and authorization belong to this project.

## 1. Design goals

- Give an agent only the tools and data needed for its assigned task.
- Bind every tool call to one authenticated task and isolated workspace.
- Keep Git-provider and CI credentials inside trusted service adapters.
- Make reads, progress reporting, validation, and review handoff explicit.
- Return clear errors and auditable outcomes; never fabricate success.
- Keep tool contracts independent of the runtime and Git provider.

## 2. Components and trust boundary

```text
Telegram Bot -> Orchestrator -> Agent Runner -> Project MCP Service
                    |               |                 |
               Task record     Isolated workspace   Provider adapters
                                                      |          |
                                                 Git provider    CI
```

- The **Telegram bot** authenticates the configured chat and sender before
  accepting management commands.
- The **orchestrator** creates tasks, determines permissions, and assigns an
  agent. When `agent_runner` is configured, it starts Codex CLI in a task
  worktree; otherwise it records the task and writes a context file for manual
  startup.
- The **agent runner** (optional) creates one Git worktree per task and invokes
  Codex CLI with `workspace-write` sandboxing. Codex starts the task-scoped MCP
  process through its stdio MCP configuration. The runner maps only the default
  repository ID to `repo_root` and allows a configured 1–4 concurrent jobs
  (default 2). Projects can group work items and show aggregate status, but
  work is still manually divided; dependency scheduling, result synthesis,
  and cross-agent status tools do not exist yet. GitHub writes require
  `GITHUB_TOKEN`; the token is held by the orchestrator and stripped from the
  Codex process environment.
  This host runner is development-only because Codex shares the orchestrator's
  OS identity and may read files outside its writable worktree. Do not use it
  with sensitive task data until container or service-account isolation exists.
- The **project MCP service** authenticates that identity, authorizes each
  tool, validates inputs, and calls project-owned adapters.
- **Provider adapters** use service-held credentials to access Git hosting and
  CI. Those credentials are never passed to agents.

The MCP service must obtain identity and permissions from a trusted runner or
orchestrator-authenticated session. A tool argument such as `task_id`,
`user_id`, `role`, or `repository` is not proof of authorization. The agent
cannot expand its permissions by changing tool arguments.

## 3. Task context and lifecycle

Each agent session is bound to:

| Context field | Meaning |
| --- | --- |
| `tenant_id` | Tenant resolved from the configured Telegram chat; scopes every MCP store query. |
| `task_id` | The single task this session may act on. |
| `agent_id` | The agent identity for audit and authorization. |
| `status` | The current task state supplied by the orchestrator. |
| `repository_id` | The repository authorized for this task. |
| `workspace_id` | The isolated checkout/worktree for this task. |
| `allowed_tools` | Server-derived tool permissions for the session. |
| `active_scope_grants` | Approved, task-bound extensions to the default tool scope. |
| `expires_at` | Session expiry; expired sessions must be rejected. |

This context is established outside tool input and must not be agent-editable.
The orchestrator writes it as `<task-id>.context.json` in `context_output_dir`
(schema version 1; unknown fields are rejected). The tenant ID is derived from
the configured chat binding, never from an agent tool argument. The MCP stdio
transport relies on this trusted context file and is not a remote
authentication mechanism.

On every tool call the server checks, in order: the session has not expired;
the bound task exists in SQLite; the task is in an active state (`assigned`,
`running`, `blocked`, or `ready_for_review`); and the tool is in the context's
`allowed_tools` or in the set of tools from active, unrevoked, unexpired scope
grants for that task and agent.

The server uses stdio transport. The optional runner supplies each MCP process
with its task context and the shared SQLite path; both are outside the writable
worktree. The MCP service does not expose a network listener or authenticate
remote clients.

Recommended task states:

```text
queued -> assigned -> running -> ready_for_review -> completed
                    |     |               |
                    |     +-> blocked     +-> running (changes requested)
                    +-> cancelled
                    +-> failed
```

The database accepts all of these states plus `queued`. The orchestrator
currently creates tasks as `assigned` and sets `cancelled` on `/cancel`; nothing
sets `failed` or `completed` yet.

Only the orchestrator or an authorized human may create, assign, cancel, or
complete a task. An agent may report `running`, `blocked`, or
`ready_for_review`; it cannot mark its own task completed. The orchestrator
records a task as completed only after the configured review/acceptance
condition is satisfied.

## 4. Initial tool catalog

The names and schemas below are project-owned tool contracts. They should be
versioned with the MCP server. The current server implements the task tools,
scope-extension requests, and `repositories.read_file`.

### `tasks.get`

Return the current session's task. No task identifier is accepted from the
agent.

Input:

```json
{}
```

Output fields:

```json
{
  "task_id": "task identifier",
  "title": "short task title",
  "description": "approved task description",
  "status": "running",
  "repository_id": "authorized repository",
  "workspace_id": "isolated workspace",
  "branch": "task branch",
  "acceptance_criteria": ["observable completion condition"],
  "latest_progress": {
    "status": "running",
    "message": "Implemented the input validation.",
    "reported_at_unix": 1893450000,
    "durability": "sqlite"
  }
}
```

Return only fields required to perform the task. Do not include secrets or
unrelated users' data.

### `tasks.report_progress`

Record a progress update for the current task.

Input:

```json
{
  "status": "running",
  "message": "Implemented the input validation; running the focused tests.",
  "blocker": null
}
```

Rules:

- `status` is `running`, `blocked`, or `ready_for_review`.
- `message` is required and limited to 2,000 characters.
- `blocker` is optional, limited to 1,000 characters, and required when status
  is `blocked`.
- The server derives task and agent identity from the authenticated session.
- The tool records the update in SQLite; the orchestrator decides whether and
  how to notify Telegram.
- The database is capped at 128 MiB, with up to 500 task records and 500
  progress reports. Reports are kept as history until the global report cap
  requires trimming the oldest entries.
- `ready_for_review` is treated as a closed task state for retention. Such task
  records and their progress history are removed after 90 days. Other task
  states are retained.
- Progress records are durable but are not a complete audit log, backup, or
  Telegram notification history.

### `repositories.read_file`

Read a UTF-8 text file inside the current task workspace.

Input:

```json
{
  "path": "src/auth/session.ts"
}
```

Rules:

- `path` is relative to the workspace root.
- Reject absolute paths, traversal segments, backslashes, and paths resolving
  outside the workspace, including through symbolic links.
- The optional Codex runner supplies the isolated worktree root through its
  trusted task context. Sessions without a configured workspace cannot use this
  tool.
- UTF-8 files are limited to 65,536 bytes. Binary, oversized, missing, and
  unavailable files return explicit errors.
- A tool included in the task's base allowlist can read any file inside its
  worktree. A director-approved grant for this tool can read only exact paths
  listed in that grant's resource constraints; an empty path list grants no
  file access.

### `repositories.list_changes`

Return changed file paths, change types, and a bounded diff summary for the
current task workspace.

Input:

```json
{}
```

Do not include secrets in logs or summaries. The first version does not expose
full diffs through this tool.

### `checks.run`

Start a validation configured for the current repository.

Input:

```json
{
  "check_id": "unit-tests"
}
```

The server resolves `check_id` through a repository-owned allowlist and runs it
in the task workspace with time and resource limits. The agent cannot provide
an arbitrary command, executable path, or environment override.

Output:

```json
{
  "run_id": "check run identifier",
  "status": "queued"
}
```

### `checks.get_result`

Read a check started for the current task.

Input:

```json
{
  "run_id": "check run identifier"
}
```

The server must reject a run ID belonging to another task. Return the final
status and bounded output summary; do not expose environment variables or
secret values.

### `repositories.request_push`

Request, but do not perform, a push of the current task branch and creation of a
draft pull request. The request is accepted only after the task is
`ready_for_review`, the worktree is clean, and the assigned branch contains a
commit. The server records the exact head and parent commit IDs.

Input:

```json
{
  "title": "Fix expired access-token handling",
  "body": "Summary, validation results, and remaining risks."
}
```

The server derives repository, branch, and commit IDs from the task context and
Git worktree; the agent cannot select another repository or branch. The tool
only writes a tenant-scoped pending request. It never contacts GitHub or pushes
code. Only the configured director in the configured director group may approve
it with `/push approve <request-id>`.

After approval, the orchestrator rechecks the worktree, remote URL, branch, and
commit before pushing only that task branch and opening a draft PR. GitHub
credentials stay in the orchestrator; Codex receives no token. The adapter has
no merge operation. A push failure leaves the approval bound to the same
request and commit so the director can retry; a changed or dirty worktree is
rejected.

### `permissions.request_scope_extension`

**Status: implemented.** The MCP tool validates a task-bound request and stores
it as `pending`. The Telegram orchestrator reads pending notifications from
SQLite, sends the formatted prompt to the configured director group, and marks
successful deliveries so they are not repeatedly sent after restart. A failed
Telegram send remains pending for retry. If the process stops after Telegram
accepts a message but before SQLite records delivery, the prompt may be sent
again after restart. The director can `/approve` or `/reject` the exact request
by ID.

Ask the orchestrator to request additional, task-bound permissions from the
configured director. This tool creates a pending approval request; it does not
grant access.

Input:

```json
{
  "requested_tools": ["repositories.read_file", "checks.run"],
  "resource_constraints": {
    "repository_id": "repository authorized for this task",
    "paths": ["src/auth/session.ts"],
    "check_ids": ["unit-tests"]
  },
  "reason": "The task's approved fix requires checking this related auth file."
}
```

Rules:

- The agent may request only named tools supported by the server; wildcards,
  arbitrary commands, and unrestricted access are invalid. The orchestrator's
  supported list is `tasks.get`, `tasks.report_progress`,
  `repositories.read_file`, `repositories.list_changes`, `checks.run`, and
  `checks.get_result`. `repositories.request_push` is a separate request-only
  tool and does not grant GitHub access.
- Resource constraints must be explicit and limited to the current task's
  authorized repository/workspace. Another repository or a separate task
  requires a separate task setup.
- The request must carry a non-empty reason of at most 1,000 characters, and
  `resource_constraints.repository_id` must equal the task's repository.
- The server records the request and asks the configured director to approve
  or reject it in the configured Telegram group. A pending request expires
  after `scope_request_ttl_seconds` (default 1 hour).
- The response contains a `request_id` and `pending` status. The agent remains
  denied the requested access until approval is verified and recorded.
- This request-only tool is available to an authenticated active task session
  even when the requested operational tools are not in its current grant.

## 5. Director approval for scope extensions

The director may authorize an agent to go beyond the task's original scope by
approving a specific scope-extension request in Telegram with
`/approve <request-id> [tools=tool1,tool2]` (or `/reject <request-id> [reason]`).
The approval path, grant storage, expiry, and enforcement in the MCP server are
implemented, including the agent-side request tool and Telegram prompt. A valid
approval must meet all of these conditions:

1. The bot verifies both the configured Telegram group ID and the sender's
   configured director user ID. Being a group administrator or member alone
   does not establish director authority.
2. The approval refers to an immutable `request_id` and shows the task, agent,
   repository, exact tools/actions, resource constraints, reason, and expiry.
3. The director explicitly approves or rejects that request; a general
   conversational “yes” does not authorize an action.
4. An approval may grant a subset of the requested scope, but may not use
   wildcards or grant broader access than the request.
5. The orchestrator records the approval and issues a grant bound to the same
   task, agent, repository/workspace, and approved constraints.
6. The grant expires at task completion or cancellation, or at its configured
   expiry time (`scope_extension_ttl_seconds`, default 1 hour and never longer
   than the task TTL), whichever comes first. `/cancel` revokes the task's
   active grants and pending requests. Revoking a single grant earlier is a
   planned administrator action, not an existing command.

The authorization check uses the union of the task's default permissions and
its currently active approved grants. The server checks grants on each call;
it must not trust an agent-supplied claim that an approval happened.

Grants store their resource constraints (paths, check IDs), but they are not
enforced yet because the tools that would use them are not implemented.

A scope extension does not create a reusable role, persist to another task, or
override system security policy. It cannot grant arbitrary shell execution,
secret retrieval, user/role administration, merge, or deployment. Those
operations remain unavailable to agents in the initial design; any later
support for consequential actions needs a separate explicit approval flow.

## 6. Permissions

| Role | Allowed operations |
| --- | --- |
| Viewer | Read task status and reports through the bot. No agent tool access. |
| Requester | Create and inspect tasks through the bot; request cancellation. |
| Agent session | Use only the tools granted for its bound task. |
| Director | Approve or reject a specific task-scope extension in the configured group. |
| Approver | Read task status and reports through the bot. Approval of other gated actions is planned; today only the director can approve or reject. |
| Community viewer | Read task status and reports and use `/ask` from a configured community chat. No other command. |
| Administrator | Configure allowlists and system policy through a separate,
  authenticated administration path. Today this means editing `bot-config.json` and restarting the orchestrator. |

An agent session is not a Telegram user role. Agent permissions are the
intersection of its task scope, repository policy, and allowed tool set.

For the first implementation, exclude merge, deployment, secret retrieval,
user/role management, arbitrary shell execution, and cross-task access from the
agent tool catalog.

## 7. Errors and audit events

The service must return protocol-compatible tool errors for invalid or denied
requests. The prototype currently emits `INVALID_ARGUMENT`, `NOT_AUTHORIZED`,
`SESSION_EXPIRED`, `STORAGE_ERROR`, and `INTERNAL_ERROR`. At minimum, the full
contract distinguishes:

- `UNAUTHENTICATED` — no valid agent session.
- `SESSION_EXPIRED` — the task-scoped session expired.
- `TASK_CONTEXT_MISSING` — no task is bound to the session.
- `NOT_AUTHORIZED` — the session is not allowed to use the tool.
- `INVALID_ARGUMENT` — input does not match the tool schema or policy.
- `PATH_OUTSIDE_WORKSPACE` — requested path escapes the isolated workspace.
- `CHECK_NOT_ALLOWED` — check ID is not in the repository allowlist.
- `RESOURCE_NOT_FOUND` — resource does not exist in this task's scope.
- `PROVIDER_UNAVAILABLE` — a provider adapter failed or is unavailable.
- `RATE_LIMITED` — a configured rate or resource limit was reached.
- `STORAGE_ERROR` — a persistent task or progress operation failed.

Errors must not disclose secrets or unrelated task data. Provider failures must
remain failures; do not return empty or success-shaped fallback results.

Record security-relevant tool calls with a correlation ID, task ID, agent ID,
tool name, resource identifier, timestamp, and outcome. Do not record access
tokens, secret values, or unnecessary full file contents.

The `audit_events` table (correlation ID, task, agent, actor, role, chat, event
type, resource, outcome, detail, timestamp) exists and currently records
orchestrator events: `gateway.denied`, `task.created`, `task.cancelled`,
`scope_extension.requested`, `scope_extension.approved`,
`scope_extension.rejected`, `ba_agent.answered`, `ba_agent.failed`, and
`ba_agent.rate_limited`. MCP tool calls are not audited yet. The table keeps
the most recent 1,000 events.

## 8. Minimum contract tests

Before enabling write-capable or scope-extension tools, test that:

1. Requests without a valid task-scoped identity are denied.
2. An agent cannot access a different task by changing tool arguments.
3. An unapproved scope-extension request does not grant additional access.
4. Only the configured director identity in the configured group can approve
   an extension, and the approval is tied to its exact request.
5. A grant cannot exceed its requested resources and expires or is revoked as
   specified.
6. Absolute paths, traversal paths, and symlinks outside the workspace are
   denied.
7. An unlisted check ID and arbitrary command input are denied.
8. A check run from another task cannot be read.
9. Provider failures are reported as errors, not empty successful results.
10. Pull-request creation cannot target another repository or branch.
11. Logs and errors do not reveal credentials or secret environment values.

## 9. Decisions intentionally left open

The initial implementation uses Rust, the official Rust MCP SDK, stdio
transport, SQLite, Docker, and GitHub as the planned provider. The Telegram
bot and orchestrator exist, and an optional local Codex CLI runner is available.
Container-level isolation and the provider adapter are not implemented.
Remaining decisions include:

- MCP transport and service deployment model beyond the initial stdio
  prototype.
- CI provider.
- Audit coverage beyond persisted task metadata and progress reports.
- Exact task duration, output-size, and resource limits.
- Administrator recovery process and a runtime (non-file) way to manage the
  Telegram role allowlists.
- Exact maximum lifetime for an approved scope extension.

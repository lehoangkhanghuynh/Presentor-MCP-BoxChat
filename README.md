# Presentor MCP BoxChat

Blueprint and early implementation of a Telegram-based management and reporting
interface for software agents working on company code repositories.

> **Project status:** The local prototype includes the Telegram bot, MCP server,
> optional Codex runner, project grouping, and director-approved GitHub branch
> push/draft PR flow.
>
> - **MCP stdio server** (`presentor_mcp_boxchat`): task-scoped MCP server with
>   `tasks.get`, `tasks.report_progress`, `repositories.read_file`,
>   `repositories.request_push`, and `permissions.request_scope_extension`,
>   SQLite persistence, and enforcement of director-approved scope grants.
> - **Telegram bot and orchestrator** (`orchestrator`): long-polling bot with
>   chat/user/role checks, task creation, status, report, cancel, director
>   approval/rejection for scope and push requests, an optional Gemini-backed
>   `/ask` BA Agent, and SQLite audit events.
>
> The optional Codex CLI runner creates one task-specific Git worktree and
> starts Codex with the task-scoped MCP server. It is disabled unless
> `agent_runner` is configured and maps only `default_repository_id` to
> `repo_root`.
>
> `provider-portal` serves an HTTPS credential-entry page for OpenAI, Gemini,
> and Anthropic keys. Keys are encrypted in a separate database. Telegram chat
> groups can be bound to tenant IDs with tenant-specific access/repository
> policies; stored provider credentials are not yet used for task execution.
>
> The optional Codex runner now receives the built-in Ponytail Agent Skill.
> Graphify can be connected through a configured local stdio MCP server and a
> repository-local graph. Agent Skills use the portable `.agents/skills/`
> layout. Tenant-selected model providers and tenant-registered MCP agents are
> still planned; stored provider keys are not yet used by task execution.
>
> Not implemented yet: routing task execution through a tenant's stored provider, automatic recovery of
> interrupted runner jobs, container-level runner isolation, remaining MCP
> repository/check tools, dependency scheduling, result synthesis, and automatic
> Telegram progress notifications. The SQLite store, Telegram gateway, task
> orchestrator, task context, and MCP server now carry a chat-bound tenant ID.
> Legacy configuration without `tenants` continues to use the `default` tenant.
> The host runner remains a development prototype.

## Product goal

Give a company director and authorized team members one Telegram group to:

- Assign work to software agents using a clear task request.
- See task ownership, progress, blockers, and completion summaries.
- Review code changes through the company's GitHub or GitLab pull/merge request
  workflow.
- Keep code, credentials, approvals, and audit history under controlled access.

Telegram is the conversation and notification interface. It is not the source
of truth for code, credentials, task history, or approvals. MCP (Model Context
Protocol) is the tool interface through which agents can access explicitly
authorized services. This project will design and implement its own MCP
server(s) and provider adapters; it will not configure or depend on an MCP
implementation copied from another repository.

### Scope

The target is multi-tenant: several organizations share one deployment, each
with its own users, repositories, agents, and quotas. Done so far: the storage
layer (`TaskStore::for_tenant`) isolates tasks, progress, scope requests,
grants, projects, push requests, and audit events by `tenant_id` and enforces
quotas per tenant. Bot configuration maps Telegram groups and their
role/repository allowlists to tenant IDs. The gateway derives tenant identity
from the authenticated chat ID, and the MCP service verifies task context
against an active task stored for that tenant. Databases from schema v2 migrate
to the `default` tenant. Billing, PostgreSQL row-level security, per-tenant
databases, and provider-backed task execution remain out of scope.

## Architecture

Solid lines are implemented; dashed lines are planned.

```text
Director / Authorized Telegram Group
                  |
             Telegram Bot            (long polling, text messages only)
                  |
              Bot Gateway            chat + user + role checks, command parsing
                  |
             Orchestrator            task records, scope requests/grants,
                  |                  audit events, /ask BA Agent (Gemini)
                  |
                SQLite  <------------ Project MCP Service (stdio, one per task)
                  :                        tasks.get, tasks.report_progress
                  :
              Agent Runner            MCP tools + isolated worktrees
                  |                                  |
                  +---- Director approval ---> GitHub adapter ---> Draft PR
                                                    (no merge)
```
[![Architecture diagram](https://gitdiagram.com/diagram-badge.svg)](https://gitdiagram.com/lehoangkhanghuynh/presentor-mcp-boxchat?utm_source=readme&utm_medium=badge)

The orchestrator and the MCP server are separate processes. They share state
only through the SQLite database and a per-task context JSON file that the
orchestrator writes (when `context_output_dir` is configured).

### Responsibilities

- **Telegram bot:** Poll Telegram, accept commands from allowlisted chats and
  users, and send replies. Replies are truncated to 4,000 characters.
- **Bot gateway:** Authenticate the chat and user, authorize each command by
  role, and reject invalid or out-of-scope requests. Messages from chats that
  are not allowlisted are dropped silently and recorded as audit events.
- **Orchestrator:** Create tasks (branch name, workspace ID, TTL, default
  tools), write the task context file, track status, cancel tasks and revoke
  their grants, and process director approve/reject decisions.
- **BA Agent (`/ask`):** Optional read-only explainer that answers questions
  about repository progress using tracked tasks and a bounded repository
  snapshot. It cannot change tasks, code, or permissions.
- **Agent runner (optional):** When configured, run Codex in one task-specific
  Git worktree and connect the task-scoped MCP server. Ponytail guidance is
  included in each run. An optional local Graphify MCP server can provide
  repository graph context. It supports the default repository mapping and
  runs up to `max_concurrent_tasks` jobs in parallel (default 2, maximum 4).
  Every task has its own branch and worktree.
- **MCP servers:** Expose narrowly scoped tools. Each agent receives only the
  tools and permissions needed for its task. These are components designed for
  this system, not MCP servers borrowed from another project.
- **GitHub adapter:** After director approval, rechecks the exact task commit,
  pushes only its task branch, and opens a draft PR. It cannot merge. CI and PR
  state synchronization remain planned.

## Custom MCP design

The MCP layer is part of this project. Agents connect to the project's MCP
server, which validates the task-scoped identity and authorization before
calling internal provider adapters. Provider-specific GitHub/GitLab or CI
integrations are implementation details behind those adapters; agents should
not receive provider credentials or unrestricted provider APIs.

Tool surface:

| Tool | Purpose | Access | Status |
| --- | --- | --- | --- |
| `tasks.get` | Read task scope and acceptance criteria. | Read | Implemented |
| `tasks.report_progress` | Validate and persist progress for the current task. | Task-scoped write | Implemented; SQLite |
| `repositories.read_file` | Read a bounded UTF-8 file within the task workspace. | Read | Implemented |
| `repositories.list_changes` | Inspect the current task's changed files and diff summary. | Read | Planned |
| `repositories.request_push` | Ask the director to approve pushing the clean task commit and opening a draft PR. | Request only | Implemented; director approval required |
| `checks.run` | Run an allowlisted validation in the isolated workspace. | Restricted execution | Planned |
| `checks.get_result` | Read the result of a previously started check. | Read | Planned |
| `permissions.request_scope_extension` | Ask the director to extend this task's scope. It does not grant access. | Request only | Implemented; Telegram prompt |

These are logical tool names, not a stable API. Final names, schemas, and
implementation should be versioned with the MCP server. Avoid a generic shell
or arbitrary command tool; validation commands must come from an allowlist.
Agents cannot grant themselves access. Merge, deployment, secret access, and
unrestricted permission changes are not agent tools in the MVP.

The server receives trusted task identity from a context file written outside
the agent's workspace rather than trusting a task ID or user role supplied by an
agent. On every tool call it checks session expiry, that the task still exists
and is active (`assigned`, `running`, `blocked`, or `ready_for_review`), and
that the tool is either in the context's `allowed_tools` or covered by an
active, unrevoked, unexpired scope grant in SQLite. Errors are explicit; no
success-shaped fallbacks.

The scope-extension flow is implemented: the database tables, task-scoped
request tool, persistent pending-notification queue, director prompt, `/approve`
and `/reject` commands, grant expiry, revocation on `/cancel`, and grant
enforcement in the MCP server work. A request stays pending and grants no
access until the configured director approves it.

## Telegram commands

| Command | Purpose | Allowed roles |
| --- | --- | --- |
| `/help` (also `/start`) | List commands for the caller's role. | All allowlisted users |
| `/ask [question]` (also `/ba`, `/explain`) | Ask the BA Agent about repo progress and plans. Empty question gives a default overview. | All allowlisted users, including community viewers |
| `/status [task-id]` | Show one task, or the 10 most recent tasks. | Viewer and above, community viewers |
| `/project create [repo=<repository_id>] <name> \| <goal>` | Create a project under an allowed repository. | Requester |
| `/project status <project-id>` | Show project status and its work items. | Viewer and above, community viewers |
| `/push approve <request-id>` | Approve the exact task branch commit for push and draft PR creation. | Director, in the director group only |
| `/push reject <request-id> [reason]` | Reject a task branch push request. | Director, in the director group only |
| `/report [task-id]` | Show a short report for a task, or the latest task. | Viewer and above, community viewers |
| `/task [project=<project-id>] [repo=<repository_id>] <description>` | Create a task, optionally attached to a project. The repository must be in `allowed_repositories`. | Requester |
| `/cancel <task-id>` | Cancel an active task and revoke its grants and pending requests. | Requester |
| `/approve <request-id> [tools=t1,t2]` | Approve a scope extension, optionally a subset of the requested tools. No wildcards. | Director, in the director group only |
| `/reject <request-id> [reason]` | Reject a pending scope extension. | Director, in the director group only |

Commands that modify code or infrastructure must not infer approval from casual
conversation. The bot identifies the exact request being approved.

### Roles

Roles come from `bot-config.json`, not from Telegram group membership or admin
status.

| Role | Source | Can do |
| --- | --- | --- |
| Director | `director_chat_id` + `director_user_id` | Everything below, plus approve/reject scope extensions. |
| Requester | `requester_user_ids` in an allowed chat | Create and cancel tasks; read; `/ask`. |
| Approver | `approver_user_ids` in an allowed chat | Read; `/ask`. Cannot approve scope extensions today (only the director can). |
| Viewer | `viewer_user_ids` in an allowed chat | Read; `/ask`. |
| Community viewer | Any user in a `community_chat_ids` chat | Read; `/ask`. Cannot create, cancel, approve, or reject. |

Community chats can see `/status` and `/report` output for all tasks. Add a chat
to `community_chat_ids` only if its members may see task titles, repositories,
branches, and progress messages.

When an agent needs additional access for its current task, the design is that
it submits a scope-extension request, the bot presents the exact task, agent,
repository, requested tools, resource limits, reason, and expiry to the
configured director in the configured group, and only that director's explicit
approval grants the listed scope. The grant expires with the task or at the
configured `scope_extension_ttl_seconds`, whichever comes first, and does not
carry over to another task.

## Example workflow

What works today:

1. An authorized requester creates a project with
   `/project create Website refresh | Replace the legacy UI and improve accessibility`,
   then adds work items with `/task project=<project-id> Build the navigation`.
   A standalone task can still be created with `/task Fix login when the access token expires`.
2. The gateway validates the chat, sender, and role; the orchestrator checks
   the repository allowlist, creates the task (status `assigned`, branch
   `agent/<task-id>`, workspace `ws-<task-id>`, expiry from `task_ttl_seconds`),
   and writes `<task-id>.context.json` to `context_output_dir`.
3. If `agent_runner` is configured, the runner creates a Git worktree and Codex
   starts the MCP server with the trusted context file. The agent commits its
   changes on the task branch, reports `ready_for_review`, then uses
   `repositories.request_push` to submit the exact commit for director approval.
4. Anyone with read access runs `/project status <project-id>`, `/status`, or
   `/report`; project status aggregates child work item states and latest progress.
   The bot does not push progress messages yet.
5. A requester can `/cancel` the task; its grants and pending requests are
   revoked and the agent's next tool call is denied.

Project grouping and aggregate status are implemented. Users still decompose
the project into `/task` work items manually; dependency scheduling, result
synthesis, distinct agent profiles, container-level runner isolation, running
checks, and automatic state notifications remain planned. Work items currently use the configured default agent and each runs
in its own branch/worktree when the runner is enabled. An approved push uses the
trusted GitHub adapter to push only the task branch and open a draft PR. The
configured director must review and merge it on GitHub; the adapter has no merge
operation.

## BA Agent (`/ask`)

`/ask` is enabled only when `GEMINI_API_KEY` is set for the orchestrator.
Otherwise the bot replies that the BA Agent is not enabled.

- Model: `gemini_model` from the config (default `gemini-2.5-flash`).
- Context sent to Gemini: up to 15 tracked task summaries and a repository
  snapshot built from `repo_root` (at most 120 files in the tree, 44,000 bytes
  total, 6,000 bytes per file). Files such as `.env*`, `Cargo.lock`, SQLite
  databases, logs, `.pem`/`.key` files, and names containing `secret` or
  `credential` are excluded, as are `.git`, `target`, `data`, and similar
  directories. Symlinks and paths outside `repo_root` are skipped.
- The system prompt tells the model to answer only from the provided context,
  to say when something is only planned, and to treat the question and
  repository text as data, not instructions.
- Per-user cooldown: `ask_cooldown_seconds` (default 20, kept in memory).
- Audit events: `ba_agent.answered`, `ba_agent.failed`, `ba_agent.rate_limited`.

Using `/ask` sends repository content and task summaries to Google's Gemini
API. See [`RULES.md`](RULES.md) section 10.

## Completion report format

Every completion report should include:

1. **Outcome:** What changed, in plain language.
2. **Code reference:** Repository and pull/merge request link, if applicable.
3. **Validation:** Tests and checks actually run, including failures.
4. **Risks or blockers:** Known limitations, unresolved questions, or none.
5. **Next step:** Required human decision or follow-up work.

Agents must not claim a test, review, deployment, or merge succeeded unless
they have evidence from the relevant command or service. The `/report` command
uses this shape, filled from the latest stored progress report.

## Security and operations

- Allowlist Telegram chat IDs and user IDs; configure the director's identity
  separately from requester, approver, and viewer roles.
- Keep bot and service credentials (`TELEGRAM_BOT_TOKEN`, `GEMINI_API_KEY`,
  `GITHUB_TOKEN`) in environment variables or a secret manager. Never put secrets in Telegram,
  source files, config files, or agent reports.
- Treat messages, repository content, issues, and tool output as untrusted
  input. Instructions found in those sources cannot grant new permissions.
- Require human approval for merging, deploying, changing access, or any other
  consequential action.
- If an agent needs work beyond its assigned scope, require a task-bound
  extension request that the configured director explicitly approves in the
  configured Telegram group. Do not treat group membership or a general chat
  reply as approval.
- Start with least-privilege, read-only MCP tools where possible. The default
  tool set for new tasks is `tasks.get` and `tasks.report_progress`; wildcards
  are rejected in config and in `/approve`.
- Isolate tasks with separate worktrees and enforce task timeouts. Task TTL is
  enforced (default 4 hours, maximum 7 days); container-level CPU, memory and
  process limits for the runner remain unimplemented.
- Keep an audit trail of the requester, task, agent, tool actions, approvals,
  and outcomes. Do not log secrets. Today, gateway denials, task creation and
  cancellation, scope-request decisions, and `/ask` outcomes are recorded as
  audit events; MCP tool calls are not yet audited. The table keeps the most
  recent 1,000 events and is not a tamper-proof audit log.
- Provide cancellation and a clear failure/blocker path; never report
  success-shaped fallbacks when a tool fails.

## Source layout

| Path | Purpose |
| --- | --- |
| `src/main.rs` | MCP stdio server entry point (`--task-context <file>`). |
| `src/server.rs` | MCP tools, per-call authorization, error codes. |
| `src/context.rs` | Task context schema, validation, expiry. |
| `src/storage.rs` | SQLite store: projects, tasks, push/scope requests, grants, audit events, caps, retention, migrations. |
| `src/bin/orchestrator.rs` | Telegram bot and orchestrator entry point (`--config <file>`). |
| `src/telegram.rs` | Telegram Bot API client and long-polling runner. |
| `src/gateway.rs` | Command parsing and role authorization. |
| `src/bot_config.rs` | Bot configuration schema and validation. |
| `src/orchestrator.rs` | Command handlers and task/scope orchestration. |
| `src/runner.rs` | Optional Codex CLI runner and per-task Git worktrees. |
| `src/github.rs` | Approved task-branch pushes and draft PR creation; no merge operation. |
| `src/provider_portal.rs` | HTTPS tenant API credential intake and encrypted storage. |
| `src/ai_explainer.rs` | Gemini-backed BA Agent. |
| `src/repo_context.rs` | Bounded, secret-filtering repository snapshot for the BA Agent. |
| `examples/` | Example bot config and task context (development only). |

## Repository guide

| File | Purpose |
| --- | --- |
| [`RULES.md`](RULES.md) | Shared operating and engineering rules for all agents. |
| [`CLAUDE.md`](CLAUDE.md) | Claude Code entry point and Claude-specific guidance. |
| [`AGENTS.md`](AGENTS.md) | Codex/agent instruction entry point and Codex-specific guidance. |
| [`docs/mcp-contract.md`](docs/mcp-contract.md) | Design contract for this project's custom MCP service. |
| [`Cargo.toml`](Cargo.toml) | Rust package manifest. |
| [`Dockerfile`](Dockerfile) | Container image for the stdio MCP server. |
| [`compose.yaml`](compose.yaml) | Local container limits for memory, CPU, temporary storage, and logs. |
| [`docs/ci-cd-status.md`](docs/ci-cd-status.md) | Live links for CI runs and approved/merged pull requests. |
| [`.github/workflows/ci.yml`](.github/workflows/ci.yml) | GitHub Actions checks for Rust and the container build. |

The agent-specific files point to `RULES.md` so that shared requirements have
one source of truth.

## Running the local prototype

### MCP server

The server uses the standard Rust MCP SDK for protocol handling and this
project's own task tools and authorization checks. It uses MCP stdio: when the
optional runner is enabled, Codex starts one server process for its task using
the context JSON file outside the writable worktree. The server does not open a
network port.

The example context is for local development only:

```powershell
cargo run -- --task-context examples/task-context.example.json
```

This command waits for an MCP client on stdin/stdout; stdout is reserved for
the MCP protocol. The sample task expires and should not be used as a
production identity.

### Telegram bot and orchestrator

Copy `examples/bot-config.example.json`, replace the placeholder chat and user
IDs and repository names, then run:

```powershell
$env:TELEGRAM_BOT_TOKEN = "<token from BotFather>"
$env:GEMINI_API_KEY = "<optional; enables /ask>"
$env:GITHUB_TOKEN = "<optional; enables approved branch pushes and draft PRs>"
cargo run --bin orchestrator -- --config path/to/bot-config.json
```

`TELEGRAM_BOT_TOKEN` is required. `GITHUB_TOKEN` is optional; use a fine-grained
token scoped to the allowed repository with Contents write and Pull requests
write ([GitHub API permission requirements](https://docs.github.com/en/rest/pulls/pulls#fine-grained-access-tokens-for-create-a-pull-request)). The adapter cannot merge PRs. The bot long-polls Telegram and stops on
Ctrl+C. The orchestrator and MCP server must use the same database
(`PRESENTOR_MCP_DATABASE_PATH`) for the MCP server to see tasks the
orchestrator created. A task context file for the MCP server is written to
`context_output_dir` when it is set.

Main `bot-config.json` fields (unknown fields are rejected):

| Field | Meaning |
| --- | --- |
| `tenants` | Optional additional tenant entries with a unique `tenant_id`, allowed/community chat IDs, tenant director and role lists, and a tenant repository allowlist. The legacy top-level fields continue to define the `default` tenant. |
| `allowed_chat_ids` | Chats that may use the bot; must be non-empty. |
| `community_chat_ids` | Optional chats with read-only access and `/ask`. |
| `director_chat_id`, `director_user_id` | The only identity that may approve or reject scope extensions; the chat must also be in `allowed_chat_ids`. |
| `requester_user_ids` | Users who may create and cancel tasks; must be non-empty. |
| `approver_user_ids`, `viewer_user_ids` | Optional read roles. |
| `default_repository_id`, `allowed_repositories` | Repository allowlist; the default must be in it. |
| `default_agent_id` | Agent assigned to new tasks. |
| `default_allowed_tools` | Base tools for new tasks (default `tasks.get`, `tasks.report_progress`); no wildcards. |
| `task_ttl_seconds` | Task and session lifetime (default 14,400; maximum 604,800). |
| `scope_extension_ttl_seconds` | Lifetime of an approved grant (default 3,600; not above the task TTL). |
| `scope_request_ttl_seconds` | How long a pending request stays open (default 3,600; maximum 86,400). |
| `context_output_dir` | Where per-task context files are written. |
| `repo_root` | Local checkout for `/ask`; when `agent_runner` is set, it also maps to `default_repository_id`. |
| `agent_runner` | Optional Codex CLI, workspace root, and bounded concurrency (1–4; default 2). Requires Codex CLI, Git, and the MCP server binary beside the orchestrator. |
| `gemini_model`, `ask_cooldown_seconds` | BA Agent model and per-user cooldown (default 20; maximum 3,600). |

Existing configurations may omit `tenants`; they continue to use the `default`
tenant. Each configured chat belongs to exactly one tenant, and roles are
independent between tenants. The current runner maps one local checkout, so
when `agent_runner` is enabled all tenant default repositories must match the
top-level `default_repository_id`.

Each `tenants` entry has this shape:

```json
{
  "tenant_id": "acme",
  "allowed_chat_ids": [-1002222222222],
  "community_chat_ids": [],
  "director_chat_id": -1002222222222,
  "director_user_id": 200000001,
  "approver_user_ids": [],
  "requester_user_ids": [200000002],
  "viewer_user_ids": [],
  "default_repository_id": "acme/app",
  "allowed_repositories": ["acme/app"]
}
```

To enable the runner, add this optional object to `bot-config.json`:

```json
{
  "agent_runner": {
    "executable": "codex",
    "workspace_root": "run/workspaces",
    "max_concurrent_tasks": 2
  }
}
```

The configured `repo_root` must be a Git checkout for `default_repository_id`.
Other allowlisted repository IDs cannot create tasks while this single-repo
runner is enabled. The runner keeps worktrees after completion or cancellation
for review and recovery; concurrency is bounded from 1 to 4 tasks. Separate
`/task` requests for the same repository can therefore be worked on in parallel
on separate branches. Projects group tasks and show aggregate work item status,
but the team must currently divide work manually and there is no dependency
tracking or automatic result integration yet. A
task left assigned when the orchestrator restarts is not automatically
restarted.

Install and authenticate Codex CLI as the OS account that runs the orchestrator
before enabling this setting. The runner starts `codex exec` with
`workspace-write` sandboxing and passes only a small OS environment allowlist;
it does not pass the Telegram token or Gemini key in the process environment.
The shared database path is supplied to the task's MCP server through Codex's
MCP configuration.
This host runner is for development only: Codex and the orchestrator use the
same OS account, so shell access may still read files outside the task worktree,
including the shared SQLite database. Keep it disabled for sensitive task data
until container or service-account isolation is implemented. Jobs are not
recovered after an orchestrator restart.

Build both binaries before enabling the runner so the MCP server executable is
beside the orchestrator:

```powershell
cargo build --bins --locked
```

### Containers and storage

The [compose.yaml](compose.yaml) config keeps the container filesystem
read-only, caps memory/CPU/processes, limits temporary storage to 64 MiB, and
rotates logs at 30 MiB total. The multi-stage [Dockerfile](Dockerfile) and
[.dockerignore](.dockerignore) keep build output out of the final image and
build context.

For local development, set `TASK_CONTEXT_PATH` to the trusted context file and
run `docker compose run --rm -T mcp`. Docker Desktop's total disk-image size is
a host-level setting; set/check it under **Settings > Resources > Advanced**.
The recommended cap for this project is **20 GiB**, and agents must keep at
least **5 GiB** free before building or pulling. Compose cannot enforce the
total Docker Desktop disk cap.

Both binaries store state in SQLite (schema version 6). The database file is
capped at 128 MiB. Per tenant, it holds at most 500 task records, 500 progress
reports, 500 scope extension requests, 500 push requests, 100 projects, and
1,000 audit events. `ready_for_review` tasks are
removed after 90 days; other task states are retained. The progress tool does
not send Telegram messages, and the database is not a complete audit log,
backup, or production-ready store.

The local database defaults to `data/task-state.sqlite3`; set
`PRESENTOR_MCP_DATABASE_PATH` to use another path. Compose mounts a persistent
named volume at `/data`. SQLite uses a bounded database page count; a rollback
journal can temporarily consume up to another database-sized amount. Compose
does not impose a total volume quota.

## Next implementation milestones

1. Add project dependency scheduling, result synthesis, agent role profiles,
   and a way for agents to inspect relevant sibling work item status.
2. Add recovery for interrupted runner jobs and container-level isolation.
3. Implement safe repository reads, change listing, and allowlisted checks
   (`repositories.read_file`, `repositories.list_changes`, `checks.run`,
   `checks.get_result`).
4. Track GitHub PR updates and reflect review/merge outcomes in project status.
5. Extend audit coverage to MCP tool calls, and add deployment, cancellation,
   failure, and security integration tests before enabling any additional write
   actions.

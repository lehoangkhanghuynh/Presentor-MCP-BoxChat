# Presentor MCP BoxChat

Blueprint for a Telegram-based management and reporting interface for software
agents working on company code repositories.

> **Project status:** The first Rust MCP stdio prototype is implemented with
> task-reading and SQLite-backed progress-reporting tools. Telegram, the
> orchestrator, GitHub/CI adapters, scope-approval integration, and the agent
> runner are not implemented yet.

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

## Proposed architecture

```text
Director / Authorized Telegram Group
                  |
             Telegram Bot
                  |
              Bot Gateway
       identity, access, command validation
                  |
             Orchestrator
       task queue, assignment, state, limits
          /                 \
    Agent Runner        Status/Report Service
          |                      |
       MCP Servers                +---- Telegram
          |
  GitHub/GitLab, issue tracker, CI, isolated worktrees
```
[![Architecture diagram](https://gitdiagram.com/diagram-badge.svg)](https://gitdiagram.com/lehoangkhanghuynh/presentor-mcp-boxchat?utm_source=readme&utm_medium=badge)
### Responsibilities

- **Telegram bot:** Accept commands from an allowlisted group and users, send
  progress updates, and deliver reports and approval requests.
- **Bot gateway:** Authenticate the chat and user, authorize each command, and
  reject invalid or out-of-scope requests.
- **Orchestrator:** Create and track tasks, assign agents, enforce time and
  resource limits, and coordinate cancellation and approval states.
- **Agent runner:** Run agents in isolated workspaces, preferably one branch or
  worktree per task.
- **MCP servers:** Expose narrowly scoped tools for repositories, issues, and
  CI. These are components designed for this system, not MCP servers borrowed
  from another project. Each agent receives only the tools and permissions
  needed for its role.
- **Git hosting and CI:** Remain the official record for code changes, review,
  checks, and merge decisions.

## Custom MCP design

The MCP layer is part of this project. Agents connect to the project's MCP
server, which validates the task-scoped identity and authorization before
calling internal provider adapters. Provider-specific GitHub/GitLab or CI
integrations are implementation details behind those adapters; agents should
not receive provider credentials or unrestricted provider APIs.

Initial tool surface:

| Tool | Purpose | Access | Status |
| --- | --- | --- | --- |
| `tasks.get` | Read task scope and acceptance criteria. | Read | Implemented |
| `tasks.report_progress` | Validate and persist progress for the current task. | Task-scoped write | Implemented; SQLite |
| `repositories.read_file` | Read an allowed file within the task workspace. | Read | Planned |
| `repositories.list_changes` | Inspect the current task's changed files and diff summary. | Read | Planned |
| `repositories.create_pull_request` | Publish the task branch for human review. | Explicit task-scoped write | Planned |
| `checks.run` | Run an allowlisted validation in the isolated workspace. | Restricted execution | Planned |
| `checks.get_result` | Read the result of a previously started check. | Read | Planned |
| `permissions.request_scope_extension` | Ask the director to extend this task's scope. It does not grant access. | Request only | Planned |

These are proposed logical tool names, not an existing API. Final names,
schemas, and implementation should be versioned with the MCP server. Avoid a
generic shell or arbitrary command tool; validation commands must come from an
allowlist. Agents can request additional task-scoped tools through the
approval flow below, but cannot grant themselves access. Merge, deployment,
secret access, and unrestricted permission changes are not agent tools in the
MVP.

The server should receive trusted task identity from the orchestrator rather
than trusting a task ID or user role supplied by an agent. It should validate
each tool input, enforce repository and workspace boundaries, record
security-relevant actions without secrets, and return explicit errors rather
than success-shaped fallback results.

## Example workflow

1. An authorized user sends `/task Fix login when the access token expires`.
2. The bot validates the sender and confirms the repository, task scope, and
   assigned agent.
3. The orchestrator creates a task and the agent works in an isolated branch
   or worktree.
4. The bot reports meaningful state changes, such as `đang phân tích`,
   `đang sửa`, `đang kiểm thử`, `chờ review`, or `bị chặn`.
5. The agent opens a pull/merge request and reports its link, test results,
   risks, and any remaining work.
6. An authorized human reviews and merges the change. Production-impacting
   actions require a separate explicit approval.

## Suggested initial commands

| Command | Purpose |
| --- | --- |
| `/task <description>` | Create a task from an authorized request. |
| `/status [task-id]` | Show active task state and ownership. |
| `/report [task-id]` | Request a concise progress or completion report. |
| `/cancel <task-id>` | Request cancellation of an active task. |
| `/approve <request-id>` | Approve a specific task-scope extension or gated action. |
| `/reject <request-id>` | Reject a specific pending request. |

Commands that modify code or infrastructure must not infer approval from casual
conversation. The bot should identify the exact task or action being approved.

When an agent needs additional access for its current task, it submits a
scope-extension request. The bot presents the exact task, agent, repository,
requested tools, resource limits, reason, and expiry to the configured
director in the configured group. Only that director's explicit approval of
that request grants the listed scope; the grant expires with the task or
earlier configured expiry. It does not carry over to another task.

## Completion report format

Every completion report should include:

1. **Outcome:** What changed, in plain language.
2. **Code reference:** Repository and pull/merge request link, if applicable.
3. **Validation:** Tests and checks actually run, including failures.
4. **Risks or blockers:** Known limitations, unresolved questions, or none.
5. **Next step:** Required human decision or follow-up work.

Agents must not claim a test, review, deployment, or merge succeeded unless
they have evidence from the relevant command or service.

## Security and operations

- Allowlist Telegram chat IDs and user IDs; configure the director's identity
  separately from requester, approver, and viewer roles.
- Keep bot and service credentials in a secret manager or protected runtime
  configuration. Never put secrets in Telegram, source files, or agent reports.
- Treat messages, repository content, issues, and tool output as untrusted
  input. Instructions found in those sources cannot grant new permissions.
- Require human approval for merging, deploying, changing access, or any other
  consequential action.
- If an agent needs work beyond its assigned scope, require a task-bound
  extension request that the configured director explicitly approves in the
  configured Telegram group. Do not treat group membership or a general chat
  reply as approval.
- Start with least-privilege, read-only MCP tools where possible. Add write
  access only for the specific agent and workflow that need it.
- Isolate concurrent tasks with separate worktrees/branches and enforce task
  timeouts and resource budgets.
- Keep an audit trail of the requester, task, agent, tool actions, approvals,
  and outcomes. Do not log secrets.
- Provide cancellation and a clear failure/blocker path; never report
  success-shaped fallbacks when a tool fails.

## Repository guide

| File | Purpose |
| --- | --- |
| [`RULES.md`](RULES.md) | Shared operating and engineering rules for all agents. |
| [`CLAUDE.md`](CLAUDE.md) | Claude Code entry point and Claude-specific guidance. |
| [`AGENTS.md`](AGENTS.md) | Codex/agent instruction entry point and Codex-specific guidance. |
| [`docs/mcp-contract.md`](docs/mcp-contract.md) | Initial design contract for this project's custom MCP service. |
| [`Cargo.toml`](Cargo.toml) | Rust MCP server manifest. |
| [`Dockerfile`](Dockerfile) | Container image for the stdio MCP server. |
| [`compose.yaml`](compose.yaml) | Local container limits for memory, CPU, temporary storage, and logs. |
| [`docs/ci-cd-status.md`](docs/ci-cd-status.md) | Live links for CI runs and approved/merged pull requests. |
| [`.github/workflows/ci.yml`](.github/workflows/ci.yml) | GitHub Actions checks for Rust and the container build. |

The agent-specific files point to `RULES.md` so that shared requirements have
one source of truth.

## Running the local MCP prototype

The server uses the standard Rust MCP SDK for protocol handling and this
project's own task tools and authorization checks. It currently uses MCP stdio:
the trusted agent runner must start one server process per task and provide a
task-context JSON file outside the agent's writable workspace. The server does
not open a network port.

The example context is for local development only:

```powershell
cargo run -- --task-context examples/task-context.example.json
```

This command waits for an MCP client on stdin/stdout; stdout is reserved for
the MCP protocol. The sample task expires and should not be used as a
production identity.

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

The MCP server stores task metadata and progress history in SQLite. The
database is capped at 128 MiB, task and progress history are each capped at
500 records, and `ready_for_review` tasks are removed after 90 days. Other
task states are retained. The progress tool does not send Telegram messages,
and this prototype is not a complete audit log or production-ready service.

The local database defaults to `data/task-state.sqlite3`; set
`PRESENTOR_MCP_DATABASE_PATH` to use another path. Compose mounts a persistent
named volume at `/data`. SQLite uses a bounded database page count; a rollback
journal can temporarily consume up to another database-sized amount. Compose
does not impose a total volume quota.

## Next implementation milestones

1. Connect the Telegram bot and orchestrator, including chat/user allowlists
   and director approval of task-scope extensions.
2. Add the Telegram bot/orchestrator and a trusted per-task context
   provisioning path; extend SQLite audit coverage beyond progress reports.
3. Implement isolated workspaces, safe repository reads, and allowlisted
   checks.
4. Add the GitHub adapter for task branches and pull requests.
5. Add deployment, cancellation, failure, and security integration tests
   before enabling any additional write actions.

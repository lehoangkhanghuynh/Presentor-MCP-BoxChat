# Presentor MCP BoxChat

Blueprint for a Telegram-based management and reporting interface for software
agents working on company code repositories.

> **Project status:** This repository currently contains the product and agent
> operating rules. The Telegram bot, orchestrator, MCP servers, and agent
> execution environment are design targets, not implemented services.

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

Initial tool surface to design:

| Tool | Purpose | Access |
| --- | --- | --- |
| `tasks.get` | Read task scope, status, and allowed repository. | Read |
| `tasks.report_progress` | Record a progress update or blocker. | Task-scoped write |
| `repositories.read_file` | Read an allowed file within the task workspace. | Read |
| `repositories.list_changes` | Inspect the current task's changed files and diff summary. | Read |
| `repositories.create_pull_request` | Publish the task branch for human review. | Explicit task-scoped write |
| `checks.run` | Run an allowlisted validation command in the isolated workspace. | Restricted execution |
| `checks.get_result` | Read the result of a previously started check. | Read |
| `permissions.request_scope_extension` | Ask the director to extend this task's scope. It does not grant access. | Request only |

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

The agent-specific files point to `RULES.md` so that shared requirements have
one source of truth.

## Development status and next steps

This repository is currently a documentation-only blueprint. No bot, agent
runner, orchestrator, MCP server, deployment configuration, or automated test
suite is present yet.

Suggested implementation milestones:

1. Review and agree on the task model, roles, and custom MCP tool contract in
   [`docs/mcp-contract.md`](docs/mcp-contract.md).
2. Select the Git hosting provider, runtime, transport, and deployment
   environment.
3. Implement bot identity checks, command parsing, and task/status persistence.
4. Build this project's MCP server and task-scoped authorization, starting
   with task reads, progress reporting, and workspace reads.
5. Add isolated agent execution, allowlisted checks, then pull-request creation
   and human approval gates.
6. Test authorization, cancellation, tool failures, prompt injection, and
   secret redaction before enabling write actions.

# Agent Skills and local Graphify

The runner includes two portable Agent Skills in `.agents/skills/`:

- `ponytail` is a local Agent Skills adaptation of the
  [upstream Ponytail skill](https://github.com/DietrichGebert/ponytail), with
  its MIT license included. It guides agents toward small, complete changes
  while keeping validation and safeguards.
- `graphify` guides repository navigation when a local Graphify MCP server is
  configured.

The current Codex runner embeds the Ponytail instructions in each task prompt.
It embeds the Graphify instructions only when the task's local Graphify MCP
server is configured. The skill files follow the Agent Skills folder format so
other runtimes can consume them. Future provider and agent adapters should use
the same `agent_skills::task_instructions` catalog rather than copy rules into
provider-specific prompts.

## Local Graphify MCP

Graphify is optional. Its graph generation and MCP server must run in the same
trusted infrastructure as the repository. This project does not connect to a
hosted Graphify service and does not install Graphify automatically.

Install the official local package with the MCP extra in the runner image or
host, then build a code-only graph in the repository. Follow the official
[Graphify installation and local MCP guide](https://github.com/Graphify-Labs/graphify#connect-your-agent-over-mcp).
Use code-only extraction for repository graphs. Do not configure semantic
extraction with an external model. Store the generated `graph.json` in the
repository so it is present in each task worktree, and keep it current.

Add the following optional section to `agent_runner` in `bot-config.json`:

```json
{
  "executable": "codex",
  "workspace_root": "run/worktrees",
  "max_concurrent_tasks": 2,
  "graphify_mcp": {
    "executable": "graphify-mcp",
    "graph_path": "graphify-out/graph.json"
  }
}
```

The runner starts the configured local MCP executable with the graph file in
the isolated task worktree. It rejects a graph path that resolves outside that
worktree. If Graphify is not configured, tasks continue with the normal
repository tools. Graph data is navigation context only; agents must read
source before editing and must not treat graph results as proof of behavior.

## Tenant agent support boundary

This is the single-tenant Codex runner integration. The existing provider portal
stores encrypted tenant API keys, but task execution still uses the host's
Codex login. Tenant-selected OpenAI, Gemini, or Anthropic execution and
tenant-registered MCP/agent runtimes are not implemented. When added, each
adapter must receive only its tenant's selected provider credential through a
trusted service adapter, and only that tenant's approved MCP tools and skills.
Credentials must never be placed in skill files, agent prompts, or tool
arguments.

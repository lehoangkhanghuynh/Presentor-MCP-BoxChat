---
name: graphify
description: Use a configured local Graphify MCP server to navigate repository structure and trace code relationships.
---

# Graphify repository navigation

Use Graphify only when the task-scoped `graphify` MCP server is available.
Prefer its graph queries for architecture, callers, dependencies, and impact
questions. Check graph freshness and confidence before relying on results, then
read the cited source files before editing. A graph is navigation context, not
proof that code is correct or that every relationship was indexed.

If the Graphify MCP server is unavailable or its graph is stale, continue with
the repository's normal source-reading and search tools. Never install packages,
use hosted Graphify, or send repository contents to an external service as part
of this workflow.

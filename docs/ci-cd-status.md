# CI/CD Status

This page is the project dashboard for automated checks and human-approved
code. Workflow results and pull-request approvals are read live from GitHub;
they are not manually copied into this document.

## Current status

| Area | Status | Details |
| --- | --- | --- |
| Continuous integration | Configured; awaiting first GitHub Actions run after push | Runs Rust checks and a container build for pushes and pull requests. |
| Continuous delivery/deployment | Not configured | No image registry or deployment target has been selected or approved. |
| Human code approval | Tracked in GitHub pull-request reviews | Passing CI is not approval to merge. |

## Pipeline

Workflow: [CI on GitHub Actions](https://github.com/lehoangkhanghuynh/Presentor-MCP-BoxChat/actions/workflows/ci.yml)

![CI status](https://github.com/lehoangkhanghuynh/Presentor-MCP-BoxChat/actions/workflows/ci.yml/badge.svg)

Every push, pull request, or manual workflow dispatch runs these checks:

1. **Rust checks** — formatting, Clippy with warnings denied, unit tests, and a
   release build.
2. **Container build** — validates Compose configuration and builds the
   container image. It does not publish or deploy the image.

The workflow has read-only repository permissions, cancels outdated runs for
the same branch/PR, and sets job time limits.

## Approved code

- [Open pull requests with an approved review](https://github.com/lehoangkhanghuynh/Presentor-MCP-BoxChat/pulls?q=is%3Apr+is%3Aopen+review%3Aapproved)
- [Merged pull requests](https://github.com/lehoangkhanghuynh/Presentor-MCP-BoxChat/pulls?q=is%3Apr+is%3Amerged)
- [All pull requests](https://github.com/lehoangkhanghuynh/Presentor-MCP-BoxChat/pulls)

Approval is recorded by a human GitHub review on the pull request. CI passing
does not approve code, and agents must not approve or merge their own work.

## Repository setup still required

After this workflow is pushed, a repository administrator should configure a
branch ruleset for the protected branch:

- Require pull requests and at least one authorized human approval.
- Require the **Rust checks** and **Container build** status checks.
- Dismiss stale approvals when new commits are pushed.
- Restrict bypass permissions to the director/administrators.

Until that ruleset is enabled, the workflow reports results but GitHub may not
block a merge when a check fails or no approval exists.

## Deployment status

No automatic deployment is configured. Select and authorize a registry and
deployment target before adding any publish/deploy job or related credentials.

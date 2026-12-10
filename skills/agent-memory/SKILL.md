---
name: agent-memory
description: Agent Memory is indexed project memory: search over code, docs, commits and archived Run and Pool results across the family's repositories, plus durable notes. Use it first for any question about project code or history.
---

# Agent Memory

## What it is

Local project memory for a workspace of repositories. It indexes code, docs and
commits (from committed Git snapshots), archives verified Agent Run reports and
Pool decisions, and links them in a graph. Search is hybrid full-text and vector,
falling back to full-text alone when embeddings are unavailable.

## What it lets an agent do

- Ask a whole question and get the best-matching source lines with exact
  coordinates (`memory_search`).
- Read one reference as focused evidence or in full, many references in one
  budgeted call, and follow how code connects across files and repositories:
  callers, callees, routes, contracts (`memory_show`, `memory_pack`, `memory_trace`).
- Check workspace and index state (`memory_status`).
- Record and read durable notes — facts, decisions, conventions, gotchas,
  how-tos, todos and tasks — which also form the family's backlog; the note tools
  are `memory_note_*`.

## Problems it solves

- Cross-repository questions are answered from evidence without grepping each
  repository.
- Findings of earlier agents persist across sessions instead of being rediscovered.
- Results are bounded to a small text budget and carry stable references.

## Boundaries

- It indexes committed snapshots (the default branch plus listed worktrees); uncommitted
  work is not visible and refreshes depend on fetched refs.
- It does not run agents (Agent Run), deliver messages (Agent Bridge — its messages
  are not a source) or watch live state (Agent Hub).
- Excluded or forgotten reports are removed; credential paths are filtered.

## How to reach it

MCP server `agent-memory`; start every project question with `memory_search`
before grep or opening files. Live details live in the MCP instructions and tool
descriptions, and in the notes themselves.

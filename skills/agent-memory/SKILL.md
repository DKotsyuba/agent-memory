---
name: agent-memory
description: "Agent Memory is the shared memory of the project: it finds code, docs, commits and earlier agents' work across all repositories and keeps notes for the next agent. Use it for discovery, history and prior decisions."
---

# Agent Memory

Agent Memory remembers the project for you. It has read every repository, the
commit history and the results of earlier agents, and it keeps notes that
agents leave for each other: decisions, conventions, pitfalls and open tasks.

## Why use it

- You need to find where something is implemented, or why it was done that way.
  One search spans every repository and shows the exact lines.
- You lost context after a reset or compaction and need the current state.
- An earlier agent may already have solved or documented your problem.
- You learned something the next agent should not rediscover.
- You need the open tasks and backlog of the project.

## What you get

- Ranked search results with exact file and line references.
- Several references read in one call, and links between code across repositories.
- A short brief: the notes that matter for your task, or current decisions,
  conventions and open tasks.
- Notes you can add, update or close; they become part of future searches.

## When not to use it

- It shows committed code; for your own uncommitted changes read the files.
- It does not run agents (Agent Run) or deliver messages (Agent Bridge).

## Start here

Known files need no discovery search: read them, local changes and live state
directly. Before changing them, request a brief once for the task, because
decisions and pitfalls are not visible in code: `memory_brief` with `query`
and/or `files`, or `agent-memory brief "<task>" --file <path>`.

Use `memory_search` for discovery, history and decisions. After a reset, reuse a
current brief or request `memory_brief`. Update existing tasks at meaningful
changes. Add notes for new durable findings and decisions. Skip routine steps.
Record a measurement once, in an `experiment` note, and link documents to it
instead of repeating the numbers.

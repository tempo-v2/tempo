# Tempo 2 repository guidance

In an assembled Tempo 2 workspace, start with the workspace's root `AGENTS.md` and read `.planning/agent-guidance/AGENTS.md`.
From a standalone clone, use the [canonical Tempo 2 workspace guidance](https://github.com/tempo-v2/.planning/blob/main/agent-guidance/AGENTS.md).

For Study and Tactics UI changes, follow the [shared exercise feedback contract](docs/study-feedback.md).
Delete replaced UI paths and their callers, state and fallback branches; do not retain them behind a flag or for old tests. Durable receipt recovery does not require retaining an old presentation.

# Activities

The rules are not restated here. They live on the types and the functions that
enforce them, and those comments are the contract:

| Question | Where it is answered |
| --- | --- |
| What does an activity owe the transcript — identity, granularity, purity on replay, partial payloads, size, verbs? | `AgentActivity` in `harness/src/lib.rs` |
| What does each status mean, and which are terminal? | `ActivityStatus`, same file |
| When do I emit which kind, what is its subject, where is its body? | `AgentActivityKind` and its variants, same file |
| How does the shared ACP layer map a call today, and what ids does it use? | `tool_call_activities` in `harness-acp/src/activity.rs` |
| Why is a programmatic name preferred over a title? | `tool_display_name`, same file |
| What does a line look like, and what does expanding it add? | `render_activity` in `tui/src/conversation/activity.rs` |
| Which word leads the line? | `activity_action`, same file |

Read those before mapping a backend's calls. If this file and the code disagree,
the code wins, and this file is wrong.

## Backend dialects

The same operation arrives in different shapes per backend:

| Backend | Signal available |
| --- | --- |
| any ACP agent | `ToolCall.name` (programmatic), `title` (human), `kind`, `rawInput`, `rawOutput`, `content`, `_meta` |
| Mistral Vibe | `_meta.tool_name` (e.g. `bash`, `skill`, `skill.read`), `_meta.skill_name`, `_meta.agent`, `_meta.task`, `_meta.query`, `_meta.child_session_id`; `name` is **not** sent, so its summaries arrive as the display name |
| Claude Code | `name` in `mcp__server__tool` form for MCP tools |
| Codex | internal `guardian_assessment:` calls, hidden by tool call id prefix |

Dialect knowledge belongs in that backend's crate, never in `harness-acp`.

## Gaps

Shapes that land in `ToolCall` today and therefore read as
`Called <human sentence> <raw JSON>`:

| Shape | Wanted |
| --- | --- |
| skill load (`skill`, `skill.read`) | `Loaded skill <name>`, subject from `_meta.skill_name` or `rawInput.name` |
| todo read/write | `Updated <n> todos`, without dumping the todo list |
| user question | nothing, or `Asked <question>`; the dialog already shows it |
| subagent spawn | `Delegated to <agent>`; the child session is the better UI |
| `process.start/stop/output/list/write` | arrives as `execute` and reads `Ran <title>` even for `process.list` |
| worktree create | `Created worktree <name>` |
| scratchpad read/write | without dumping the note body |
| MCP tools of a backend that names them `mcp_server.tool` | `McpCall`, which needs a second naming format |

Fixing these means either a new `AgentActivityKind` variant or a subject field on
an existing one. Prefer the smallest change that covers the shapes a backend
actually emits, and say in the variant's doc comment when it is emitted and what
its subject is.

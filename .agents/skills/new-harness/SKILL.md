---
name: new-harness
description: Load when adding, changing, or reviewing a t2code harness backend — a new harness crate, its ACP wrapper, or the mapping from an agent's tool calls into `AgentActivity`. Covers the crate skeleton, the registration points that are easy to miss, the activity taxonomy, and how to keep backend-specific knowledge out of the shared ACP layer.
---

# Adding a Harness

A harness is what t2code talks to: it lists threads, opens a session, and turns
the backend's events into `t2code_harness` types. Most backends are thin ACP
wrappers; the activity mapping is where the real decisions are.

## 1. Pick the shape

- **ACP adapter** (almost always): the agent speaks Agent Client Protocol, so the
  crate is a wrapper over `t2code_harness_acp`. Eight of the nine existing
  harnesses are ~60 line crates built with `define_acp_harness!`.
- **Native**: no ACP adapter exists. Implement `Harness` yourself
  (`harness/src/lib.rs`), which means `list_threads`, `list_models`,
  `create_thread`, `archive_thread`, `load_thread`, `open_session`, plus `id`
  and `is_installed`. `fork_thread` defaults to an error.

Do not add a second ACP client implementation. `harness-acp` owns the process
handshake, session lifecycle, permission prompts, elicitation, transcript
replay, and activity translation for every ACP backend.

## 2. Create the crate

Copy the closest existing harness rather than starting from scratch:
`harness-mistral-vibe/src/lib.rs` is the minimal template, `harness-codex` shows
the optional macro fields, `harness-antigravity` shows a heavier adapter.
`references/acp-harness.md` has the skeleton with both tests.

## 3. Register it — five places, all required

| Place | What to add | If you forget |
| --- | --- | --- |
| `Cargo.toml` `[workspace] members` | `"harness-<name>"` | the crate is not part of the build |
| `Cargo.toml` `[workspace.dependencies]` | `t2code-harness-<name> = { path = …, version = "0.1.0" }` | dependants cannot reference it |
| `main/Cargo.toml` | `t2code-harness-<name>.workspace = true` | the binary cannot link it |
| `main/src/main.rs` | `use …;` and one `.with_if_installed(<Name>Harness::default())` in the registry chain | the harness never appears in the UI |
| `flake.nix` | `./harness-<name>` in the `fileset.unions` list | `nix build` fails on a missing source dir |

Registry order is the default-selection order: the first installed harness wins
when no harness is chosen. Appending at the end never changes an existing
default.

## 4. Map activities

This is the part that decides whether the transcript looks right, and the rules
are written down in the code. **Read them before mapping anything:**

- `AgentActivity` in `harness/src/lib.rs` — what an activity owes the transcript:
  identity and update semantics, granularity, purity on replay, tolerating a call
  whose arguments have not arrived, size, and who owns the verb.
- `AgentActivityKind` and each of its variants, same file — when to emit the
  kind, which field is the subject, where the body comes from.
- `tool_call_activities` in `harness-acp/src/activity.rs` — how the shared layer
  maps an ACP call today and what ids it hands out.
- `render_activity` in `tui/src/conversation/activity.rs` — what the line and the
  expanded view look like.

Those comments are the contract; this skill is only the map to them. The part
worth repeating, because getting it wrong is invisible until a user complains:

- `ToolCall` is a fallback for a call with no better home, not a default. A
  growing number of calls landing there means a variant is missing.
- The harness supplies the subject, the TUI supplies the verb. A backend's own
  wording (`Loading`, `Ran`) must not travel in `name`, or the line reads
  `Called Loading skill`.
- `input` is not the subject. Raw arguments belong to the expanded view.

`references/activities.md` covers what the code does not: which signal each
backend exposes, and the shapes that still have nowhere good to land.

## 5. Keep dialects in your own crate

Backend-specific formats are the backend's business. The shared ACP layer should
stay generic, so Vibe's `_meta.tool_name` convention or Claude Code's
`mcp__server__tool` naming belongs in that harness's crate, not in
`harness-acp`.

The macro already has slots for this — `hidden_tool_call_id_prefixes` (codex
hides its internal `guardian_assessment:` calls), `elicitation_hooks` (codex,
antigravity), `initialize_meta`. Follow that pattern: add a macro field and an
`AcpHarness::with_…` setter rather than an `if id == "some-backend"` branch
inside `harness-acp`.

## 6. Verify

- `cargo test -p t2code-harness-acp` — the activity translation tests live there.
- The new crate needs at least three tests: default command and identity, the
  `.with_command` override, and one representative tool call mapping to the
  activity you expect. Copy the tests in `harness-mistral-vibe/src/lib.rs`.
- `cargo test --all` and `nix build` — the second catches the flake fileset.
- `AgentActivityKind` matches are exhaustive, so the compiler is the checklist
  whenever a kind is added or changed. Trust it over any table, this one included.

# t2code

Minimal TUI meta-harness for agents written in rust.

## Why is it called t2code?

Its called t2code

## Supported harnesses

- Codex through [codex-acp](https://github.com/agentclientprotocol/codex-acp)

## Getting started

Install and log in to Codex CLI. Install `codex-acp` from its
[releases](https://github.com/agentclientprotocol/codex-acp/releases) or through npm:

```sh
npm install --global @agentclientprotocol/codex-acp
```

Install `t2code` with `cargo install`:

```sh
cargo install t2code
```

To run `t2code`, just execute the `t2code` binary:

```sh
t2code
```

Both `codex` and `codex-acp` must be on `PATH`. Use `--codex-acp /path/to/codex-acp`
to select another adapter executable. t2code does not download an adapter at runtime.

## Harness architecture

`harness` contains the app's backend interface. `harness-acp` implements it with
the `agent-client-protocol` Rust SDK, including its stdio process transport.
The connection stays alive between prompts and routes updates and permissions
to each session. Dropping the harness closes the connection and its agent process.

An ACP agent can use the shared implementation with its own command:

```rust
use t2code_harness_acp::AcpHarness;

let harness = AcpHarness::new("gemini", "Gemini", "gemini", ["--experimental-acp"]);
```

`harness-codex` configures that implementation for `codex-acp`. It keeps the native
Codex catalog for model labels and falls back to native deletion with older adapters.
The adapter uses Codex thread IDs, so saved conversations keep their existing IDs.

ACP follow-ups wait for the current prompt to finish before starting another prompt.
Codex adapter versions 2.13.0 and later can instead inject them into the active turn
through the advertised steering extension. If the turn has already ended, t2code
starts a normal prompt. This keeps completion and cancellation under the same run.
Queued prompts remain pending until the agent emits output, requests permission,
or returns a successful prompt response. Allow and Deny select the corresponding
one-time permission options. If that option is absent, the request is cancelled.

Session listing, history loading, and deletion require the corresponding advertised
ACP capabilities. The client does not advertise filesystem or terminal callbacks;
agents must perform those operations themselves.

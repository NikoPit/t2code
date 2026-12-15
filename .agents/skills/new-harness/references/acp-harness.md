# ACP harness crate

Copy `harness-mistral-vibe` and rename. That crate is deliberately minimal: no
adapter-specific behaviour, only identity and a default command.

## `Cargo.toml`

```toml
[package]
name = "t2code-harness-<name>"
version.workspace = true
edition.workspace = true

[dependencies]
t2code-harness-acp.workspace = true

[dev-dependencies]
t2code-harness.workspace = true
tempfile.workspace = true
tokio.workspace = true
```

Add `agent-client-protocol.workspace = true` and `serde_json.workspace = true`
to `[dependencies]` only when the crate needs the protocol types itself, for
example to pass `initialize_meta` (see `harness-codex`) or to write an
elicitation hook.

## `src/lib.rs`

```rust
//! <Name> harness implemented as a thin wrapper over `t2code-harness-acp`.

t2code_harness_acp::define_acp_harness! {
    /// <Name> exposed through its Agent Client Protocol (ACP) adapter (`<cmd>`).
    pub struct <Name>Harness {
        id: "<name>",
        display_name: "<Name>",
        default_command: "<cmd>",
        default_args: [],
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use t2code_harness::Harness;
    use t2code_harness_acp::AcpHarness;

    use super::*;

    #[test]
    fn defaults_to_the_adapter_with_the_harness_identity() {
        let harness = <Name>Harness::default();
        assert_eq!(harness.id(), "<name>");
        assert_eq!(harness.display_name(), "<Name>");
        assert_eq!(harness.acp().config().command(), Path::new("<cmd>"));
        assert!(harness.acp().config().arguments().is_empty());
    }

    #[test]
    fn supports_overriding_the_adapter_command_and_args() {
        let harness = <Name>Harness::with_command("/usr/local/bin/<cmd>", ["--verbose"]);
        assert_eq!(
            harness.acp().config().command(),
            Path::new("/usr/local/bin/<cmd>")
        );
        assert_eq!(harness.acp().config().arguments(), &["--verbose"]);
    }

    #[test]
    fn from_acp_preserves_env_and_applies_the_harness_identity() {
        let harness = <Name>Harness::from_acp(
            AcpHarness::new("<cmd>").arg("--verbose").env("SOME_KEY", "value"),
        );
        assert_eq!(harness.id(), "<name>");
        assert_eq!(
            harness.acp().config().environment().get("SOME_KEY").map(String::as_str),
            Some("value")
        );
    }
}
```

## Optional macro fields

Everything after `default_args` is optional:

```rust
default_args: ["--something"],

// Hide calls whose tool call id starts with this prefix (codex uses it for
// adapter-internal calls that are not part of the conversation).
hidden_tool_call_id_prefixes: ["internal_:"],
```

```rust
// Adapter-specific clarification handling; see harness-codex/src/elicitation.rs
// for a worked example of both functions.
elicitation_hooks: t2code_harness_acp::ElicitationHooks {
    request_options: elicitation::request_options,
    reply_text: elicitation::reply_text,
},

// Sent during `initialize`; used for protocol-level feature negotiation
// (codex advertises editor capabilities here).
initialize_meta: my_client_meta(),
```

`hidden_tool_call_id_prefixes` can also be set through
`AcpHarness::hide_tool_call_id_prefix` when the harness is built by hand.

## Registration checklist

Also update `Cargo.toml` (members and `[workspace.dependencies]`),
`main/Cargo.toml`, the registry chain in `main/src/main.rs`, and the
`fileset.unions` list in `flake.nix`. See `SKILL.md` step 3 for what breaks when
one is missed.

## When the adapter needs its own mapping

If the adapter dictates how calls should be displayed (for example Vibe sending
`_meta.tool_name` instead of `name`), add a field to the macro and a setter on
`AcpHarness` rather than branching on the harness id inside `harness-acp`. The
existing optional fields above are the precedent: the shared layer stays generic
and each backend declares its own dialect.

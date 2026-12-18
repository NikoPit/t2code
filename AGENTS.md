# Pull requests

When the users asks you to do a change, after your done, create a PR, unless the user explicitly asks you not to.

A PR should contain:

- A closing keyword pointing at the issue it resolves, such as `Closes #123`
- Short description
- Tests you have ran

# Checks

Run the checks below before opening a PR:

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets`
- `cargo test --workspace`

# Documentation

| File | Purpose |
| --- | --- |
| [README.md](README.md) | Project overview, basic information, and getting started. Do not document specific feature behavior. |
| [docs/configuration.md](docs/configuration.md) | Configuration options only. Do not document specific feature behavior. |

# Naming

- A steer is a message injected into a turn that is already running. Backends report it through `RunEvent::SteerAccepted` or `RunEvent::SteerRejected`.
- Do not call steering a follow-up, and do not call it an interrupt. Cancelling a turn is what interrupts it.

# TUI design

- Do not show hints for obvious controls, such as using the up and down keys to move through a list or pressing Esc to exit.
- Do not add a title to a window when its purpose is clear from its content.

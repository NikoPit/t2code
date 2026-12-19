# Workflow

When the user asks you to make a change, open a pull request when you are done unless the user explicitly asks you not to.

When working in a git worktree:

1. Keep your changes on a branch in the worktree. Do not commit directly to `master`.
2. Commit your changes and push the branch to `origin`.
3. Open a pull request targeting `master`. Do not merge the branch into `master` locally.

Follow [.github/pull_request_template.md](.github/pull_request_template.md). A PR should contain:

- A closing keyword such as `Closes #123`, if it resolves an issue
- Short description
- Tests you have ran
- A `Try it` command for the branch you pushed, as the template describes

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

# t2code

Minimal TUI meta-harness for agents written in rust.

## Why is it called t2code?

Its called t2code

## Supported harnesses

- Codex CLI

## Getting started

First, install `t2code` with `cargo install`:

```sh
cargo install t2code
```

To run `t2code`, just execute the `t2code` binary:

```sh
t2code
```

## Configuration

The configuration file for t2code is stored at:

- Linux: `$XDG_CONFIG_HOME/t2code/config.toml`, or `~/.config/t2code/config.toml` when `XDG_CONFIG_HOME` is unset.
- macOS: `~/Library/Application Support/com.NikoPit.t2code/config.toml`.
- Windows: `%APPDATA%\NikoPit\t2code\config.toml`.

For all of the configuration options, see [the configuration reference](docs/configuration.md).

For all keyboard and mouse controls, see [the controls reference](docs/control.md).

<!--TODO: mentioning how it needs you to have the harness already installed on your system depending on which harness your using in t2code-->

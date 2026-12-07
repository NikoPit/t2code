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

t2code reads an optional TOML configuration file from `$XDG_CONFIG_HOME/t2code/config.toml`. When `XDG_CONFIG_HOME` is not set, it reads `~/.config/t2code/config.toml`. See [the configuration reference](docs/configuration.md) for available options.

<!--TODO: mentioning how it needs you to have the harness already installed on your system depending on which harness your using in t2code-->

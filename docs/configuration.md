# Configuration

t2code reads an optional TOML file named `config.toml` from its platform-specific configuration directory. The path follows the operating system's standard conventions:

- Linux: `$XDG_CONFIG_HOME/t2code/config.toml`, or `~/.config/t2code/config.toml` when `XDG_CONFIG_HOME` is unset.
- macOS: `~/Library/Application Support/com.NikoPit.t2code/config.toml`.
- Windows: `%APPDATA%\NikoPit\t2code\config.toml`.

t2code uses defaults when the file does not exist.

Create the directory and file, then add the options you want to change. For example:

```toml
auto_approve_requests = false
```

## Options

### `auto_approve_requests`

Boolean, defaults to `false`. When set to `true`, t2code automatically allows Codex command execution and file change approval requests. When `false`, t2code asks for a decision in the TUI.

```toml
auto_approve_requests = true
```

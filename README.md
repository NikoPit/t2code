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

<!--TODO: mentioning how it needs you to have the harness already installed on your system depending on which harness your using in t2code-->

## Thread worktrees

Press `w` in the thread menu to toggle worktrees for new threads. The footer shows
`Worktree: on [w]` or `Worktree: off [w]`. The setting starts off and is saved per
Git repository across restarts. All worktrees of a repository share the setting.
Outside a Git repository, the footer shows `Worktree: unavailable`.

With worktrees enabled, `n` creates a unique `t2code/thread-*` branch and a worktree
at the current `HEAD`. The worktree lives in `t2code/worktrees` inside Git's shared
directory, normally `.git/t2code/worktrees`. Starting t2code in a repository
subdirectory keeps that relative directory in the new worktree. Uncommitted and
untracked files stay in the original checkout. Git must be available on `PATH`.

Existing threads keep their saved working directory. A creation error appears in
the thread menu. If thread creation fails after Git creates the worktree, the
error includes the worktree path. Deleting a thread leaves its worktree and branch
in place. Use `git worktree remove <path>` and `git branch -d <branch>` when you
are ready to remove them.

The preference is stored in `$XDG_STATE_HOME/t2code/worktree-settings.json`, or
`~/.local/state/t2code/worktree-settings.json` when `XDG_STATE_HOME` is unset.

# Updating tools for the two-command API

Update every invocation in scripts, aliases, editor tasks, agent instructions
and CI configuration. Removed commands exit with status 2 and a migration
message. Run `jato --help` to check the installed interface.

| Previous use | Current command |
| --- | --- |
| Build while editing, including worktrees | `jato dev build` or `jato dev` |
| Check, lint or run during development | `jato dev check`, `jato dev clippy`, `jato dev run` |
| Reuse previous test passes while editing | `jato dev test` |
| Validate a package or workspace with live tests | `jato cargo test` with the required selectors |
| Produce a release binary | `jato cargo build --release` |
| Run a benchmark with project settings | `jato cargo bench` |
| Format, clean, fetch, package or run another Cargo command | Run Cargo directly |

Use the project's normal rust-analyzer and editor tools for language
services. Remove old Jato LSP, watch, diagnostic and cache-administration
commands from automation. A build trace is available with `JATO_LOG=debug`.

The development target is private. Run programs with `jato dev run`.
Consumers that expect a stable artifact under Cargo's configured target
should build with `jato cargo build`. Use `--message-format=json` to read
the actual artifacts Cargo reports when needed.

Keep existing caches. The new observation generation retires incompatible
records. Initial builds can take longer while Jato records the new ones.
Refresh installed skills from this checkout with `./scripts/install-skill`.

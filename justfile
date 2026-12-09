set positional-arguments

default:
    @just --list

# Install jato and update coding-agent skills (Claude Code, Codex, Pi, Antigravity).
install: install-bin install-agent-skills

# Build and install the jato binary from this checkout.
install-bin:
    cargo install --locked --path . --force

# Install or update the Jato skill for Claude Code, Codex, Pi, and Antigravity CLI.
install-agent-skills *args:
    ./scripts/install-skill --force "$@"

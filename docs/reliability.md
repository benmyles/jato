# Jato reliability checklist

The two build modes are `jato dev` for fast feedback and `jato cargo` for
the project's own settings and fresh test results. Cargo owns the plan.
A development skip reports historical evidence. Only live tests supply
the release verdict. Account setup has its own command,
`jato install-agent-kit [--uninstall]`.

## 1. Define the two workflows

- [x] Trace stale results, false passes and misplaced files through the history.
- [x] Retain six Cargo actions in each mode. Give obsolete commands a migration error.
- [x] Remove the editor, watcher, direct-launch and diagnostic interfaces.
- [x] Preserve explicit package, feature, profile and test selections.
- [x] Set a fast dev profile for the workspace and dependencies. Measure it on Olo.
- [x] Update the documentation, agent skill, benchmarks and upgrade path.
- [x] Embed the skill in the binary and remove the standalone installer and its Just recipe.
- [x] Test installation, automatic replacement and removal from a copied executable.

## 2. Isolate writable build state

- [x] Require file cloning. Check plain Cargo fallback on separate workspace, cache and target mounts.
- [x] Give each checkout a private target and lock it through Cargo's lifetime.
- [x] Publish a complete generation only on success and recover after interruption.
- [x] Restore into independent writable files. Verify recorded objects and reject damage.
- [x] Let self-contained worktrees use common paths starting with the first checkout.
- [x] Test real clones, worktrees, simultaneous writers and backdated edits.
- [x] Check that an unchanged sibling hits while the changed crate and its reader rebuild.
- [x] Exercise shared storage ownership, migration and bounded eviction.

## 3. Track the work actually performed

- [x] Bind commands to their executable, environment, roots, arguments and creation mask.
- [x] Invalidate dependent records together when observation semantics change.
- [x] Preserve file modes and reject external effects and incomplete observation.
- [x] Verify compiler selection after same-size replacements with preserved dates.
- [x] Check a warm target before launching a program. Never retry a program after it ran.
- [x] Verify generated files on a live run without rerunning unchanged build scripts.

## 4. Test the two execution policies

- [x] Keep Cargo in charge of launching tests and running project runners.
- [x] Skip matching dev invocations only after observing a previous successful execution.
- [x] Distinguish filters, compile-only builds, changed inputs and runtime failures.
- [x] Decline test passes on locks, stdin reads, sockets, effects or incomplete observation.
- [x] Exercise a two-crate edit, explicit skips and repeated live Cargo runs.
- [x] Compare results across generated command histories and independent Cargo projects.

## 5. Qualify and deliver

- [x] Remove stale configuration, reporting, benchmarks and instructions.
- [x] Verify the installer and benchmark helpers on the build server.
- [ ] Check formatting, Clippy and the locked suite with the pinned nightly and mold.
- [ ] Repeat with kernel observation, packed storage and Rust 1.89.
- [x] Run new random histories with stops, mixed Cargo commands and lockfile changes.
- [ ] Resolve discrepancies and repeat the affected checks.
- [ ] Verify the final commit, update the journal and confirm the remote branch.

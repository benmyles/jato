# Jato reliability plan

Make the result of a Cargo command dependable across edits, failures and
worktrees. Put the fastest reuse in build directories Jato owns. Keep an
ordinary Cargo project usable with existing targets and settings.

Cargo owns selection, resolution, script execution and the final verdict.
In managed mode every invocation starts with a fresh private target. Only a
complete matching observation may populate it. A failed build restores the
previous generation. An interrupted build recovers before its next use.
A shared namespace gives self-contained worktrees a common location on
Linux. It changes the paths visible to the build and requires explicit opt-in.
Run and test always execute live. Arbitrary programs that depend on clocks,
chance or external services need live execution without caching.

## 1. Establish the boundaries

- [x] Trace false passes, misplaced files and stale records through the history.
- [x] Separate exact replay, a possible starting point, and a live execution.
- [x] Map the build server, available filesystems, compilers and test fixtures.
- [x] Define what a managed build can guarantee and what forces live Cargo.

## 2. Build in an isolated target

- [x] Select managed operation explicitly and preserve Cargo selections.
- [x] Give each checkout a private working directory and serialize its writers.
- [x] Publish a complete generation only after success. Preserve its predecessor on interruption.
- [x] Restore from an immutable record into independent writable files.
- [x] Prevent an existing target, earlier failure or different selection from lending unverified freshness.
- [x] Exercise empty, edited, failed, interrupted and concurrent builds on real projects.
- [x] Give self-contained worktrees a common view while keeping their output directories physically separate.
- [x] Prove sharing with a second checkout and a divergent backdated edit.

## 3. Decide what can be reused

- [x] Centralize admission for exact hits, continuations and direct execution.
- [x] Keep Cargo in charge of changed selections and uncertain plans.
- [x] Record the environment that a process sees. Remove speculative reuse from the trusted path.
- [x] Invalidate old observations and all records that could depend on them.
- [x] Keep test execution live by default. Require an explicit contract for cached passes.
- [x] Check compiler identity even after an in-place replacement preserving dates.
- [x] Observe changes to file mode and refuse to lose a persistent effect.

## 4. Test sequences and failure recovery

- [x] Compare multiple command histories to Cargo in independent targets.
- [x] Include upgrades, backdated edits, script inputs, test environments and tool changes.
- [x] Require an unchanged sibling crate to hit when a backdated change rebuilds its dependent.
- [ ] Verify isolation, race handling, bounded storage and cleanup.
- [ ] Test on both sides of a cache hit, with a missing prerequisite and a damaged one.
- [ ] Measure the cost of conservative decisions on representative edit loops.

## 5. Qualify and deliver

- [ ] Review integration, simplify the user documentation and update the work journal.
- [ ] Run formatting, Clippy and the locked suite, including kernel observation and packed storage.
- [ ] Check Rust 1.89, the pinned nightly, mold, installer and benchmark helpers.
- [ ] Run fresh random histories with interruptions, mixed Cargo commands and lockfile changes.
- [ ] Minimize discrepancies, fix them, and rerun the affected checks.
- [ ] Commit milestones, push, and confirm the tested revision on the remote.

# Jato reliability plan

Make the result of a Cargo command dependable across edits, failures and
worktrees. Put the fastest reuse in build directories Jato owns. Keep an
ordinary Cargo project usable with existing targets and settings.

## 1. Establish the boundaries

- [x] Trace false passes, misplaced files and stale records through the history.
- [x] Separate exact replay, a possible starting point, and a live execution.
- [ ] Map the build server, available filesystems, compilers and test fixtures.
- [ ] Define what a managed build can guarantee and what forces live Cargo.

## 2. Build in an isolated target

- [ ] Select managed operation explicitly and preserve Cargo selections.
- [ ] Give each checkout a private working directory and serialize its writers.
- [ ] Publish a complete generation only after success. Preserve its predecessor on interruption.
- [ ] Restore from an immutable record into independent writable files.
- [ ] Prevent an existing target, earlier failure or different selection from lending unverified freshness.
- [ ] Exercise empty, edited, failed, interrupted and concurrent builds on real projects.

## 3. Decide what can be reused

- [ ] Centralize admission for exact hits, continuations and direct execution.
- [ ] Keep Cargo in charge of changed selections and uncertain plans.
- [ ] Record the environment that a process sees. Remove speculative reuse from the trusted path.
- [ ] Invalidate old observations and all records that could depend on them.
- [ ] Keep test execution live by default. Require an explicit contract for cached passes.
- [ ] Check compiler identity even after an in-place replacement preserving dates.
- [ ] Observe changes to file mode and refuse to lose a persistent effect.

## 4. Test sequences and failure recovery

- [ ] Compare multiple command histories to Cargo in independent targets.
- [ ] Include upgrades, backdated edits, script inputs, test environments and tool changes.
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

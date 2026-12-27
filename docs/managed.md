# How dev builds work

Use `jato dev build` in the original checkout and every worktree. Jato
never counts worktrees to decide whether to change the build environment.
Adding a worktree leaves existing targets and the cache intact.

## Storage check

Before claiming a checkout, Jato tries to clone a temporary file on each
filesystem it will use. A dev target lives beside the cache. The Cargo
mode checks the target selected by Cargo. If cloning is unavailable, both
commands warn and hand the original action and arguments to plain Cargo.
The private target, profile changes and test history below then stay idle.

## One writer per checkout

The canonical workspace and cache paths identify a private directory
beside the cache. Its ownership marker and lock protect the current
generation. A writer moves the previous generation aside, creates an
empty one and runs Cargo or restores a complete matching build. Success
commits the new generation. Failure rolls back. After an interruption,
the next command takes the lock and recovers before doing any work.

Artifact paths in Cargo's JSON output refer to that generation. The next
dev command can replace it as soon as the lock is released, even if it
only checks a different package. Use `jato dev run` to execute a binary
while the lock is held.

If overlapping builds need separate copies of a standalone program, let
Cargo invoke a target runner to copy it before the command returns. For
example, make this script executable on an x86_64 GNU/Linux host.

```sh
#!/bin/sh
set -eu
cp --reflink=auto -- "$1" "${OUT:?choose a unique output file}"
```

```sh
OUT="$PWD/saved-cli" CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="$PWD/copy" \
  jato dev run --bin cli
```

Use an absolute runner path without spaces and a different destination
outside the private target for each invocation. The runner replaces the
normal launch. The copy excludes shared libraries and runtime resources.

Dev keeps the outer Cargo's build directory in the private target. A
build script can give each nested Cargo a separate `--target-dir` for
its own artifacts, intermediate files and locks. Cargo settings that
explicitly redirect those nested builds still apply.

An earlier writable target supplies no evidence for a cache hit. A whole
build and a compilation each have their own record. On a whole miss,
Cargo plans from scratch and Jato can answer the individual compiler
commands it actually requests. A compiler probe started by a build
script stays in the observation of that script. An unrecordable command
can still succeed.

Private working files are outside the object cache's budget. Allow space
for the previous build and the one in progress. Keep personal files out
of these directories. Build scripts, programs and tests have normal
access to your machine. Changes outside the private target, including
lockfile updates, are outside rollback.

## Reuse across worktrees

On supported Linux hosts Jato can give an entire Git checkout and its
private target consistent names in a user and mount namespace. Cargo,
the compiler, scripts and the observer all see those names. The files
are still private to each checkout. Without namespace support the build
can use its own physical paths, which can reduce sharing. Jato also keeps
physical paths for explicit manifests, machine-readable artifact messages
and inherited Cargo settings that would change in the shared view.

Names embedded by `env!("CARGO_MANIFEST_DIR")`, `OUT_DIR` and debug info
can refer to that view. Use `jato dev run` to run a program there. For
projects that depend on paths outside the repository or need real names
at runtime, use `jato cargo`. Use that mode too for workspace-specific
target directories and explicit output overrides.

## Private and shared evidence

A dev recipe includes the actual command, working directory, executable
identity, environment and creation mask. Jato removes the shell's
previous directory from the shared build's environment and sets `PWD`
to the directory Cargo sees. A session-specific environment value can
still cost a cache hit. Reuse requires matching observations, including
missing names, directory listings and file contents. A network connection,
an incomplete observation or an output outside the private target rules
out recording the build.

A test pass has a different identity. It starts with the bytes of the
executable Cargo actually launched. A previous pass can save the work
of a development run, subject to the [test policy](../README.md#what-a-skipped-test-means).
It cannot supply the verdict for a `jato cargo test` invocation.

# Managed builds

Run `jato managed build` in the same place you run Cargo. To use this policy
for a whole shell or job, set `JATO_MANAGED=1` before the ordinary Jato
build, check, Clippy, run, bench or test command. Each workspace has a
private target beside the cache. Checkouts using one cache have separate
locks and separate writable files.

```sh
jato managed check --workspace --locked
jato managed test -p parser --lib
jato managed build --release
"$(jato managed path)/release/my-program"
jato managed clean
```

`jato managed path` waits for the current writer, recovers interrupted
work and prints the absolute target. The path stays the same. Its contents
belong to the last successful command here, including the selection and
profile of that command. Read them after the build ends and before starting
another one. Keep your own files elsewhere. `jato managed clean` removes the
working files, leaving the object cache and ordinary Cargo target intact.

## What a hit means

Jato moves the last successful target aside under the checkout lock. A
matching command can restore a complete recorded build into the empty
target. It checks the literal arguments, working directory, environment,
compiler and observed inputs. Missing objects, a new selection or changed
inputs leave Cargo an empty target to plan in. Independently verified
compiler results can still save work. A build that cannot be recorded can
succeed normally. A failed build restores the previous files. After a kill,
the next managed command recovers them before proceeding.

Cargo runs programs, tests and benchmarks live. A command that only builds
test binaries with `--no-run` can itself have a build hit. Direct diagnostic
plans are separate and cannot authorize a managed build.

The managed target overrides Cargo's environment and project directory
settings. Omit command-line output directory overrides. Use ordinary Jato
when you need to write into an existing target, preserve an incremental
script's working files across edits, or run a command outside this list.

## Assumptions and limits

Use this mode for deterministic projects. The observer sees files, directory
listings and failed lookups. A program can also depend on a clock, chance,
process scheduling, an inherited resource or a machine service. Observation
alone cannot guarantee repeatability. Keep such jobs live with
`JATO_DISABLE=1 jato managed build`. Jato's own transport variables and file
descriptors are private. Do not give them meaning in a project.

This is isolation of build state, not a sandbox for untrusted code.
Workspace edits by Cargo, including a lockfile update, and side effects
outside the target are not rolled back. Use a private cache and leave
the managed directory to Jato. Provision space for both the current and
previous target during a command. The working target, like a normal Cargo
target, is outside the object cache's size limit.

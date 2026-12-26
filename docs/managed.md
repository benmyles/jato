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

## Share across worktrees

Use the same cache and run `jato managed --shared check --workspace` in each
self-contained checkout. Each process enters its own Linux mount namespace.
It sees the checkout as `work` and the writable generation as `build` under
a fixed directory beside the cache. The compiler, scripts and the observer
use those same paths. The real target and its lock belong to the checkout.
Changing a visible environment value, even a session identifier, can still
cause a miss.

This changes what `env!("CARGO_MANIFEST_DIR")`, `OUT_DIR`, absolute debug
paths and searches above the workspace see. Keep external path dependencies
and settings in mind. Use ordinary managed builds when the original location
matters. Start a shared command inside its workspace, use a relative
`--manifest-path` if needed, and put the cache outside the workspace.
The command fails if the kernel will not grant a private user and mount
namespace. It never silently changes those paths on a retry.

Run a program that relies on the shared paths with
`jato managed --shared run`. Those paths are only mounted for that command
and its descendants. A binary under the directory printed by `jato managed path` may need
them at runtime. Use `jato managed --shared test` for tests of this view.
`jato managed diag` checks through Cargo with literal paths. Combining it
with `--no-fallback` reports that the check is incomplete.

## What a hit means

Jato moves the last successful target aside under the checkout lock. A
matching command can restore a complete recorded build into the empty
target. It checks the literal arguments, working directory, environment,
compiler and observed inputs. Missing objects, a new selection or changed
inputs leave Cargo an empty target to plan in. Independently verified
compiler results can still save work. For example, if an application uses
two libraries and you change one, Cargo asks for both. Jato can answer
the unchanged library from its own record while the changed library and
the application compile. Set `JATO_WHOLE_BUILDS=0` to exercise this path
on every invocation. A build that cannot be recorded can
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

Build scripts and tests still have your normal access to the machine.
Workspace edits by Cargo, including a lockfile update, and side effects
outside the target are not rolled back. Use a private cache and leave
the managed directory to Jato. Provision space for both the current and
previous target during a command. The working target, like a normal Cargo
target, is outside the object cache's size limit.

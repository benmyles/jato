# Upgrading Jato

## Absolute file names across checkouts in 0.22.142

An absolute path in a copied source file or a build script can still name the original checkout. Earlier versions could reuse a result after checking only the copy. That could hide a compile error, miss a newly created file or change what a program prints for `file!()`.

Jato keeps track of the names it observes before resolving them. This includes reads through a directory handle, a new working directory, and checks for symbolic links. For an ordinary file read by a build script it checks both the original name and the corresponding file here. It can run just the affected script and its dependents again. A Rust compiler reading a file under a root by its literal absolute path can depend on the compiler’s mapping of that name. Jato keeps that result at that location, even if both files have the same bytes. This can cost a compilation when generated source includes another file by absolute name.

A build can use a script that fails to find a link, or a procedural macro that checks a source file’s type. A new link at the original path invalidates that result. An ordinary edit to that source can still use direct diagnostics in the same checkout. Build scripts retain their full content checks.

On hosts without private target mounts, rustc sometimes opens a dependency by its original absolute name. The same file can also be read by `include_bytes!`. If you remove the old target, Jato may need to rebuild the consumer. It can still restore the dependency itself. For a direct check in a second worktree, Jato runs the compiler again if it cannot verify the metadata at its original path. After the first target has been removed, rustc can still check and reuse saved queries for ordinary Rust libraries.

Jato also keeps the compiler’s target directory and its communication sockets on separate file descriptors. This fixes a rare `Bad file descriptor` error when many files are already open.

Repeat affected checks after upgrading, with whole builds enabled. If you use `JATO_WHOLE_BUILDS=0`, use a fresh target for the repeat or enable whole builds for that selection. Otherwise Cargo may consider the old files fresh. The first build can do extra work while Jato replaces earlier records with workspace or target inputs.

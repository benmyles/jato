//! What a compiler command's arguments and environment say about it.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Parallel linker detected from a `rustc` command line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParallelLinker {
    #[default]
    None,
    /// `mold` invoked through a C compiler driver (`-C link-arg=-fuse-ld=mold`).
    MoldViaDriver,
    /// `mold` invoked directly as `-C linker=mold` / `ld.mold`.
    MoldDirect,
    /// `lld` / `rust-lld`.
    Lld,
}

/// What the arguments say about a rustc command. None of it decides whether
/// a result is right; it only says where to look and what to leave out.
#[derive(Default)]
pub struct Facts {
    pub name: String,
    pub source: Option<PathBuf>,
    /// A path inside the target directory.
    pub hint: Option<PathBuf>,
    pub incremental: Option<PathBuf>,
    pub search: Vec<PathBuf>,
    /// The machine named by `--target`, when there is one.
    pub machine: Option<OsString>,
    /// Those of `search` given for the libraries of dependencies alone
    /// (`-L dependency=`), with the position of the argument naming each.
    pub dependencies: Vec<(usize, PathBuf)>,
    pub reads_stdin: bool,
    pub width: Option<u16>,
    pub ansi: bool,
    pub json: bool,
    pub native_cpu: bool,
    pub keeps_real_paths: bool,
    /// `--remap-path-scope` (or `-Z remap-path-scope`) was specified without
    /// `all`, so `rustc` keeps unremapped real paths in `.rmeta` / `.rlib`
    /// even when `--remap-path-prefix` is passed.
    pub partial_remap_scope: bool,
    /// The crates named on the command line.
    pub externs: Vec<PathBuf>,
    /// The command produces something other than a Rust library: a
    /// program, a test, or a library with other crates' code in it.
    pub links: bool,
    /// Whether `--crate-type` was specified explicitly on the command line.
    pub has_crate_type: bool,
    /// Whether `--emit` was specified explicitly on the command line.
    pub has_emit: bool,
    /// The ordinary dep-info output in --out-dir, with its codegen suffix.
    pub dep_info: bool,
    pub extra_filename: String,
    /// Whether `--emit` includes `link` (code generation / archive / binary)
    /// rather than metadata-only `cargo check` / `clippy`.
    pub emits_link: bool,
    /// Whether `--crate-type` requests a Rust library archive (`lib` or `rlib`).
    pub emits_rlib: bool,
    /// rustc was asked to compile a test harness. Used for storage reporting.
    pub test_harness: bool,
    pub unpacked_debug: bool,
    pub parallel_linker: ParallelLinker,
    pub linker_threads_explicit: bool,
    /// Arguments left out of the command's identity, and the one whose
    /// colour setting is.
    pub skipped: Vec<usize>,
    pub json_at: Option<usize>,
    /// Where the source file, the output directory and the directory for
    /// incremental state stand among the arguments: the argument that
    /// holds each path, which for the last two may follow `name=`.
    pub source_at: Option<usize>,
    pub out_dir_at: Option<usize>,
    pub incremental_at: Option<usize>,
}

const TAKES_VALUE: &[&str] = &[
    "--crate-name",
    "--crate-type",
    "--edition",
    "--emit",
    "--print",
    "--cfg",
    "--check-cfg",
    "-L",
    "-l",
    "--extern",
    "--sysroot",
    "--out-dir",
    "-o",
    "--explain",
    "--target",
    "-C",
    "--codegen",
    "-Z",
    "-A",
    "--allow",
    "-W",
    "--warn",
    "-D",
    "--deny",
    "-F",
    "--forbid",
    "--force-warn",
    "--cap-lints",
    "--error-format",
    "--json",
    "--color",
    "--diagnostic-width",
    "--remap-path-prefix",
    "--remap-path-scope",
    "--env-set",
];

impl Facts {
    pub fn parse(args: &[OsString], cwd: &Path) -> Self {
        let mut facts = Facts::default();
        let mut named_output = false;
        let mut widths = 0;
        let mut width_tokens = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let at = i;
            let Some(arg) = args[i].to_str() else {
                i += 1;
                continue;
            };
            i += 1;
            // Split `--flag=value`, `-Cvalue` and `--flag value` alike.
            let (flag, value, wide) = if TAKES_VALUE.contains(&arg) {
                let value = args.get(i).and_then(|v| v.to_str());
                i += 1;
                (arg, value, true)
            } else if let Some((flag, value)) = arg
                .split_once('=')
                .filter(|(flag, _)| flag.starts_with("--") && TAKES_VALUE.contains(flag))
            {
                (flag, Some(value), false)
            } else if let Some(flag) = ["-C", "-L", "-Z"].iter().find(|f| arg.starts_with(**f)) {
                (*flag, Some(&arg[2..]), false)
            } else {
                if arg == "-" {
                    facts.reads_stdin = true;
                } else if arg == "--test" {
                    facts.links = true;
                    facts.test_harness = true;
                } else if arg.starts_with("-o") {
                    named_output = true;
                } else if !arg.starts_with('-') && arg.ends_with(".rs") && facts.source.is_none() {
                    facts.source = Some(cwd.join(arg));
                    facts.source_at = Some(at);
                }
                continue;
            };
            let Some(value) = value else { continue };
            let tokens = if wide { vec![at, at + 1] } else { vec![at] };
            match flag {
                "--crate-name" => facts.name = value.to_owned(),
                "--target" => facts.machine = Some(value.into()),
                "--crate-type" => {
                    facts.has_crate_type = true;
                    for kind in value.split(',') {
                        facts.emits_rlib |= matches!(kind, "lib" | "rlib");
                        facts.links |= !matches!(kind, "lib" | "rlib");
                    }
                }
                "--emit" => {
                    facts.has_emit = true;
                    for item in value.split(',') {
                        facts.dep_info |= item == "dep-info" || item.starts_with("dep-info=");
                        named_output |= item.contains('=');
                    }
                    facts.emits_link |= value
                        .split(',')
                        .any(|item| item == "link" || item.starts_with("link="));
                }
                "--extern" => {
                    if let Some((_, path)) = value.split_once('=') {
                        facts.externs.push(cwd.join(path));
                    }
                }
                "--out-dir" => {
                    facts.hint = Some(cwd.join(value));
                    facts.out_dir_at = tokens.last().copied();
                }
                "-o" => {
                    named_output = true;
                    if facts.hint.is_none() {
                        facts.hint = cwd.join(value).parent().map(Path::to_owned);
                    }
                }
                "-L" => {
                    let dir = value.split_once('=').map_or(value, |(_, dir)| dir);
                    facts.search.push(cwd.join(dir));
                    if let Some(dir) = value.strip_prefix("dependency=") {
                        facts.dependencies.push((i - 1, cwd.join(dir)));
                    }
                }
                "-C" | "--codegen" => {
                    if let Some(dir) = value.strip_prefix("incremental=") {
                        facts.incremental = Some(cwd.join(dir));
                        facts.incremental_at = tokens.last().copied();
                        facts.skipped.extend(tokens);
                    } else if let Some(extra) = value.strip_prefix("extra-filename=") {
                        facts.extra_filename = extra.to_owned();
                    } else if let Some(kind) = value.strip_prefix("split-debuginfo=") {
                        facts.unpacked_debug = kind == "unpacked";
                    } else if value == "target-cpu=native" {
                        facts.native_cpu = true;
                    } else if value.starts_with("instrument-coverage") {
                        facts.keeps_real_paths = true;
                    } else if let Some(la) = value
                        .strip_prefix("link-arg=")
                        .or_else(|| value.strip_prefix("link-args="))
                    {
                        for tok in la.split_whitespace() {
                            if tok == "-fuse-ld=mold"
                                || tok.starts_with("--ld-path=") && tok.ends_with("mold")
                            {
                                facts.parallel_linker = ParallelLinker::MoldViaDriver;
                            } else if matches!(tok, "-fuse-ld=lld" | "-fuse-ld=rust-lld")
                                && facts.parallel_linker == ParallelLinker::None
                            {
                                facts.parallel_linker = ParallelLinker::Lld;
                            }
                            if tok.contains("--threads")
                                || tok.contains("--thread-count")
                                || tok.contains("--no-threads")
                            {
                                facts.linker_threads_explicit = true;
                            }
                        }
                    } else if let Some(linker) = value.strip_prefix("linker=") {
                        let base = Path::new(linker)
                            .file_name()
                            .and_then(OsStr::to_str)
                            .unwrap_or(linker);
                        if base == "mold" || base == "ld.mold" {
                            facts.parallel_linker = ParallelLinker::MoldDirect;
                        } else if (base == "lld" || base == "ld.lld" || base == "rust-lld")
                            && facts.parallel_linker == ParallelLinker::None
                        {
                            facts.parallel_linker = ParallelLinker::Lld;
                        }
                    } else if value.starts_with("linker-flavor=")
                        && value.contains("lld")
                        && facts.parallel_linker == ParallelLinker::None
                    {
                        facts.parallel_linker = ParallelLinker::Lld;
                    }
                }
                "--cfg" if value == "trybuild" => facts.keeps_real_paths = true,
                "--remap-path-scope" => {
                    if !value.split(',').any(|scope| scope == "all") {
                        facts.partial_remap_scope = true;
                    }
                }
                "-Z" => {
                    if let Some(scope) = value.strip_prefix("remap-path-scope=")
                        && !scope.split(',').any(|part| part == "all")
                    {
                        facts.partial_remap_scope = true;
                    }
                }
                "--diagnostic-width" => {
                    widths += 1;
                    width_tokens = tokens;
                    facts.width = value.parse::<u16>().ok().filter(|w| *w > 0);
                }
                "--json" => {
                    facts.ansi |= value.split(',').any(|v| v == "diagnostic-rendered-ansi");
                    facts.json_at = Some(*tokens.last().unwrap());
                }
                "--error-format" => facts.json = value == "json",
                _ => (),
            }
        }
        // A repeated or malformed width is rustc's to reject, so it stays
        // part of the command.
        if widths == 1 && facts.width.is_some() {
            facts.skipped.extend(width_tokens);
        } else {
            facts.width = None;
        }
        facts.skipped.sort_unstable();
        // Only the ordinary crate outputs have rule heads we can put
        // back reliably. An explicit output can be anywhere, even on
        // stdout, and only rustc knows the default crate name.
        if facts.dep_info && (named_output || facts.name.is_empty()) {
            facts.keeps_real_paths = true;
        }
        if facts.name.is_empty() {
            facts.name = "rustc".into();
        }
        facts
    }

    /// Whether `args` specifies `--remap-path-scope` (or `-Z remap-path-scope`)
    /// without `all`.
    pub fn has_partial_remap_scope(args: &[OsString]) -> bool {
        let mut i = 0;
        while i < args.len() {
            let Some(arg) = args[i].to_str() else {
                i += 1;
                continue;
            };
            i += 1;
            let scope = if arg == "--remap-path-scope" {
                let val = args.get(i).and_then(|v| v.to_str());
                if val.is_some() {
                    i += 1;
                }
                val
            } else if let Some(val) = arg.strip_prefix("--remap-path-scope=") {
                Some(val)
            } else if arg == "-Z" {
                let val = args.get(i).and_then(|v| v.to_str());
                if val.is_some() {
                    i += 1;
                }
                val.and_then(|v| v.strip_prefix("remap-path-scope="))
            } else {
                arg.strip_prefix("-Zremap-path-scope=")
            };
            if let Some(scope) = scope
                && !scope.split(',').any(|part| part == "all")
            {
                return true;
            }
        }
        false
    }

    /// A command that compiles a crate, as opposed to one that asks the
    /// compiler a question.
    pub fn compiles(&self) -> bool {
        self.source.is_some() && !self.reads_stdin
    }

    /// A metadata-only check/clippy compilation (`--emit` specified without `link`).
    pub fn metadata_only(&self) -> bool {
        self.compiles() && self.has_emit && !self.emits_link
    }

    /// A heavy executable/test/dylib link using a multi-threaded parallel linker
    /// (`mold` or `lld`), as opposed to `.rlib` archiving or metadata checks.
    /// When `--crate-type` is omitted (e.g. `[[test]] harness = false`), `rustc`
    /// defaults to `bin`.
    pub fn heavy_link(&self) -> bool {
        self.compiles()
            && self.emits_link
            && (self.links || !self.has_crate_type)
            && self.parallel_linker != ParallelLinker::None
    }

    /// Extra `-C link-arg=...` tokens to cap `mold`'s thread count at spawn time
    /// without altering the user's explicit thread settings or cache recipe.
    pub fn mold_thread_args(&self, threads: usize) -> Option<[OsString; 2]> {
        if self.linker_threads_explicit || !self.heavy_link() || threads == 0 {
            return None;
        }
        match self.parallel_linker {
            ParallelLinker::MoldViaDriver => Some([
                OsString::from("-C"),
                OsString::from(format!("link-arg=-Wl,--threads={threads}")),
            ]),
            ParallelLinker::MoldDirect => Some([
                OsString::from("-C"),
                OsString::from(format!("link-arg=--threads={threads}")),
            ]),
            ParallelLinker::Lld | ParallelLinker::None => None,
        }
    }
}

/// Inspect a `Command` about to execute `rustc` and return `mold` thread cap
/// args when applicable (`mold` detected, linking a binary/test/dylib, and no
/// explicit user thread cap or `MOLD_DEBUG` set).
pub fn mold_thread_args_for_cmd(
    cmd: &std::process::Command,
    threads: usize,
) -> Option<[OsString; 2]> {
    if std::env::var_os("MOLD_DEBUG").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let args: Vec<OsString> = cmd.get_args().map(OsStr::to_os_string).collect();
    let facts = Facts::parse(&args, Path::new("."));
    facts.mold_thread_args(threads)
}

/// Environment variables that are part of a command's identity. A proc
/// macro or a linker can read any variable without the compiler knowing, so
/// those that such programs are known to read are always included; a crate's
/// own `env!` uses are added from the compiler's dependency output.
pub fn keyed(name: &[u8]) -> bool {
    const EXACT: &[&[u8]] = &[
        b"HOME",
        b"LANG",
        b"TARGET",
        b"HOST",
        b"PROFILE",
        b"OPT_LEVEL",
        b"DEBUG",
        b"OUT_DIR",
        b"JATO_REMAP",
        b"JATO_RELOCATE",
        b"SOURCE_DATE_EPOCH",
        b"ZERO_AR_DATE",
        b"LIBRARY_PATH",
        b"LD_PRELOAD",
        b"LD_RUN_PATH",
        b"COMPILER_PATH",
        b"GCC_EXEC_PREFIX",
        b"CPATH",
        b"C_INCLUDE_PATH",
        b"CPLUS_INCLUDE_PATH",
        b"MACOSX_DEPLOYMENT_TARGET",
        b"SDKROOT",
        b"AR",
        b"ARFLAGS",
        // What a C compiler or an assembler takes from its environment.
        b"OBJC_INCLUDE_PATH",
        b"OBJCPLUS_INCLUDE_PATH",
        b"DEPENDENCIES_OUTPUT",
        b"SUNPRO_DEPENDENCIES",
        b"NASMENV",
    ];
    const PREFIXES: &[&[u8]] = &[
        b"CARGO_",
        b"RUSTC",
        b"RUSTDOC",
        b"RUSTFLAGS",
        b"RUST_",
        b"RUSTUP_",
        b"CLIPPY_",
        b"DEP_",
        b"LC_",
        b"CC",
        b"CXX",
        b"CFLAGS",
        b"CPPFLAGS",
        b"LDFLAGS",
        b"PKG_CONFIG",
        b"MOLD_",
        b"LLD_",
        b"GCC_",
        b"CCC_",
    ];
    // Set by Cargo or the user for Cargo itself. They reach the compiler as
    // arguments, say how this particular build is being run, or name a
    // program that Cargo and build scripts start and a compiler does not.
    const NOT: &[&[u8]] = &[
        b"RUSTDOC",
        b"CARGO_BUILD_RUSTDOC",
        b"CARGO_MAKEFLAGS",
        b"CARGO_PRIMARY_PACKAGE",
        b"CARGO_TARGET_DIR",
        b"CARGO_BUILD_TARGET_DIR",
        b"CARGO_BUILD_BUILD_DIR",
        b"CARGO_BUILD_JOBS",
        b"CARGO_BUILD_WARNINGS",
        b"CARGO_BUILD_RUSTC_WRAPPER",
        b"CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        b"CARGO_INCREMENTAL",
        b"CARGO_LOG",
        b"RUSTC_WRAPPER",
        b"RUSTC_WORKSPACE_WRAPPER",
        b"RUSTC_LOG",
        b"RUST_LOG",
        b"RUST_BACKTRACE",
        b"RUST_LIB_BACKTRACE",
    ];
    const NOT_PREFIXES: &[&[u8]] = &[b"CARGO_TERM_", b"CARGO_PROFILE_", b"CARGO_ALIAS_"];
    if NOT.contains(&name) || NOT_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    EXACT.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn arguments_that_do_not_change_the_result_are_left_out() {
        let list = args(&[
            "--crate-name",
            "a",
            "src/lib.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts",
            "--diagnostic-width=120",
            "-C",
            "incremental=/t/debug/incremental",
            "--out-dir",
            "/t/debug/deps",
            "-L",
            "dependency=/t/debug/deps",
            "-Lnative=/usr/lib",
        ]);
        let facts = Facts::parse(&list, Path::new("/w"));
        assert_eq!(facts.name, "a");
        assert_eq!(facts.source.as_deref(), Some(Path::new("/w/src/lib.rs")));
        assert_eq!(facts.width, Some(120));
        assert!(facts.ansi && facts.json && facts.compiles());
        assert_eq!(facts.skipped, [5, 6, 7]);
        assert_eq!(facts.json_at, Some(4));
        assert_eq!(facts.hint.as_deref(), Some(Path::new("/t/debug/deps")));
        assert_eq!(
            facts.search,
            [PathBuf::from("/t/debug/deps"), PathBuf::from("/usr/lib")]
        );
        assert_eq!(facts.dependencies, [(11, PathBuf::from("/t/debug/deps"))]);
        assert_eq!(
            facts.incremental.as_deref(),
            Some(Path::new("/t/debug/incremental"))
        );
        assert!(!facts.links && facts.externs.is_empty());
        let facts = Facts::parse(
            &args(&[
                "--crate-type",
                "lib",
                "--crate-type=cdylib",
                "--extern",
                "a=/t/liba.rmeta",
                "--extern",
                "proc_macro",
                "x.rs",
            ]),
            Path::new("/w"),
        );
        assert!(facts.links);
        assert_eq!(facts.externs, [PathBuf::from("/t/liba.rmeta")]);
        assert!(Facts::parse(&args(&["--test", "x.rs"]), Path::new("/w")).links);
    }

    #[test]
    fn a_width_rustc_would_reject_stays_in_the_command() {
        for list in [
            args(&["--diagnostic-width=0", "x.rs"]),
            args(&["--diagnostic-width=80", "--diagnostic-width=90", "x.rs"]),
            args(&["--diagnostic-width", "wide", "x.rs"]),
        ] {
            let facts = Facts::parse(&list, Path::new("/w"));
            assert_eq!(facts.width, None, "{list:?}");
            assert!(facts.skipped.is_empty(), "{list:?}");
        }
        let facts = Facts::parse(
            &args(&["--diagnostic-width", "80", "x.rs"]),
            Path::new("/w"),
        );
        assert_eq!((facts.width, &facts.skipped[..]), (Some(80), &[0, 1][..]));
    }

    #[test]
    fn a_query_is_not_a_compilation() {
        let facts = Facts::parse(
            &args(&["-", "--crate-name", "___", "--print=cfg"]),
            Path::new("/w"),
        );
        assert!(facts.reads_stdin && !facts.compiles());
        assert!(!Facts::parse(&args(&["-vV"]), Path::new("/w")).compiles());
    }

    #[test]
    fn only_variables_tools_read_are_part_of_a_command() {
        for name in [
            "CARGO_PKG_NAME",
            "RUSTC_BOOTSTRAP",
            "DEP_Z_INCLUDE",
            "CC",
            "HOME",
            "LC_ALL",
            "RUSTDOCFLAGS",
            "GCC_COLORS",
            "CCC_OVERRIDE_OPTIONS",
            "NASMENV",
        ] {
            assert!(keyed(name.as_bytes()), "{name}");
        }
        // Where rustdoc is says nothing about what rustc makes of a crate,
        // and Jato sets it for a build whose configuration names another
        // cache's stand-in.
        for name in [
            "CARGO_MAKEFLAGS",
            "PATH",
            "TERM",
            "RUSTC_WRAPPER",
            "CARGO_TARGET_DIR",
            "PWD",
            "RUSTDOC",
            "CARGO_BUILD_RUSTDOC",
            "CARGO_BUILD_WARNINGS",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        ] {
            assert!(!keyed(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn detects_mold_heavy_link_and_respects_explicit_thread_flags() {
        // Explicit `--crate-type bin` with `-fuse-ld=mold`
        let bin = Facts::parse(
            &args(&[
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "-C",
                "link-arg=-fuse-ld=mold",
                "src/main.rs",
            ]),
            Path::new("/w"),
        );
        assert!(bin.heavy_link());
        assert_eq!(
            bin.mold_thread_args(12),
            Some([
                OsString::from("-C"),
                OsString::from("link-arg=-Wl,--threads=12")
            ])
        );

        // `[[test]] harness = false` omits `--crate-type` and defaults to `bin`.
        let bdd = Facts::parse(
            &args(&[
                "--crate-name",
                "bdd",
                "--emit=dep-info,link",
                "-C",
                "link-arg=-fuse-ld=mold",
                "tests/bdd.rs",
            ]),
            Path::new("/w"),
        );
        assert!(bdd.heavy_link());

        // Libraries (`.rlib`) and metadata-only checks are NOT heavy links.
        let lib = Facts::parse(
            &args(&[
                "--crate-name",
                "core",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "-C",
                "link-arg=-fuse-ld=mold",
                "src/lib.rs",
            ]),
            Path::new("/w"),
        );
        assert!(!lib.heavy_link());
        assert_eq!(lib.mold_thread_args(12), None);

        let check = Facts::parse(
            &args(&[
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "--emit=dep-info,metadata",
                "-C",
                "link-arg=-fuse-ld=mold",
                "src/main.rs",
            ]),
            Path::new("/w"),
        );
        assert!(!check.heavy_link());

        // Explicit user `--threads` flag must never be overridden.
        let explicit = Facts::parse(
            &args(&[
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "-C",
                "link-arg=-fuse-ld=mold",
                "-C",
                "link-arg=-Wl,--threads=4",
                "src/main.rs",
            ]),
            Path::new("/w"),
        );
        assert!(explicit.heavy_link());
        assert_eq!(explicit.mold_thread_args(12), None);

        // Direct `-C linker=mold` uses `--threads=N` without `-Wl,`.
        let direct = Facts::parse(
            &args(&[
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "--emit=dep-info,link",
                "-C",
                "linker=/usr/bin/mold",
                "src/main.rs",
            ]),
            Path::new("/w"),
        );
        assert!(direct.heavy_link());
        assert_eq!(
            direct.mold_thread_args(8),
            Some([OsString::from("-C"), OsString::from("link-arg=--threads=8")])
        );
    }

    #[test]
    fn partial_remap_scope_detects_non_all_scopes() {
        let args = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        for partial in [
            &["--remap-path-scope=object"][..],
            &["--remap-path-scope", "object"][..],
            &["--remap-path-scope=object,diagnostics"][..],
            &["--remap-path-scope=macro,diagnostics,debuginfo"][..],
            &["-Z", "remap-path-scope=object"][..],
            &["-Zremap-path-scope=debuginfo"][..],
        ] {
            let a = args(partial);
            assert!(
                Facts::parse(&a, Path::new("/w")).partial_remap_scope,
                "{partial:?}"
            );
            assert!(Facts::has_partial_remap_scope(&a), "{partial:?}");
        }
        for full in [
            &["--crate-name", "foo", "src/lib.rs"][..],
            &["--remap-path-scope=all"][..],
            &["--remap-path-scope", "all"][..],
            &["--remap-path-scope=object,all"][..],
            &["-Z", "remap-path-scope=all"][..],
            &["-Zremap-path-scope=all"][..],
        ] {
            let a = args(full);
            assert!(
                !Facts::parse(&a, Path::new("/w")).partial_remap_scope,
                "{full:?}"
            );
            assert!(!Facts::has_partial_remap_scope(&a), "{full:?}");
        }
    }
}

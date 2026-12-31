//! A separate, persistent handoff for programs that must outlive the dev
//! generation. Cargo is the only authority on which binaries a build made.
use crate::{CargoOptions, command, native_cargo, observe::Stamp};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) struct Export {
    pub(crate) destination: Destination,
    pub messages: File,
}

#[derive(Clone)]
pub(crate) struct Destination {
    base: PathBuf,
    tests: bool,
    workspace: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Artifact {
    reason: String,
    executable: Option<PathBuf>,
    target: Option<Target>,
    profile: Option<Profile>,
    manifest_path: Option<PathBuf>,
    success: Option<bool>,
}

#[derive(Deserialize)]
struct Profile {
    test: bool,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

#[derive(Serialize)]
struct Executable {
    name: String,
    path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest_path: Option<PathBuf>,
}

pub(crate) struct Ready {
    directory: tempfile::TempDir,
    executables: Vec<Executable>,
}

impl Export {
    // Resolve the caller's directory before entering the shared checkout.
    // Neither this location nor the reporting option goes to a compiler.
    pub(crate) fn take(args: &mut Vec<OsString>) -> Result<Option<PathBuf>> {
        let mut directory = None;
        let mut i = 1;
        while i < args.len() && args[i] != "--" {
            let (key, value) = crate::cargo_option(&args[i]);
            if key != b"--export-executables" {
                i += 1;
                continue;
            }
            ensure!(directory.is_none(), "use --export-executables once");
            let inline = value.map(PathBuf::from);
            args.remove(i);
            let path = match inline {
                Some(path) => path,
                None => {
                    ensure!(
                        args.get(i)
                            .is_some_and(|s| !s.as_encoded_bytes().starts_with(b"-")),
                        "--export-executables needs a directory"
                    );
                    PathBuf::from(args.remove(i))
                }
            };
            ensure!(
                !path.as_os_str().is_empty(),
                "--export-executables needs a directory"
            );
            directory = Some(path);
        }
        let Some(base) = directory else {
            return Ok(None);
        };
        ensure!(
            !args
                .iter()
                .take_while(|a| *a != "--")
                .any(|a| crate::cargo_option(a).0 == b"--message-format"),
            "use --export-executables on its own or --message-format for Cargo's output"
        );
        Ok(Some(base))
    }

    pub(crate) fn open(base: PathBuf, action: &str, workspace: Option<PathBuf>) -> Result<Self> {
        fs::create_dir_all(&base).with_context(|| format!("creating {}", base.display()))?;
        let base = base.canonicalize()?;
        ensure!(
            base.to_str().is_some(),
            "executable paths must be UTF-8 for JSON"
        );
        ensure!(
            !base.components().any(|component| {
                let part = component.as_os_str().as_encoded_bytes();
                part.starts_with(b".jato-managed-") || part.starts_with(b".jato-view-")
            }),
            "choose an export directory outside Jato's private target and mount points"
        );
        Ok(Self {
            messages: tempfile::tempfile_in(&base)?,
            destination: Destination {
                tests: action == "test",
                workspace: if action == "test" { workspace } else { None },
                base,
            },
        })
    }

    pub(super) fn workspace_in_view(&mut self) -> Result<()> {
        if self.destination.tests {
            let cwd = std::env::current_dir()?;
            self.destination.workspace = crate::roots::workspace_above(&cwd);
        }
        Ok(())
    }

    pub(super) fn request(args: &mut Vec<OsString>) {
        args.insert(1, "--message-format=json-render-diagnostics".into());
    }

    pub(crate) fn plain(&self, args: &mut Vec<OsString>) -> Result<i32> {
        Self::request(args);
        let status = native_cargo(args, CargoOptions::default())?
            .stdout(self.messages.try_clone()?)
            .status()?;
        if status.success() {
            self.stage(None)?.publish()?;
        } else {
            let _ = self.relay_verbose();
        }
        Ok(command::exit_code(status))
    }

    pub(super) fn relay_verbose(&self) -> Result<()> {
        let mut input = &self.messages;
        input.rewind()?;
        cargo_lines(BufReader::new(input), |_| Ok(()))
    }

    pub(super) fn stage(&self, target: Option<&Path>) -> Result<Ready> {
        let mut input = &self.messages;
        input.rewind()?;
        #[cfg(target_os = "linux")]
        let held = target
            .map(crate::target_cleanup::Target::open)
            .transpose()?;
        self.destination.stage(input, |source, path| {
            // Never follow a symlink in a managed generation. Keep argv[0]'s
            // basename even if two selected examples have the same name.
            #[cfg(target_os = "linux")]
            let mut from = match &held {
                Some(held) => held.open_predecessor(source)?,
                None => open(source)?,
            };
            #[cfg(not(target_os = "linux"))]
            let mut from = open(source)?;
            let meta = from.metadata()?;
            let mode = meta.permissions().mode() & 0o777;
            ensure!(
                meta.is_file() && mode & 0o111 != 0,
                "invalid exported executable"
            );
            let mut to = File::create_new(path)?;
            if crate::cas::clone_file(&from, &to).is_err() {
                to.set_len(0)?;
                to.rewind()?;
                from.rewind()?;
                io::copy(&mut from, &mut to)?;
            }
            ensure!(
                to.metadata()?.len() == meta.len()
                    && Stamp::of(&from.metadata()?) == Stamp::of(&meta)
                    && Stamp::of(&fs::symlink_metadata(source)?) == Stamp::of(&meta),
                "executable changed during export"
            );
            to.set_permissions(fs::Permissions::from_mode(mode))?;
            Ok(())
        })
    }
}

impl Destination {
    /// A whole hit can supply the selected programs without creating
    /// any part of the private target. Only outputs of this same verified
    /// manifest can satisfy the Cargo artifact stream.
    pub(crate) fn cached(
        &self,
        stdout: &[u8],
        target: &Path,
        previous: &Path,
        manifest: &crate::manifest::Manifest,
        store: &crate::cas::Store,
    ) -> Result<(Ready, usize)> {
        let mut cloned = 0;
        let ready = self.stage(stdout, |source, path| {
            let rel = source
                .strip_prefix(target)
                .context("artifact outside managed target")?;
            ensure!(
                rel.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "invalid artifact path"
            );
            let output = manifest
                .output_at(crate::roots::TARGET, rel)
                .context("missing executable output")?;
            ensure!(
                output.encoding == crate::manifest::Encoding::Raw && output.mode & 0o111 != 0,
                "invalid executable output"
            );
            #[cfg(target_os = "linux")]
            {
                use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
                if let Ok(file) = openat2(
                    CWD,
                    previous.join(rel),
                    OFlags::RDONLY | OFlags::NOATIME | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS,
                ) && crate::cas::verified_clone(&file.into(), path, output, Some(store.stamps()))
                {
                    cloned += 1;
                    return Ok(());
                }
            }
            ensure!(
                store.materialize_raw_object(&output.digest, output.size, output.mode, path)?,
                "unavailable executable object"
            );
            Ok(())
        })?;
        Ok((ready, cloned))
    }

    fn stage(
        &self,
        input: impl Read,
        mut put: impl FnMut(&Path, &Path) -> Result<()>,
    ) -> Result<Ready> {
        let mut finished = false;
        let mut files = BTreeMap::new();
        cargo_lines(BufReader::new(input), |line| {
            let record: Artifact =
                serde_json::from_slice(line).context("reading Cargo's executable list")?;
            ensure!(!finished, "unexpected message after Cargo finished");
            if record.reason == "build-finished" {
                finished = record.success == Some(true);
            } else if record.reason == "compiler-artifact"
                && let (Some(path), Some(item)) = (record.executable, record.target)
                && !item.kind.iter().any(|k| k == "custom-build")
            {
                // target.test says the target *can* be tested. Cargo can
                // also build its ordinary executable for integration tests.
                // Only profile.test identifies this particular artifact.
                if self.tests && !record.profile.context("missing Cargo test profile")?.test {
                    return Ok(());
                }
                ensure!(path.is_absolute(), "Cargo reported a relative executable");
                let kind = if self.tests {
                    Some(
                        item.kind
                            .into_iter()
                            .next()
                            .context("missing Cargo target kind")?,
                    )
                } else {
                    None
                };
                let manifest_path = self.workspace.as_ref().and_then(|root| {
                    let rel = record.manifest_path.as_ref()?.strip_prefix(root).ok()?;
                    rel.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                        .then(|| rel.to_owned())
                });
                files.insert(path, (item.name, kind, manifest_path));
            }
            Ok(())
        })?;
        ensure!(finished, "Cargo did not report a successful build");
        let directory = tempfile::Builder::new()
            .prefix("jato-")
            .tempdir_in(&self.base)?;
        let mut executables = Vec::new();
        for (i, (source, (name, kind, manifest_path))) in files.into_iter().enumerate() {
            // Preserve argv[0] even for suites sharing a target name.
            let parent = directory.path().join(i.to_string());
            fs::create_dir(&parent)?;
            let path = parent.join(source.file_name().context("missing executable name")?);
            put(&source, &path)?;
            executables.push(Executable {
                name,
                path,
                kind,
                manifest_path,
            });
        }
        Ok(Ready {
            directory,
            executables,
        })
    }
}

// Cargo -vv interleaves prefixed build-script output with its JSON messages.
// Read one bounded line at a time: script text may itself contain JSON, but
// Cargo's prefix distinguishes it from a message emitted by Cargo.
fn cargo_lines(
    mut input: impl BufRead,
    mut message: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    const MAX_LINE: u64 = 64 * 1024 * 1024;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = Read::by_ref(&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        ensure!(n as u64 <= MAX_LINE, "Cargo output line too long");
        if line.starts_with(b"[") && line.windows(2).any(|pair| pair == b"] ") {
            io::stderr().lock().write_all(&line)?;
        } else {
            message(&line)?;
        }
    }
    Ok(())
}

fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

impl Ready {
    pub(crate) fn count(&self) -> usize {
        self.executables.len()
    }

    pub(super) fn publish(self) -> Result<()> {
        let report = serde_json::json!({"directory": self.directory.path(), "executables": self.executables});
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{report}")?;
        stdout.flush()?;
        let _ = self.directory.keep();
        Ok(())
    }
}

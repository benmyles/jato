//! A separate, persistent handoff for programs that must outlive the dev
//! generation. Cargo is the only authority on which binaries a build made.
use crate::{CargoOptions, command, native_cargo, observe::Stamp};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Seek, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) struct Export {
    base: PathBuf,
    tests: bool,
    pub messages: File,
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

pub(super) struct Ready {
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

    pub(crate) fn open(base: PathBuf, action: &str) -> Result<Self> {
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
            tests: action == "test",
            base,
        })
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
        }
        Ok(command::exit_code(status))
    }

    pub(super) fn stage(&self, target: Option<&Path>) -> Result<Ready> {
        let mut input = &self.messages;
        input.rewind()?;
        // Use the workspace as Cargo saw it. A raw package ID for a path
        // dependency can contain a private mount name.
        let workspace = if self.tests {
            crate::roots::workspace_above(&std::env::current_dir()?)
        } else {
            None
        };
        let mut finished = false;
        let mut files = BTreeMap::new();
        for record in
            serde_json::Deserializer::from_reader(BufReader::new(input)).into_iter::<Artifact>()
        {
            let record = record.context("reading Cargo's executable list")?;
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
                    continue;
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
                let manifest_path = workspace.as_ref().and_then(|root| {
                    let rel = record.manifest_path.as_ref()?.strip_prefix(root).ok()?;
                    rel.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                        .then(|| rel.to_owned())
                });
                files.insert(path, (item.name, kind, manifest_path));
            }
        }
        ensure!(finished, "Cargo did not report a successful build");
        let directory = tempfile::Builder::new()
            .prefix("jato-")
            .tempdir_in(&self.base)?;
        let mut executables = Vec::new();
        #[cfg(target_os = "linux")]
        let held = target
            .map(crate::target_cleanup::Target::open)
            .transpose()?;
        for (i, (source, (name, kind, manifest_path))) in files.into_iter().enumerate() {
            // Never follow a symlink in a managed generation. Keep argv[0]'s
            // basename even if two selected examples have the same name.
            #[cfg(target_os = "linux")]
            let mut from = match &held {
                Some(held) => held.open_predecessor(&source)?,
                None => open(&source)?,
            };
            #[cfg(not(target_os = "linux"))]
            let mut from = open(&source)?;
            let meta = from.metadata()?;
            let mode = meta.permissions().mode() & 0o777;
            ensure!(
                meta.is_file() && mode & 0o111 != 0,
                "invalid executable for {name}"
            );
            let parent = directory.path().join(i.to_string());
            fs::create_dir(&parent)?;
            let path = parent.join(source.file_name().context("missing executable name")?);
            let mut to = File::create_new(&path)?;
            if crate::cas::clone_file(&from, &to).is_err() {
                to.set_len(0)?;
                to.rewind()?;
                from.rewind()?;
                io::copy(&mut from, &mut to)?;
            }
            ensure!(
                to.metadata()?.len() == meta.len()
                    && Stamp::of(&from.metadata()?) == Stamp::of(&meta)
                    && Stamp::of(&fs::symlink_metadata(&source)?) == Stamp::of(&meta),
                "executable changed while exporting {name}"
            );
            to.set_permissions(fs::Permissions::from_mode(mode))?;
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

fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

impl Ready {
    pub(super) fn publish(self) -> Result<()> {
        let report = serde_json::json!({"directory": self.directory.path(), "executables": self.executables});
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{report}")?;
        stdout.flush()?;
        let _ = self.directory.keep();
        Ok(())
    }
}

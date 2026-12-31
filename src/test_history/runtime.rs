//! The supervisor keeps test-only settings out of Cargo's environment.
//! The target runner requests them over the same authenticated connection
//! that supplies the original shell names. Nothing is written to disk.
use super::{Env, disabled, live_output, native_runner};
use crate::wire::{Reader, Writer};
use anyhow::{Context, Result, ensure};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::sync::OnceLock;

#[derive(Default)]
pub(crate) struct Runtime {
    pub(super) vars: Env,
    pub(super) live: bool,
}

// One supervisor serves a single Cargo invocation. The runner is a
// separate process and must ask for its settings even on a live run.
static REQUESTED: OnceLock<Runtime> = OnceLock::new();

impl Runtime {
    pub(crate) fn take(args: &mut Vec<OsString>) -> Result<Self> {
        let mut vars = Env::new();
        let mut i = 1;
        while i < args.len() && args[i] != "--" {
            let (name, value) = crate::cargo_option(&args[i]);
            if name != b"--test-env" {
                i += 1;
                continue;
            }
            let inline = value.map(OsStr::to_owned);
            args.remove(i);
            let assignment = match inline {
                Some(v) => v,
                None => {
                    ensure!(
                        i < args.len() && args[i] != "--",
                        "--test-env needs NAME=VALUE"
                    );
                    args.remove(i)
                }
            };
            let mut parts = assignment.as_bytes().splitn(2, |&b| b == b'=');
            let name = parts.next().unwrap_or_default();
            let value = parts.next().context("--test-env needs NAME=VALUE")?;
            ensure!(
                name.first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                    && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_'),
                "--test-env needs a valid variable name"
            );
            vars.insert(
                OsStr::from_bytes(name).to_owned(),
                OsStr::from_bytes(value).to_owned(),
            );
        }
        ensure!(!vars.is_empty(), "--test-env needs NAME=VALUE");
        ensure!(
            !crate::builds_only("test", args),
            "--test-env requires a test run, omit --no-run"
        );
        ensure!(
            native_runner(args),
            "--test-env needs Cargo's native runner. Remove custom runners, --config and explicit target settings"
        );
        Ok(Self {
            vars,
            live: disabled() || live_output(args),
        })
    }

    // When Jato passes through to Cargo, use Cargo's own runner setting.
    // Encode an argv array so spaces and '=' in values stay literal.
    pub(crate) fn plain(self, args: &mut Vec<OsString>) -> Result<()> {
        // Restore the merged doctest harness's path as in test_history::run.
        // Cargo puts the program after the assignments. Only its position
        // goes into the script. env receives every argument verbatim.
        let n = self.vars.len() + 1;
        let script = format!(
            r#"if [ "${{{n}##*/}}" = rust_out ] && [ -f "${{{n}%/*}}/doctest_runner_2024.rs" ]; then
    export RUSTDOC_DOCTEST_BIN_PATH="${{{n}}}"
fi
exec /usr/bin/env "$@""#
        );
        let mut runner = vec![
            toml::Value::String("/bin/sh".into()),
            toml::Value::String("-c".into()),
            toml::Value::String(script),
            toml::Value::String("jato".into()),
        ];
        for (name, value) in self.vars {
            let value = value
                .to_str()
                .context("plain Cargo requires UTF-8 --test-env values")?;
            runner.push(toml::Value::String(format!(
                "{}={value}",
                name.to_string_lossy()
            )));
        }
        let key = env!("JATO_BUILD_TARGET");
        let runner = toml::Value::Array(runner);
        args.insert(1, format!("--config=target.'{key}'.runner={runner}").into());
        Ok(())
    }

    pub(super) fn register(self) -> Result<()> {
        ensure!(
            REQUESTED.set(self).is_ok(),
            "test environment already configured"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn send(w: &mut Writer) {
        if let Some(settings) = REQUESTED.get() {
            w.0.push(settings.live.into());
            w.number(settings.vars.len() as u64);
            for (k, v) in &settings.vars {
                w.bytes(k.as_bytes());
                w.bytes(v.as_bytes());
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn receive(r: &mut Reader<'_>, requested: bool) -> Result<Self> {
        let mut settings = Self::default();
        if requested {
            settings.live = r.byte()? != 0;
            for _ in 0..r.count()? {
                let key = OsStr::from_bytes(r.bytes()?).to_owned();
                let value = OsStr::from_bytes(r.bytes()?).to_owned();
                settings.vars.insert(key, value);
            }
            ensure!(!settings.vars.is_empty(), "missing --test-env settings");
        }
        ensure!(r.0.is_empty(), "unexpected test environment data");
        Ok(settings)
    }
}

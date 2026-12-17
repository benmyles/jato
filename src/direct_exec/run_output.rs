//! The human transcript for a single native binary. The original build
//! supplies the palette and profile. Nothing here authorizes a launch.
use super::{Manifest, ReadyExec, ResolvedBinary, join_rel};
use std::ffi::OsStr;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::time::Duration;

const LIMIT: usize = 64 << 10;
const DEV: &str = " `dev` profile [unoptimized + debuginfo] target(s) in ";

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Plain,
    Green,
    Bright,
}

impl Style {
    fn status(self, label: &str) -> String {
        let code = match (self, label) {
            (Self::Plain, _) => return format!("{label:>12}"),
            (Self::Green, "Building") => 36,
            (Self::Bright, "Building") => 96,
            (Self::Green, _) => 32,
            (Self::Bright, _) => 92,
        };
        format!("\x1b[1m\x1b[{code}m{label:>12}\x1b[0m")
    }

    fn erase(self) -> &'static str {
        if self == Self::Plain { "" } else { "\x1b[K" }
    }
}

// A progress row ends with CR. Its erase belongs to the next status.
fn finished(line: &str, colour: bool) -> Option<(Style, &str, Option<&str>)> {
    let (row, line) = match line.rsplit_once('\r') {
        Some((row, line)) => (Some(row), line),
        None => (None, line),
    };
    for style in [Style::Plain, Style::Green, Style::Bright] {
        if colour == (style == Style::Plain) {
            continue;
        }
        let prefix = style.status("Finished");
        let erase = if row.is_some() { style.erase() } else { "" };
        if let Some(text) = line.strip_prefix(erase)?.strip_prefix(&prefix) {
            return Some((style, text, row));
        }
    }
    None
}

fn printable(s: &str) -> bool {
    !s.chars().any(char::is_control)
}

// Cargo displays the executable itself literally, even with spaces.
// Its shell escaping applies only to the arguments following it.
fn running(style: Style, exe: &Path, cwd: &Path, args: &[std::ffi::OsString]) -> Option<String> {
    let path = exe.strip_prefix(cwd).unwrap_or(exe).to_str()?;
    if !printable(path) {
        return None;
    }
    let mut out = format!("{} `{path}", style.status("Running"));
    for arg in args {
        let s = arg.to_str()?;
        if !s.is_ascii() || !printable(s) || s.len() > LIMIT {
            return None;
        }
        out.push(' ');
        if !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_+,./=-".contains(&c))
        {
            out.push_str(s);
        } else {
            out.push('\'');
            for c in s.chars() {
                if matches!(c, '\'' | '!') {
                    out.push_str("'\\");
                    out.push(c);
                    out.push('\'');
                } else {
                    out.push(c);
                }
            }
            out.push('\'');
        }
        if out.len() > LIMIT {
            return None;
        }
    }
    out.push_str("`\n");
    Some(out)
}

/// Only the very last status is ours to interpret after an observed
/// prebuild. Preserve diagnostics, warning summaries and redraws verbatim.
pub(super) fn observed(binary: &ResolvedBinary, tail: &[u8]) -> Option<Vec<u8>> {
    let last = tail.strip_suffix(b"\n")?.rsplit(|b| *b == b'\n').next()?;
    let (style, text, _) = finished(std::str::from_utf8(last).ok()?, binary.display.colour)?;
    if !text.starts_with(" `") || !text.contains(" target(s) in ") {
        return None;
    }
    let line = running(style, &binary.exe_path, &binary.cwd, &binary.program_args)?;
    Some([tail, line.as_bytes()].concat())
}

fn columns() -> Option<Option<usize>> {
    use std::env;
    for (name, value) in env::vars_os() {
        let Some(key) = name.to_str() else { continue };
        if key == "NO_COLOR"
            || key.starts_with("CLICOLOR")
            || (key == "TERM" && value == "dumb")
            || (key.starts_with("CARGO_TERM_")
                && key != "CARGO_TERM_COLOR"
                && !(key == "CARGO_TERM_PROGRESS_WHEN" && (value == "auto" || value == "never")))
        {
            return None;
        }
    }
    if !io::stderr().is_terminal()
        || env::var_os("CARGO_TERM_PROGRESS_WHEN").is_some_and(|s| s == "never")
    {
        return Some(None);
    }
    let width = usize::from(crate::session::terminal_size()?.ws_col);
    (80..=512).contains(&width).then_some(Some(width))
}

pub(crate) struct Template {
    before_time: String,
    running: String,
    width: Option<usize>,
}

impl Template {
    pub(crate) fn finish(self, elapsed: Duration) -> Option<Vec<u8>> {
        if elapsed.as_secs() >= 60 || self.width != columns()? {
            return None;
        }
        Some(
            format!(
                "{}{}.{:02}s\n{}",
                self.before_time,
                elapsed.as_secs(),
                elapsed.subsec_millis() / 10,
                self.running
            )
            .into_bytes(),
        )
    }
}

fn progress(row: &str, style: Style, width: usize, units: usize, bin: &str) -> Option<()> {
    let body = row.strip_prefix(&style.status("Building"))?;
    if units == 0 || body.len() + 12 + 2 != width || !bin.is_ascii() {
        return None;
    }
    let (bar, label) = body.strip_prefix(" [")?.split_once("] ")?;
    let done = units - 1;
    if label.trim_end_matches(' ') != format!("{done}/{units}: {bin}(bin)")
        || !(26..=29).contains(&bar.len())
    {
        return None;
    }
    let filled = bar.len() * done / units;
    let expected = if filled == 0 {
        String::new()
    } else {
        format!("{}>", "=".repeat(filled - 1))
    };
    (bar.trim_end_matches(' ') == expected).then_some(())
}

fn statuses(
    stderr: &str,
    package: &str,
    bin: &str,
    units: usize,
    width: Option<usize>,
    colour: bool,
) -> Option<(Style, String)> {
    let mut lines = stderr.strip_suffix('\n')?.rsplit('\n');
    let (style, suffix, row) = finished(lines.next()?, colour)?;
    let (seconds, fraction) = suffix
        .strip_prefix(DEV)?
        .strip_suffix('s')?
        .split_once('.')?;
    if seconds.is_empty()
        || seconds.len() > 2
        || fraction.len() != 2
        || !seconds
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let compiling = format!("{} {package}", style.status("Compiling"));
    let mut found = false;
    for line in lines {
        let status = match line.rsplit_once('\r') {
            Some((_, status)) => status.strip_prefix(style.erase())?,
            None => line,
        };
        if status == compiling {
            if found {
                return None;
            }
            found = true;
        } else if !["Compiling", "Locking", "Adding"].iter().any(|name| {
            status
                .strip_prefix(&style.status(name))
                .is_some_and(|s| s.starts_with(' ') && printable(s))
        }) {
            return None;
        }
    }
    if !found {
        return None;
    }
    let mut out = format!("{compiling}\n");
    if let Some(width) = width {
        let row = row?;
        progress(row, style, width, units, bin)?;
        out.push_str(row);
        out.push('\r');
        out.push_str(style.erase());
    }
    out.push_str(&style.status("Finished"));
    out.push_str(DEV);
    Some((style, out))
}

pub(crate) fn template(
    binary: &ResolvedBinary,
    m: &Manifest,
    ready: &ReadyExec,
    stderr: &[u8],
) -> Option<Template> {
    if stderr.len() > LIMIT || !ready.diagnostics.is_empty() {
        return None;
    }
    let width = columns()?;
    // A default-run prebuild can include other binaries that Cargo run
    // would not count in its progress bar.
    if width.is_some() && ready.targets.len() != 1 {
        return None;
    }
    let t = &binary.target;
    let get = |name: &str| binary.runtime_env.get(OsStr::new(name))?.to_str();
    let dir = get("CARGO_MANIFEST_DIR")?;
    let name = get("CARGO_PKG_NAME")?;
    let version = get("CARGO_PKG_VERSION")?;
    if name != t.pkg_name
        || Path::new(dir) != join_rel(&binary.work_dir, &t.manifest_dir_rel)
        || version.is_empty()
        || !printable(dir)
        || !printable(version)
    {
        return None;
    }
    let package = format!("{name} v{version} ({dir})");
    let (style, before_time) = statuses(
        std::str::from_utf8(stderr).ok()?,
        &package,
        &t.target_name,
        m.parts.len(),
        width,
        binary.display.colour,
    )?;
    let running = running(style, &binary.exe_path, &binary.cwd, &binary.program_args)?;
    Some(Template {
        before_time,
        running,
        width,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_template_checks_identity_profile_row_and_palette() {
        let package = "app v1.0.0 (/work)";
        let check = |s: &str| statuses(s, package, "tool", 2, Some(80), true);
        for style in [Style::Green, Style::Bright] {
            let row = format!(
                "{} {:65}\r\x1b[K",
                style.status("Building"),
                "[=============>               ] 1/2: tool(bin)"
            );
            let compile = format!("{} {package}\n", style.status("Compiling"));
            let valid = format!("{compile}{row}{}{DEV}1.23s\n", style.status("Finished"));
            let (_, prefix) = check(&valid).unwrap();
            assert_eq!(prefix, valid.strip_suffix("1.23s\n").unwrap());
            for bad in [
                valid.replace(package, "app v2.0.0 (/work)"),
                valid.replace("/work", "/other"),
                valid.replace("1/2", "0/1"),
                valid.replace("tool(bin)", "fake(bin)"),
                valid.replace("=>", "  "),
                valid.replace(&row, ""),
                valid.replace("\x1b[K", ""),
                valid.replace("dev", "release"),
                valid.replace("debuginfo", "unknown"),
                valid.replace("1.23s", "?"),
                valid.replace(&compile, ""),
                format!("{compile}{valid}"),
                format!("warning: test\n{valid}"),
                valid.replace(&style.status("Building"), "    Building"),
            ] {
                assert!(check(&bad).is_none(), "{bad:?}");
            }
            assert!(statuses(&valid, package, "tool", 2, Some(120), true).is_none());
        }
        let plain = format!("   Compiling {package}\n    Finished{DEV}0.01s\n");
        assert!(statuses(&plain, package, "tool", 2, None, false).is_some());
        assert!(statuses(&plain, package, "tool", 2, None, true).is_none());
        assert!(statuses(&plain, package, "tool", 2, Some(80), false).is_none());
    }

    #[test]
    fn running_quotes_only_arguments() {
        let cwd = Path::new("/work here");
        let args = ["foo bar", "", "a'b", "a!b", "a:b", "@x", "--v=ab/c,d+e"].map(Into::into);
        let show = |path: &str| running(Style::Plain, Path::new(path), cwd, &args).unwrap();
        let tail = " 'foo bar' '' 'a'\\''b' 'a'\\!'b' 'a:b' '@x' --v=ab/c,d+e`\n";
        assert_eq!(
            show("/work here/t $!'&/app"),
            format!("     Running `t $!'&/app{tail}")
        );
        assert_eq!(
            show("/other/$ target/app"),
            format!("     Running `/other/$ target/app{tail}")
        );
        assert!(running(Style::Green, cwd, cwd, &["foo\nbar".into()]).is_none());
    }
}

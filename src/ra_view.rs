//! The source lines used for a CLI answer. Capture immutable editor text when
//! sending the request; an edit or disconnect can arrive before the response.
use super::{MAX_LSP_MESSAGE, uri_to_path};
use crate::observe::Stamp;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

pub(super) type Buffers = BTreeMap<String, Arc<String>>;

fn read_disk(uri: &str, length: Option<usize>) -> Option<(String, Stamp)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(uri_to_path(uri)?)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.len() > MAX_LSP_MESSAGE as u64
        || length.is_some_and(|n| meta.len() != n as u64)
    {
        return None;
    }
    let mut text = String::new();
    (&file)
        .take(MAX_LSP_MESSAGE as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    let stamp = Stamp::of(&meta);
    (text.len() as u64 == meta.len() && Stamp::of(&file.metadata().ok()?) == stamp)
        .then_some((text, stamp))
}

pub(super) fn disk_text(uri: &str) -> Option<String> {
    read_disk(uri, None).map(|(text, _)| text)
}

pub(super) fn disk_snapshot(uri: &str) -> Option<(String, Stamp)> {
    read_disk(uri, None)
}

pub(super) fn matching_stamp(uri: &str, text: &str) -> Option<Stamp> {
    let (disk, stamp) = read_disk(uri, Some(text.len()))?;
    (disk == text).then_some(stamp)
}

/// Include only the lines needed to display this response. A dirty query
/// origin is identified even when a search returns no locations.
pub(super) fn annotate(
    reply: &mut Value,
    origin: Option<&str>,
    buffers: &Buffers,
    include_siblings: bool,
) {
    if buffers.is_empty() {
        return;
    }
    let mut wanted = BTreeMap::<&str, BTreeSet<u64>>::new();
    if let Some((uri, _)) = origin.and_then(|u| buffers.get_key_value(u)) {
        wanted.entry(uri).or_default();
    }
    if origin.is_none() || include_siblings {
        for uri in buffers.keys() {
            wanted.entry(uri).or_default();
        }
    }
    fn visit<'a>(
        v: &'a Value,
        uri: Option<&'a str>,
        buffers: &'a Buffers,
        wanted: &mut BTreeMap<&'a str, BTreeSet<u64>>,
    ) {
        match v {
            Value::Array(items) => {
                for item in items {
                    visit(item, uri, buffers, wanted);
                }
            }
            Value::Object(map) => {
                let uri = map
                    .get("targetUri")
                    .or_else(|| map.get("uri"))
                    .and_then(Value::as_str)
                    .or(uri);
                if let Some((key, _)) = uri.and_then(|u| buffers.get_key_value(u)) {
                    let lines = wanted.entry(key).or_default();
                    if let Some(n) = map.get("line").and_then(Value::as_u64) {
                        lines.insert(n);
                    }
                }
                for val in map.values() {
                    visit(val, uri, buffers, wanted);
                }
            }
            _ => (),
        }
    }
    if let Some(result) = reply.get("result") {
        visit(result, origin, buffers, &mut wanted);
    }
    let mut selected = BTreeMap::new();
    for (uri, wanted) in wanted {
        let mut lines = BTreeMap::new();
        if let Some(&last) = wanted.last() {
            for (i, line) in buffers[uri].split('\n').enumerate() {
                let i = i as u64;
                if i > last {
                    break;
                }
                if wanted.contains(&i) {
                    lines.insert(i, line.strip_suffix('\r').unwrap_or(line));
                }
            }
        }
        selected.insert(uri, lines);
    }
    if !selected.is_empty() {
        reply["jatoEditorBuffers"] = json!(selected);
    }
}

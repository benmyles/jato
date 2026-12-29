//! Choose a consistent inherited environment before constructing a dev
//! request. The actual process and its recipe always get the same values.
//! The bounded local hints contain only positions in the current caller's
//! settings. They cannot add a directory or supply an environment value.
use super::{Reuse, environment::Literal, search_path};
use crate::cas::Store;
use crate::index::AUX_KIND_DEV_LAUNCH;
use crate::manifest::Env;
use crate::scan::Digest;
use crate::wire::{Reader, Writer};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Clone, PartialEq)]
struct Locale {
    lang: OsString,
    all: Option<OsString>,
}

fn get<'a>(env: &'a Env, key: &str) -> Option<&'a OsString> {
    env.get(OsStr::new(key))
}

impl Locale {
    fn current(env: &Env) -> Option<Self> {
        let lang = get(env, "LANG")?;
        let all = get(env, "LC_ALL");
        let effective = all.unwrap_or(lang);
        if effective.is_empty()
            || effective.len() > 128
            || env
                .iter()
                .any(|(key, value)| key.as_bytes().starts_with(b"LC_") && value != effective)
        {
            return None;
        }
        Some(Self {
            lang: lang.clone(),
            all: all.cloned(),
        })
    }

    // LC_ALL overrides LANG. If the effective locale is uniform, we can
    // express it with LANG alone or with LC_ALL and a fallback language
    // from the caller's own LANGUAGE list. Keep every category and the
    // translation preference list literal. Never equate different locales.
    fn choices(&self, env: &Env) -> Option<(Digest, Vec<Self>)> {
        let effective = self.all.as_ref().unwrap_or(&self.lang);
        let languages = get(env, "LANGUAGE").map_or(&[][..], |s| s.as_bytes());
        if languages.len() > 512 {
            return None;
        }
        let mut h = blake3::Hasher::new_derive_key("jato dev uniform locale v1");
        crate::command::field(&mut h, effective.as_bytes());
        crate::command::field(&mut h, languages);
        let mut choices = vec![
            Self {
                lang: effective.clone(),
                all: None,
            },
            Self {
                lang: effective.clone(),
                all: Some(effective.clone()),
            },
        ];
        if let Some(start) = effective.as_bytes().iter().position(|&b| b == b'.') {
            let encoding = &effective.as_bytes()[start..];
            for language in languages.split(|&b| b == b':').take(16) {
                if !language.is_empty()
                    && language.len() <= 32
                    && language
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
                {
                    choices.push(Self {
                        lang: OsString::from_vec([language, encoding].concat()),
                        all: Some(effective.clone()),
                    });
                }
            }
        }
        Some((*h.finalize().as_bytes(), choices))
    }
}

#[derive(Default)]
pub(crate) struct Changes {
    path: Option<OsString>,
    locale: Option<Locale>,
}

impl Changes {
    pub fn empty(&self) -> bool {
        self.path.is_none() && self.locale.is_none()
    }

    fn each(&self, mut f: impl FnMut(&str, Option<&OsStr>)) {
        if let Some(path) = &self.path {
            f("PATH", Some(path));
        }
        if let Some(locale) = &self.locale {
            f("LANG", Some(&locale.lang));
            f("LC_ALL", locale.all.as_deref());
        }
    }

    pub fn command(&self, cmd: &mut Command) {
        self.each(|k, v| {
            if let Some(v) = v {
                cmd.env(k, v);
            } else {
                cmd.env_remove(k);
            }
        });
    }

    pub fn apply(&self, env: &mut Env) {
        self.each(|k, v| {
            if let Some(v) = v {
                env.insert(k.into(), v.to_owned());
            } else {
                env.remove(OsStr::new(k));
            }
        });
    }

    /// # Safety
    /// Only the single-threaded compiler wrapper may call this.
    pub unsafe fn apply_to_wrapper(&self) {
        self.each(|k, v| unsafe {
            if let Some(v) = v {
                std::env::set_var(k, v);
            } else {
                std::env::remove_var(k);
            }
        });
    }

    pub fn send(&self, w: &mut Writer) {
        w.optional(self.path.as_ref().map(|p| p.as_bytes()));
        w.optional(self.locale.as_ref().map(|l| l.lang.as_bytes()));
        if let Some(l) = &self.locale {
            w.optional(l.all.as_ref().map(|s| s.as_bytes()));
        }
    }

    pub fn read(r: &mut Reader<'_>) -> anyhow::Result<Self> {
        let os = |b: &[u8]| OsStr::from_bytes(b).to_owned();
        let path = r.optional()?.map(os);
        let locale = match r.optional()? {
            Some(lang) => Some(Locale {
                lang: os(lang),
                all: r.optional()?.map(os),
            }),
            None => None,
        };
        Ok(Self { path, locale })
    }
}

// A live Cargo passes its literal settings to programs and tests. Only
// adjust a direct compiler or build script that inherited those settings.
struct Live {
    path: Option<(OsString, OsString)>,
    locale: Option<(Locale, Locale)>,
}
static LIVE: OnceLock<Live> = OnceLock::new();

pub(crate) fn for_child(env: &mut Env, script: bool) -> Changes {
    let Some(live) = LIVE.get() else {
        return Changes::default();
    };
    let path = live
        .path
        .as_ref()
        .and_then(|(raw, chosen)| search_path::for_child(raw, chosen, env, script));
    let locale = live.locale.as_ref().and_then(|(raw, chosen)| {
        (Locale::current(env).as_ref() == Some(raw)
            && !["LANG", "LC_ALL", "LANGUAGE"]
                .iter()
                .any(|s| crate::command::declares_env_name(env, s.as_bytes())))
        .then(|| chosen.clone())
    });
    let changes = Changes { path, locale };
    changes.apply(env);
    changes
}

#[derive(Default)]
pub(crate) struct Plan {
    pub cargo: Changes,
    literal: Option<Literal>,
    whole: bool,
    store: Option<Box<Store>>,
    pending: Vec<(Digest, Vec<u8>)>,
}

impl Plan {
    pub fn new(reuse: Reuse, literal: Option<Literal>) -> Self {
        Self {
            literal,
            whole: reuse == Reuse::BuildAndCompilers,
            ..Self::default()
        }
    }

    fn prior(&mut self, store: &Store, key: Digest, layout: &[u8]) -> Option<Vec<u8>> {
        if let Some((_, prior)) = store.get_aux(AUX_KIND_DEV_LAUNCH, &key) {
            Some(prior)
        } else {
            self.store
                .get_or_insert_with(|| Box::new(store.for_worker()));
            self.pending.push((key, layout.to_vec()));
            None
        }
    }

    pub fn select(&mut self, store: &Store, env: &mut Env) {
        let Some(literal) = self.literal.take() else {
            return;
        };
        let mut live = Live {
            path: None,
            locale: None,
        };
        if !literal.path
            && let Some(raw) = get(env, "PATH")
            && let Some(layout) = search_path::Layout::parse(raw)
        {
            let chosen = self
                .prior(store, layout.key(), &layout.order)
                .and_then(|prior| layout.restore(&prior));
            search_path::remember(raw, chosen.as_deref());
            live.path = chosen.map(|path| (raw.clone(), path));
        }
        if !literal.locale
            && let Some(raw) = Locale::current(env)
            && let Some((key, choices)) = raw.choices(env)
            && let Some(idx) = choices.iter().position(|choice| choice == &raw)
            && let Some(prior) = self.prior(store, key, &[idx as u8])
            && let [i] = prior.as_slice()
            && let Some(locale) = choices.get(*i as usize)
            && locale != &raw
        {
            live.locale = Some((raw, locale.clone()));
        }
        if self.whole {
            self.cargo.path = live.path.map(|(_, p)| p);
            self.cargo.locale = live.locale.map(|(_, l)| l);
            self.cargo.apply(env);
        } else if live.path.is_some() || live.locale.is_some() {
            let _ = LIVE.set(live);
        }
    }

    // An interrupted first attempt cannot select a spelling. Losing a
    // hint can only cost reuse. The recipe still checks every input.
    pub fn finish(self, status: i32) -> i32 {
        if status == 0
            && let Some(store) = self.store
        {
            for (key, layout) in self.pending {
                if store.get_aux(AUX_KIND_DEV_LAUNCH, &key).is_none() {
                    store.put_aux(AUX_KIND_DEV_LAUNCH, &key, &layout);
                }
            }
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_templates_require_the_same_effective_categories_and_languages() {
        let mut env: Env = [
            ("LANG".into(), "C.UTF-8".into()),
            ("LANGUAGE".into(), "fr:de_DE".into()),
        ]
        .into();
        let simple = Locale::current(&env).unwrap();
        let (key, choices) = simple.choices(&env).unwrap();
        env.insert("LANG".into(), "de_DE.UTF-8".into());
        env.insert("LC_ALL".into(), "C.UTF-8".into());
        let masked = Locale::current(&env).unwrap();
        assert_eq!(key, masked.choices(&env).unwrap().0);
        assert!(choices.contains(&masked));
        env.insert("LC_TIME".into(), "C".into());
        assert!(Locale::current(&env).is_none());
        env.remove(OsStr::new("LC_TIME"));
        env.insert("LANGUAGE".into(), "de_DE:fr".into());
        assert_ne!(key, masked.choices(&env).unwrap().0);
        env.insert("LANGUAGE".into(), "fr:de_DE".into());
        env.remove(OsStr::new("LC_ALL"));
        assert_ne!(key, Locale::current(&env).unwrap().choices(&env).unwrap().0);
    }
}

use std::{borrow::Cow, collections::HashMap, path::Path, sync::Arc};

use anyhow::{bail, Context};
use helix_core::{syntax::Loader, unicode::width::UnicodeWidthStr};
use serde::Deserialize;

mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtin_icons.rs"));
}

fn lookup_str<'a>(table: &'a [(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    table
        .binary_search_by_key(&key, |&(k, _)| k)
        .ok()
        .map(|i| table[i].1)
}

fn lookup_glyph(id: &str) -> Option<char> {
    builtin::BUILTIN_FILE_ICONS
        .binary_search_by_key(&id, |&(k, _)| k)
        .ok()
        .map(|i| builtin::BUILTIN_FILE_ICONS[i].1)
}

fn lookup_named_dir(name: &str, expanded: bool) -> Option<&'static str> {
    let idx = builtin::BUILTIN_NAMED_DIRECTORIES
        .binary_search_by_key(&name, |&(k, _)| k)
        .ok()?;
    let (collapsed, expanded_id) = builtin::BUILTIN_NAMED_DIRECTORIES[idx].1;
    if expanded {
        expanded_id
    } else {
        collapsed
    }
}

fn ascii_lowercase(name: &str) -> Cow<'_, str> {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

/// Associations resolve to icon IDs so glyph overrides apply to every use of an icon.
/// Built-in associations live in static compile-time tables; only user overrides allocate.
#[derive(Default)]
pub(super) struct IconTheme {
    overrides: Option<IconOverrides>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawIconOverrides {
    file_icons: HashMap<String, String>,
    file_stems: HashMap<String, String>,
    file_suffixes: HashMap<String, String>,
    language_icons: HashMap<String, String>,
    directory_icons: DirectoryIcons,
    named_directory_icons: HashMap<String, DirectoryIcons>,
}

struct IconOverrides {
    file_icons: HashMap<String, char>,
    file_stems: HashMap<String, String>,
    file_suffixes: HashMap<String, String>,
    language_icons: HashMap<String, String>,
    directory_icons: DirectoryIcons,
    named_directory_icons: HashMap<String, DirectoryIcons>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DirectoryIcons {
    collapsed: Option<String>,
    expanded: Option<String>,
}

impl DirectoryIcons {
    fn get(&self, expanded: bool) -> Option<&str> {
        if expanded {
            self.expanded.as_deref()
        } else {
            self.collapsed.as_deref()
        }
    }
}

impl IconTheme {
    pub(super) fn builtin() -> Arc<Self> {
        Arc::new(Self { overrides: None })
    }

    /// Load a user overlay once when the sidebar opens. Invalid overlays leave defaults intact.
    pub(super) fn load(path: &Path) -> Arc<Self> {
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::builtin(),
            Err(err) => {
                log::warn!("failed to read icon theme {}: {err}", path.display());
                return Self::builtin();
            }
        };
        match Self::parse_and_validate(&source) {
            Ok(overrides) => Arc::new(Self {
                overrides: Some(overrides),
            }),
            Err(err) => {
                log::warn!("failed to load icon theme {}: {err:#}", path.display());
                Self::builtin()
            }
        }
    }

    fn parse_and_validate(source: &str) -> anyhow::Result<IconOverrides> {
        fn normalize<T>(map: HashMap<String, T>) -> anyhow::Result<HashMap<String, T>> {
            let mut normalized = HashMap::with_capacity(map.len());
            for (key, value) in map {
                let key = key.to_ascii_lowercase();
                if normalized.contains_key(&key) {
                    bail!("duplicate icon association {key:?} (names are case-insensitive)");
                }
                normalized.insert(key, value);
            }
            Ok(normalized)
        }

        let raw: RawIconOverrides = toml::from_str(source).context("invalid icon theme TOML")?;
        let mut file_icons = HashMap::with_capacity(raw.file_icons.len());
        for (id, glyph) in raw.file_icons {
            let mut chars = glyph.chars();
            let Some(ch) = chars.next() else {
                bail!("icon {id:?} must be a single glyph occupying one terminal column");
            };
            if chars.next().is_some() || glyph.width() != 1 || ch.is_control() {
                bail!("icon {id:?} must be a single glyph occupying one terminal column");
            }
            file_icons.insert(id, ch);
        }
        let file_stems = normalize(raw.file_stems)?;
        let file_suffixes = normalize(raw.file_suffixes)?;
        let named_directory_icons = normalize(raw.named_directory_icons)?;

        let check = |id: &str| -> anyhow::Result<()> {
            if !file_icons.contains_key(id) && lookup_glyph(id).is_none() {
                bail!("unknown icon ID {id:?}");
            }
            Ok(())
        };
        for id in file_stems
            .values()
            .chain(file_suffixes.values())
            .chain(raw.language_icons.values())
        {
            check(id)?;
        }
        for icons in
            std::iter::once(&raw.directory_icons).chain(named_directory_icons.values())
        {
            for id in [&icons.collapsed, &icons.expanded].into_iter().flatten() {
                check(id)?;
            }
        }

        Ok(IconOverrides {
            file_icons,
            file_stems,
            file_suffixes,
            language_icons: raw.language_icons,
            directory_icons: raw.directory_icons,
            named_directory_icons,
        })
    }

    fn resolve_glyph(&self, id: &str) -> char {
        if let Some(overrides) = &self.overrides {
            if let Some(&glyph) = overrides.file_icons.get(id) {
                return glyph;
            }
        }
        lookup_glyph(id).expect("validated icon ID")
    }

    pub(super) fn directory_icon(&self, path: &Path, expanded: bool) -> char {
        let raw_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let name = ascii_lowercase(raw_name);
        let id = self
            .overrides
            .as_ref()
            .and_then(|o| o.named_directory_icons.get(name.as_ref()))
            .and_then(|icons| icons.get(expanded))
            .or_else(|| lookup_named_dir(name.as_ref(), expanded))
            .or_else(|| {
                self.overrides
                    .as_ref()
                    .and_then(|o| o.directory_icons.get(expanded))
            })
            .unwrap_or(if expanded {
                builtin::BUILTIN_DIR_EXPANDED
            } else {
                builtin::BUILTIN_DIR_COLLAPSED
            });
        self.resolve_glyph(id)
    }

    pub(super) fn file_icon(&self, path: &Path, loader: &Loader) -> char {
        let raw_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let name = ascii_lowercase(raw_name);
        let lookup_stem = |candidate: &str| -> Option<&str> {
            self.overrides
                .as_ref()
                .and_then(|o| o.file_stems.get(candidate).map(String::as_str))
                .or_else(|| lookup_str(builtin::BUILTIN_FILE_STEMS, candidate))
        };
        let lookup_suffix = |candidate: &str| -> Option<&str> {
            self.overrides
                .as_ref()
                .and_then(|o| o.file_suffixes.get(candidate).map(String::as_str))
                .or_else(|| lookup_str(builtin::BUILTIN_FILE_SUFFIXES, candidate))
        };
        // Try the full name, then successively shorter compound suffixes.
        // This lets a rule for stories.tsx take precedence over tsx.
        let mut candidate = name.as_ref();
        loop {
            if let Some(id) = lookup_stem(candidate).or_else(|| lookup_suffix(candidate)) {
                return self.resolve_glyph(id);
            }
            match candidate.split_once('.') {
                Some((_, suffix)) => candidate = suffix,
                None => break,
            }
        }
        // Preserve named-file associations for variants such as Dockerfile.prod.
        if let Some((stem, _)) = name.split_once('.') {
            if let Some(id) = lookup_stem(stem) {
                return self.resolve_glyph(id);
            }
        }
        // Language detection covers custom file-types from languages.toml.
        if let Some(language) = loader.language_for_filename(path) {
            let language = loader.language(language);
            let lang_id = language.config().language_id.as_str();
            let id = self
                .overrides
                .as_ref()
                .and_then(|o| o.language_icons.get(lang_id).map(String::as_str))
                .or_else(|| lookup_str(builtin::BUILTIN_LANGUAGE_ICONS, lang_id));
            if let Some(id) = id {
                return self.resolve_glyph(id);
            }
        }
        self.resolve_glyph("default")
    }
}

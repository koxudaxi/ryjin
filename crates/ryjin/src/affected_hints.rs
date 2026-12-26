//! Static dynamic-import and resource/file hint extraction built on `heki_semantic::load_hints`.

use heki_ast::ParsedModule;
use heki_semantic::{HintText, LoadHint, LoadKind, SemanticModel, resolve_relative_module};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CachedLoadHint {
    pub kind: CachedLoadKind,
    pub is_prefix: bool,
    pub text: String,
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum CachedLoadKind {
    Import,
    File,
    Resource,
}

pub(crate) fn extract_load_hints(
    model: &SemanticModel,
    parsed: &ParsedModule,
) -> Vec<CachedLoadHint> {
    model
        .load_hints(parsed)
        .into_iter()
        .map(|h: LoadHint| {
            let (kind, (is_prefix, text)) = match h.kind {
                LoadKind::Import => (CachedLoadKind::Import, split_hint_text(h.text)),
                LoadKind::Open | LoadKind::Path => (CachedLoadKind::File, split_hint_text(h.text)),
                LoadKind::Resource => (CachedLoadKind::Resource, split_hint_text(h.text)),
            };
            CachedLoadHint {
                kind,
                is_prefix,
                text,
                anchor: h.anchor,
            }
        })
        .collect()
}

fn split_hint_text(t: HintText) -> (bool, String) {
    match t {
        HintText::Literal(s) => (false, s),
        HintText::Prefix(s) => (true, s),
    }
}

fn normalize_hint_rel(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_start_matches('/').to_string()
}

pub(crate) fn resolve_import_hint_targets(
    importer_module: &str,
    importer_is_package: bool,
    hint: &CachedLoadHint,
    mod_to_idx: &FxHashMap<String, usize>,
) -> Vec<usize> {
    if hint.kind != CachedLoadKind::Import {
        return Vec::new();
    }
    let trimmed = hint.text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let resolved = if let Some(rest) = trimmed.strip_prefix('.') {
        let level = trimmed.chars().take_while(|&c| c == '.').count() as u32;
        let mod_tail = rest.trim_start_matches('.');
        let anchor_mod = hint.anchor.as_deref().unwrap_or(importer_module);
        let anchor_pkg = if hint.anchor.is_some() {
            true
        } else {
            importer_is_package
        };
        resolve_relative_module(
            anchor_mod,
            anchor_pkg,
            level,
            (!mod_tail.is_empty()).then_some(mod_tail),
            false,
        )
        .unwrap_or_else(|| mod_tail.to_string())
    } else if let Some(ref anchor) = hint.anchor
        && !anchor.is_empty()
        && !hint.is_prefix
        && !mod_to_idx.contains_key(trimmed)
    {
        format!("{anchor}.{trimmed}")
    } else {
        trimmed.to_string()
    };
    if resolved.is_empty() {
        return Vec::new();
    }
    if hint.is_prefix {
        let mut out = Vec::new();
        for (mod_name, &idx) in mod_to_idx {
            if mod_name.starts_with(&resolved) {
                out.push(idx);
            }
        }
        out
    } else {
        let mut out = Vec::new();
        if let Some(&idx) = mod_to_idx.get(&resolved) {
            out.push(idx);
        } else {
            let mut prefix = String::new();
            for part in resolved.split('.').filter(|p| !p.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(&idx) = mod_to_idx.get(&prefix) {
                    out.push(idx);
                }
            }
        }
        out
    }
}

pub(crate) fn hint_matches_data_rel(
    root: &Path,
    hint: &CachedLoadHint,
    changed_rel: &str,
    owner_rel: &str,
) -> bool {
    let norm_changed = normalize_hint_rel(changed_rel);
    if norm_changed.is_empty() {
        return false;
    }
    let norm_text = normalize_hint_rel(&hint.text);
    if norm_text.is_empty() {
        return false;
    }
    let matches_candidate = |cand: &str| {
        let c = normalize_hint_rel(cand);
        if c.is_empty() {
            return false;
        }
        if hint.is_prefix {
            norm_changed.starts_with(&c)
        } else {
            norm_changed == c || norm_changed.starts_with(&format!("{c}/"))
        }
    };
    if matches_candidate(&norm_text) {
        return true;
    }
    if hint.kind == CachedLoadKind::Resource
        && let Some(ref anchor) = hint.anchor
    {
        let pkg_dir = anchor.replace('.', "/");
        if matches_candidate(&format!("{pkg_dir}/{norm_text}"))
            || matches_candidate(&format!("src/{pkg_dir}/{norm_text}"))
        {
            return true;
        }
    }
    if let Some(parent) = Path::new(owner_rel).parent() {
        let p_str = parent.to_string_lossy().replace('\\', "/");
        if !p_str.is_empty() && matches_candidate(&format!("{p_str}/{norm_text}")) {
            return true;
        }
    }
    let _ = root;
    false
}

/// Build an effective `heki_env::pytest_settings::TestFiles` honoring pytest's default
/// `python_files = test_*.py *_test.py` when omitted in the project config.
pub(crate) fn effective_test_files(
    root: &Path,
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
) -> heki_env::pytest_settings::TestFiles {
    let mut settings = heki_env::pytest_settings::resolve_pytest_settings(root, None);
    let mut overrides: Vec<String> = Vec::new();
    if let Some(pats) = python_files.filter(|p| !p.is_empty()) {
        overrides.push(format!("python_files={}", pats.join(" ")));
    } else if settings.python_files().is_none() {
        overrides.push("python_files=test_*.py *_test.py".to_string());
    }
    // Always pass `testpaths=` when absent so nonexistent or overridden config testpaths do not filter discovery.
    overrides.push(format!("testpaths={}", testpaths.unwrap_or(&[]).join(" ")));
    if let Ok(overridden) = settings.clone().with_overrides(&overrides) {
        settings = overridden;
    }
    heki_env::pytest_settings::TestFiles::of(&settings)
}

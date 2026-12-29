//! Semantic early-cutoff hashing built on `heki_semantic::semantic_fingerprint`.

use crate::semantic_hazards::{
    ModuleHazardFlags, analyze_module_hazards, resolve_target_runtime_profile,
};
use anyhow::Result;
use heki_ast::{LineIndex, parse_module, read_source};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{analyze_module, semantic_fingerprint};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub fn semantic_hash_source_with_profile(
    src: &str,
    doctest_active: bool,
    profile: RuntimeProfile,
) -> Result<String> {
    if doctest_active {
        return Ok(blake3::hash(src.as_bytes()).to_hex().to_string());
    }
    let parsed = parse_module(src).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let model = analyze_module(&parsed, src, profile);
    let line_idx = LineIndex::from_source(src);
    let mod_flags = analyze_module_hazards(&parsed, src, &model).flags;
    if mod_flags.contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC)
        || mod_flags.contains(ModuleHazardFlags::DYNAMIC_ATTR_ACCESS)
        || model
            .module_hazards(&parsed, &line_idx)
            .module
            .may(heki_semantic::ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC)
    {
        return Ok(blake3::hash(src.as_bytes()).to_hex().to_string());
    }
    Ok(semantic_fingerprint(&parsed, src, &model)
        .to_hex()
        .to_string())
}

pub fn semantic_hash_source_with_options(src: &str, doctest_active: bool) -> Result<String> {
    semantic_hash_source_with_profile(
        src,
        doctest_active,
        RuntimeProfile::from(PythonVersion::PY314),
    )
}

pub fn semantic_hash_source(src: &str) -> Result<String> {
    semantic_hash_source_with_options(src, false)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GreenSemCache {
    #[serde(default)]
    scopes: FxHashMap<String, FxHashMap<String, String>>,
}

fn green_cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join("sem_green_v3.json")
}

fn load_green_cache(root: &Path) -> GreenSemCache {
    std::fs::read(green_cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub enum EarlyCutoffOutcome {
    /// Every changed file matches the last passing semantic AST hash.
    CutoffHit {
        elapsed_ms: f64,
        checked_files: usize,
    },
    /// One or more files have genuine semantic changes (or no green baseline yet).
    NeedsExecution {
        elapsed_ms: f64,
        semantically_changed: Vec<PathBuf>,
        computed_hashes: Vec<(String, String)>,
    },
}

fn project_uses_doctest(root: &Path) -> bool {
    for fname in [
        "pyproject.toml",
        "pytest.ini",
        ".pytest.ini",
        "tox.ini",
        "setup.cfg",
    ] {
        if let Ok(text) = std::fs::read_to_string(root.join(fname))
            && text.contains("doctest")
        {
            return true;
        }
    }
    false
}

pub fn check_semantic_early_cutoff(root: &Path, changed_files: &[PathBuf]) -> EarlyCutoffOutcome {
    let doctest_active = project_uses_doctest(root);
    check_semantic_early_cutoff_scoped(root, changed_files, "default", doctest_active)
}

pub fn check_semantic_early_cutoff_scoped(
    root: &Path,
    changed_files: &[PathBuf],
    scope_key: &str,
    doctest_active: bool,
) -> EarlyCutoffOutcome {
    let t0 = Instant::now();
    let profile = resolve_target_runtime_profile(root, None);
    let cache = load_green_cache(root);
    let scoped = cache.scopes.get(scope_key);
    let mut semantically_changed = Vec::new();
    let mut computed_hashes = Vec::new();

    for cf in changed_files {
        let abs = if cf.is_absolute() {
            cf.clone()
        } else {
            root.join(cf)
        };
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/");

        let Ok(src) = read_source(&abs) else {
            semantically_changed.push(cf.clone());
            continue;
        };
        let Ok(new_hash) = semantic_hash_source_with_profile(&src, doctest_active, profile) else {
            semantically_changed.push(cf.clone());
            continue;
        };
        if scoped.and_then(|m| m.get(&rel)) != Some(&new_hash) {
            semantically_changed.push(cf.clone());
        }
        computed_hashes.push((rel, new_hash));
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if semantically_changed.is_empty()
        && computed_hashes.len() == changed_files.len()
        && !computed_hashes.is_empty()
    {
        EarlyCutoffOutcome::CutoffHit {
            elapsed_ms,
            checked_files: computed_hashes.len(),
        }
    } else {
        EarlyCutoffOutcome::NeedsExecution {
            elapsed_ms,
            semantically_changed,
            computed_hashes,
        }
    }
}

pub fn record_green_hashes(root: &Path, hashes: &[(String, String)]) {
    record_green_hashes_scoped(root, "default", hashes);
}

pub fn record_green_hashes_scoped(root: &Path, scope_key: &str, hashes: &[(String, String)]) {
    if hashes.is_empty() {
        return;
    }
    let mut cache = load_green_cache(root);
    let entry = cache.scopes.entry(scope_key.to_string()).or_default();
    for (rel, h) in hashes {
        entry.insert(rel.clone(), h.clone());
    }
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join("sem_green_v3.json");
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = std::fs::write(path, bytes);
    }
}

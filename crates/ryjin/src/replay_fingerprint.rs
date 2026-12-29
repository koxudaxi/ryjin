//! Two-stage semantic AST fingerprinting and statement-bijection line/arc remapping
//! for `--replay-cache`, built on `heki_semantic::module_fingerprints`.

use crate::semantic_hazards::{
    ModuleHazardFlags, analyze_module_hazards, resolve_known_target_python_version,
    resolve_target_runtime_profile,
};
use heki_ast::{LineIndex, parse_module, read_source};
use heki_env::project_layout::{detect_project_source_roots, module_of_path};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{ModuleIdentity, analyze_module, module_fingerprints, resolve_relative_module};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "replay_env.rs"]
mod replay_env;
pub use super::partial::{blake2b_256_hex, read_replay_allow_pure_binaries, verify_data_digest};
pub use replay_env::{
    CollectionEnvDeps, EnvAccess, capture_replay_user_env, compute_capsule_env_access,
    compute_scope_env_access, env_values_match, is_collection_sensitive, is_runtime_scope_env_key,
    normalize_rel_path, snapshot_env_values, validate_and_collect_test_parts,
};
use replay_env::{
    collect_env_access_by_symbol, collect_stateful_symbol_callees, compute_attr_meta_fp,
};

#[path = "replay_nondet.rs"]
mod replay_nondet;
use replay_nondet::analyze_module_nondet;
pub use replay_nondet::{
    ModuleNondetInfo, ancestor_conftest_rels, capsule_has_unmocked_nondeterminism,
    explain_capsule_nondeterminism,
};

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
    "target",
    "build",
    "dist",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".ruff_cache",
    ".eggs",
    "site-packages",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SymbolFp {
    pub body_fp: String,
    pub first_lineno: u32,
    pub end_lineno: u32,
    pub live_stmt_lines: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FunctionSpanFp {
    pub qualname: String,
    pub is_overload: bool,
    pub ordinal: u32,
    pub body_fp: String,
    pub first_lineno: u32,
    pub end_lineno: u32,
    pub live_stmt_lines: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModuleFp {
    pub file_hash: String,
    pub top_level_fp: String,
    pub top_level_lines: Vec<u32>,
    pub unsafe_ast_shift: bool,
    pub symbols: BTreeMap<String, SymbolFp>,
    #[serde(default)]
    pub class_qualnames: BTreeSet<String>,
    #[serde(default)]
    pub type_alias_qualnames: BTreeSet<String>,
    #[serde(default)]
    pub function_spans: Vec<FunctionSpanFp>,
    #[serde(default)]
    pub direct_imports: BTreeSet<String>,
    #[serde(default)]
    pub module_init_fp: String,
    #[serde(default)]
    pub uses_unmocked_nondeterminism: bool,
    #[serde(flatten)]
    pub nondet: ModuleNondetInfo,
    #[serde(default)]
    pub env_access: EnvAccess,
    #[serde(default)]
    pub top_level_env_access: EnvAccess,
    #[serde(default)]
    pub symbol_env_access: BTreeMap<String, EnvAccess>,
    #[serde(default)]
    pub stateful_symbol_callees: BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub has_dynamic_attr: bool,
    #[serde(default)]
    pub attr_meta_fp: String,
}

impl ModuleFp {
    /// Return true when runtime code execution for `qn` is covered by `top_level_fp`
    /// (module body, class bodies, PEP 695 type aliases, or synthetic PEP 649/comprehension frames).
    pub fn is_top_level_covered_qualname(&self, qn: &str) -> bool {
        if self.symbols.contains_key(qn) {
            return false;
        }
        if qn == "<module>" || qn == "__annotate__" {
            return true;
        }
        if self.class_qualnames.contains(qn) || self.type_alias_qualnames.contains(qn) {
            return true;
        }
        if let Some((prefix, last)) = qn.rsplit_once('.') {
            if last.starts_with('<')
                && (self.class_qualnames.contains(prefix)
                    || self.type_alias_qualnames.contains(prefix))
            {
                return true;
            }
            if last == "__annotate__"
                && (self.class_qualnames.contains(prefix)
                    || self.symbols.contains_key(prefix)
                    || self.type_alias_qualnames.contains(prefix))
            {
                return true;
            }
        }
        false
    }
}

fn collect_class_and_type_alias_qualnames(
    stmts: &[heki_ast::raw_ast::Stmt],
    class_prefix: Option<&str>,
    classes: &mut BTreeSet<String>,
    type_aliases: &mut BTreeSet<String>,
) {
    use heki_ast::raw_ast::Stmt;
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(_) => {}
            Stmt::ClassDef(c) => {
                let qn = match class_prefix {
                    Some(p) => format!("{p}.{}", c.name.as_str()),
                    None => c.name.as_str().to_string(),
                };
                classes.insert(qn.clone());
                collect_class_and_type_alias_qualnames(&c.body, Some(&qn), classes, type_aliases);
            }
            Stmt::TypeAlias(ta) => {
                if let heki_ast::raw_ast::Expr::Name(n) = ta.name.as_ref() {
                    let qn = match class_prefix {
                        Some(p) => format!("{p}.{}", n.id.as_str()),
                        None => n.id.as_str().to_string(),
                    };
                    type_aliases.insert(qn);
                }
            }
            Stmt::If(i) => {
                collect_class_and_type_alias_qualnames(
                    &i.body,
                    class_prefix,
                    classes,
                    type_aliases,
                );
                for cl in &i.elif_else_clauses {
                    collect_class_and_type_alias_qualnames(
                        &cl.body,
                        class_prefix,
                        classes,
                        type_aliases,
                    );
                }
            }
            Stmt::Try(t) => {
                collect_class_and_type_alias_qualnames(
                    &t.body,
                    class_prefix,
                    classes,
                    type_aliases,
                );
                for h in &t.handlers {
                    let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                    collect_class_and_type_alias_qualnames(
                        &eh.body,
                        class_prefix,
                        classes,
                        type_aliases,
                    );
                }
                collect_class_and_type_alias_qualnames(
                    &t.orelse,
                    class_prefix,
                    classes,
                    type_aliases,
                );
                collect_class_and_type_alias_qualnames(
                    &t.finalbody,
                    class_prefix,
                    classes,
                    type_aliases,
                );
            }
            Stmt::With(w) => {
                collect_class_and_type_alias_qualnames(
                    &w.body,
                    class_prefix,
                    classes,
                    type_aliases,
                );
            }
            Stmt::For(f) => {
                collect_class_and_type_alias_qualnames(
                    &f.body,
                    class_prefix,
                    classes,
                    type_aliases,
                );
                collect_class_and_type_alias_qualnames(
                    &f.orelse,
                    class_prefix,
                    classes,
                    type_aliases,
                );
            }
            Stmt::While(w) => {
                collect_class_and_type_alias_qualnames(
                    &w.body,
                    class_prefix,
                    classes,
                    type_aliases,
                );
                collect_class_and_type_alias_qualnames(
                    &w.orelse,
                    class_prefix,
                    classes,
                    type_aliases,
                );
            }
            Stmt::Match(m) => {
                for case in &m.cases {
                    collect_class_and_type_alias_qualnames(
                        &case.body,
                        class_prefix,
                        classes,
                        type_aliases,
                    );
                }
            }
            _ => {}
        }
    }
}

pub(super) struct RepoImportIndex {
    mod_to_rel: FxHashMap<String, String>,
    pkg_children: FxHashMap<String, Vec<String>>,
}

fn resolve_direct_imports(
    self_rel: &str,
    identity: ModuleIdentity<'_>,
    model: &heki_semantic::SemanticModel,
    hazards: &crate::semantic_hazards::ModuleHazardAnalysis,
    idx: &RepoImportIndex,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let add_prefixes = |mod_name: &str, out: &mut BTreeSet<String>| {
        let mut prefix = String::new();
        for part in mod_name.split('.').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(rel) = idx.mod_to_rel.get(&prefix)
                && rel != self_rel
            {
                out.insert(rel.clone());
            }
        }
    };
    for imp in &model.imports {
        if imp.in_type_checking && hazards.can_prune_type_checking_binding(&imp.bound_name) {
            continue;
        }
        let base_mod = if imp.level > 0 {
            resolve_relative_module(
                identity.name,
                identity.is_package,
                imp.level,
                imp.module.as_deref(),
                false,
            )
        } else {
            imp.module.clone()
        };
        if let Some(base) = base_mod.as_deref().filter(|s| !s.is_empty()) {
            add_prefixes(base, &mut out);
            if imp.is_from {
                if imp.imported_name == "*" {
                    if let Some(children) = idx.pkg_children.get(base) {
                        for child_rel in children {
                            if child_rel != self_rel {
                                out.insert(child_rel.clone());
                            }
                        }
                    }
                } else if !imp.imported_name.is_empty() {
                    let sub = format!("{base}.{}", imp.imported_name);
                    if let Some(rel) = idx.mod_to_rel.get(&sub)
                        && rel != self_rel
                    {
                        out.insert(rel.clone());
                    }
                }
            }
        } else if imp.is_from && imp.level == 0 && !imp.imported_name.is_empty() {
            add_prefixes(&imp.imported_name, &mut out);
        } else if imp.is_from && imp.level > 0 && imp.imported_name == "*" {
            if let Some(pkg) =
                resolve_relative_module(identity.name, identity.is_package, imp.level, None, false)
                && let Some(children) = idx.pkg_children.get(&pkg)
            {
                for child_rel in children {
                    if child_rel != self_rel {
                        out.insert(child_rel.clone());
                    }
                }
            }
        } else if imp.is_from
            && imp.level > 0
            && !imp.imported_name.is_empty()
            && let Some(sub) = resolve_relative_module(
                identity.name,
                identity.is_package,
                imp.level,
                Some(imp.imported_name.as_str()),
                false,
            )
        {
            add_prefixes(&sub, &mut out);
        }
    }
    out
}

pub fn build_transitive_import_closures(
    fps: &BTreeMap<String, ModuleFp>,
) -> FxHashMap<String, BTreeSet<String>> {
    let mut closures: FxHashMap<String, BTreeSet<String>> = FxHashMap::default();
    for start in fps.keys() {
        let mut seen = BTreeSet::new();
        let mut stack = vec![start.as_str()];
        seen.insert(start.clone());
        while let Some(cur) = stack.pop() {
            if let Some(fp) = fps.get(cur) {
                for nxt in &fp.direct_imports {
                    if seen.insert(nxt.clone()) {
                        stack.push(nxt.as_str());
                    }
                }
            }
        }
        closures.insert(start.clone(), seen);
    }
    closures
}

pub struct ModuleLineRemap {
    pub line_map: FxHashMap<u32, u32>,
    pub first_map: FxHashMap<u32, u32>,
    pub uniform_spans: Vec<(u32, u32, i64)>,
    pub changed_old_lines: FxHashSet<u32>,
}

impl ModuleLineRemap {
    pub fn map_line(&self, old_line: u32) -> Option<u32> {
        if self.changed_old_lines.contains(&old_line) {
            return None;
        }
        if let Some(&nl) = self.line_map.get(&old_line) {
            return Some(nl);
        }
        for &(start, end, delta) in &self.uniform_spans {
            if old_line >= start && old_line <= end {
                let shifted = old_line as i64 + delta;
                return (shifted > 0).then_some(shifted as u32);
            }
        }
        None
    }

    pub fn map_arc_endpoint(&self, endpoint: i64) -> Option<i64> {
        if endpoint < 0 {
            let old_first = (-endpoint) as u32;
            let new_first = self
                .first_map
                .get(&old_first)
                .copied()
                .or_else(|| self.line_map.get(&old_first).copied())?;
            Some(-(new_first as i64))
        } else {
            self.map_line(endpoint as u32).map(|ln| ln as i64)
        }
    }
}

fn raw_lines_hash(line_idx: &LineIndex, src: &str, first_line: u32, end_line: u32) -> String {
    let mut h = blake3::Hasher::new();
    for ln in first_line..=end_line.max(first_line) {
        if let Some(txt) = line_idx.line_text(src, ln) {
            h.update(txt.as_bytes());
        }
        h.update(b"\n");
    }
    h.finalize().to_hex().to_string()
}

pub fn fingerprint_module_source(src: &str) -> ModuleFp {
    fingerprint_module_source_with_profile(src, RuntimeProfile::from(PythonVersion::PY314))
}

pub fn fingerprint_module_source_with_profile(src: &str, profile: RuntimeProfile) -> ModuleFp {
    fingerprint_module_source_with_identity(
        src,
        profile,
        "",
        ModuleIdentity {
            name: "",
            is_package: false,
            root_is_package: false,
        },
        None,
    )
}

fn fingerprint_module_source_with_identity(
    src: &str,
    profile: RuntimeProfile,
    self_rel: &str,
    identity: ModuleIdentity<'_>,
    import_idx: Option<&RepoImportIndex>,
) -> ModuleFp {
    let file_hash = blake3::hash(src.as_bytes()).to_hex().to_string();
    let Ok(parsed) = parse_module(src) else {
        return ModuleFp {
            file_hash: file_hash.clone(),
            top_level_fp: file_hash.clone(),
            top_level_lines: Vec::new(),
            unsafe_ast_shift: true,
            symbols: BTreeMap::new(),
            class_qualnames: BTreeSet::new(),
            type_alias_qualnames: BTreeSet::new(),
            function_spans: Vec::new(),
            direct_imports: BTreeSet::new(),
            module_init_fp: file_hash.clone(),
            uses_unmocked_nondeterminism: false,
            nondet: ModuleNondetInfo::default(),
            env_access: EnvAccess::All,
            top_level_env_access: EnvAccess::All,
            symbol_env_access: BTreeMap::new(),
            stateful_symbol_callees: BTreeMap::new(),
            has_dynamic_attr: true,
            attr_meta_fp: file_hash,
        };
    };
    let line_idx = LineIndex::from_source(src);
    let model = analyze_module(&parsed, src, profile);
    let hazards = analyze_module_hazards(&parsed, src, &model);
    let mod_hazards = model.module_hazards(&parsed, &line_idx);
    let introspects = hazards
        .flags
        .contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC)
        || mod_hazards
            .module
            .may(heki_semantic::ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
    // Keep env analysis decoupled from INTROSPECTS_SOURCE_OR_DOC so modules using
    // ordinary getattr/doc introspection do not degrade to EnvAccess::All; runtime
    // os._Environ read hooks capture dynamic env reads soundly.
    let (top_level_env_access, symbol_env_access) =
        collect_env_access_by_symbol(parsed.suite(), false);
    let stateful_symbol_callees = collect_stateful_symbol_callees(
        parsed.suite(),
        &model,
        &mod_hazards,
        self_rel,
        identity,
        import_idx,
    );
    let mut env_access = top_level_env_access.clone();
    for ea in symbol_env_access.values() {
        env_access.merge(ea);
    }
    let nondet = analyze_module_nondet(parsed.suite(), &model);
    let uses_unmocked_nondeterminism = nondet.any_unmocked();

    let mut class_qualnames = BTreeSet::new();
    let mut type_alias_qualnames = BTreeSet::new();
    collect_class_and_type_alias_qualnames(
        parsed.suite(),
        None,
        &mut class_qualnames,
        &mut type_alias_qualnames,
    );
    let direct_imports = import_idx
        .map(|idx| resolve_direct_imports(self_rel, identity, &model, &hazards, idx))
        .unwrap_or_default();

    let mfps = module_fingerprints(&parsed, src, &model, identity, profile);
    let unsafe_ast_shift = introspects;

    let mut overload_ordinals: FxHashMap<&str, u32> = FxHashMap::default();
    let mut non_ov_ordinals: FxHashMap<&str, u32> = FxHashMap::default();
    let mut non_ov_groups: BTreeMap<String, Vec<(u32, SymbolFp)>> = BTreeMap::new();
    let mut function_spans = Vec::with_capacity(mfps.functions.len());
    let mut symbols = BTreeMap::new();
    for fp in &mfps.functions {
        let single_body_fp = if unsafe_ast_shift {
            raw_lines_hash(&line_idx, src, fp.first_line, fp.end_line)
        } else {
            let mut h = blake3::Hasher::new();
            h.update(fp.signature.as_bytes());
            h.update(fp.body.as_bytes());
            h.finalize().to_hex().to_string()
        };
        let ord = if fp.is_overload {
            let slot = overload_ordinals.entry(fp.qualname.as_str()).or_insert(0);
            let cur = *slot;
            *slot += 1;
            cur
        } else {
            let slot = non_ov_ordinals.entry(fp.qualname.as_str()).or_insert(0);
            let cur = *slot;
            *slot += 1;
            cur
        };
        let sym_fp = SymbolFp {
            body_fp: single_body_fp.clone(),
            first_lineno: fp.first_line,
            end_lineno: fp.end_line,
            live_stmt_lines: fp.executable_lines.clone(),
        };
        function_spans.push(FunctionSpanFp {
            qualname: fp.qualname.clone(),
            is_overload: fp.is_overload,
            ordinal: ord,
            body_fp: single_body_fp,
            first_lineno: fp.first_line,
            end_lineno: fp.end_line,
            live_stmt_lines: fp.executable_lines.clone(),
        });
        if fp.is_overload {
            symbols.insert(format!("{}@overload#{ord}", fp.qualname), sym_fp);
        } else {
            non_ov_groups
                .entry(fp.qualname.clone())
                .or_default()
                .push((ord, sym_fp));
        }
    }
    for (qn, group) in non_ov_groups {
        if group.len() == 1 {
            let (_, only) = group.into_iter().next().unwrap();
            symbols.insert(qn, only);
        } else {
            let mut h = blake3::Hasher::new();
            h.update(&(group.len() as u32).to_le_bytes());
            let mut min_first = u32::MAX;
            let mut max_end = 0u32;
            let mut lines = BTreeSet::new();
            for (ord, sym) in &group {
                h.update(&ord.to_le_bytes());
                h.update(sym.body_fp.as_bytes());
                h.update(b"\0");
                min_first = min_first.min(sym.first_lineno);
                max_end = max_end.max(sym.end_lineno);
                lines.extend(sym.live_stmt_lines.iter().copied());
            }
            symbols.insert(
                qn,
                SymbolFp {
                    body_fp: h.finalize().to_hex().to_string(),
                    first_lineno: if min_first == u32::MAX { 0 } else { min_first },
                    end_lineno: max_end,
                    live_stmt_lines: lines.into_iter().collect(),
                },
            );
        }
    }

    let has_dynamic_attr = hazards
        .flags
        .contains(ModuleHazardFlags::DYNAMIC_ATTR_ACCESS);
    let attr_meta_fp = compute_attr_meta_fp(parsed.suite(), &mfps.functions);
    let top_level_fp = if unsafe_ast_shift {
        file_hash.clone()
    } else {
        mfps.top_level.to_hex().to_string()
    };
    ModuleFp {
        file_hash,
        top_level_fp,
        top_level_lines: mfps.top_level_lines,
        unsafe_ast_shift,
        symbols,
        class_qualnames,
        type_alias_qualnames,
        function_spans,
        direct_imports,
        module_init_fp: hazards.module_init_fp,
        uses_unmocked_nondeterminism,
        nondet,
        env_access,
        top_level_env_access,
        symbol_env_access,
        stateful_symbol_callees,
        has_dynamic_attr,
        attr_meta_fp,
    }
}

pub fn scan_repo_module_fps(root: &Path) -> (BTreeMap<String, ModuleFp>, BTreeMap<String, String>) {
    let profile = resolve_target_runtime_profile(root, None);
    scan_repo_module_fps_with_profile(root, profile)
}

pub fn scan_repo_module_fps_with_profile(
    root: &Path,
    profile: RuntimeProfile,
) -> (BTreeMap<String, ModuleFp>, BTreeMap<String, String>) {
    let source_roots = detect_project_source_roots(root);
    let root_filter = root.to_path_buf();
    let mut walker = WalkBuilder::new(root);
    walker
        .standard_filters(false)
        .hidden(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                if SKIP_DIRS.contains(&name.as_ref()) || name.starts_with(".venv") {
                    return false;
                }
                if name == "data"
                    && let Ok(rel_p) = entry.path().strip_prefix(&root_filter)
                {
                    let rel = rel_p.to_string_lossy().replace('\\', "/");
                    if rel == "tests/data" || rel.starts_with("tests/data/") {
                        return false;
                    }
                }
                return true;
            }
            true
        });
    let py_files: Vec<(PathBuf, String, bool, String, bool)> = walker
        .build()
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return None;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("py") {
                return None;
            }
            let rel_p = path.strip_prefix(root).ok()?;
            let rel = rel_p.to_string_lossy().replace('\\', "/");
            let is_conftest = entry.file_name() == "conftest.py";
            let (mod_name, is_package) = module_of_path(&rel, &source_roots).unwrap_or_else(|| {
                let no_ext = rel.strip_suffix(".py").unwrap_or(&rel);
                if let Some(pkg) = no_ext.strip_suffix("/__init__") {
                    (pkg.replace('/', "."), true)
                } else if no_ext == "__init__" {
                    (String::new(), true)
                } else {
                    (no_ext.replace('/', "."), false)
                }
            });
            Some((path.to_path_buf(), rel, is_conftest, mod_name, is_package))
        })
        .collect();
    let mut mod_to_rel: FxHashMap<String, String> = FxHashMap::default();
    let mut pkg_children: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for (_, rel, _, mod_name, _) in &py_files {
        if !mod_name.is_empty() {
            mod_to_rel
                .entry(mod_name.clone())
                .or_insert_with(|| rel.clone());
            if let Some((parent, _)) = mod_name.rsplit_once('.') {
                pkg_children
                    .entry(parent.to_string())
                    .or_default()
                    .push(rel.clone());
            }
        }
    }
    let import_idx = RepoImportIndex {
        mod_to_rel,
        pkg_children,
    };
    let results: Vec<(String, ModuleFp, bool)> = py_files
        .par_iter()
        .filter_map(|(path, rel, is_conftest, mod_name, is_package)| {
            let src = read_source(path).ok()?;
            let fp = fingerprint_module_source_with_identity(
                &src,
                profile,
                rel,
                ModuleIdentity {
                    name: mod_name,
                    is_package: *is_package,
                    root_is_package: false,
                },
                Some(&import_idx),
            );
            Some((rel.clone(), fp, *is_conftest))
        })
        .collect();
    let mut fps = BTreeMap::new();
    let mut conftests = BTreeMap::new();
    for (rel, fp, is_conftest) in results {
        if is_conftest {
            conftests.insert(rel.clone(), fp.file_hash.clone());
        }
        fps.insert(rel, fp);
    }
    (fps, conftests)
}

pub fn hash_config_files(root: &Path, explicit_cfg: Option<&Path>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for name in [
        "pyproject.toml",
        "pytest.ini",
        ".pytest.ini",
        "pytest.toml",
        ".pytest.toml",
        "tox.ini",
        "setup.cfg",
        ".coveragerc",
        "ruff.toml",
        ".ruff.toml",
    ] {
        let p = root.join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            out.insert(name.to_string(), blake3::hash(&bytes).to_hex().to_string());
        }
    }
    if let Some(cf) = explicit_cfg {
        let p = if cf.is_absolute() {
            cf.to_path_buf()
        } else {
            root.join(cf)
        };
        if let Ok(bytes) = std::fs::read(&p) {
            out.insert(
                p.to_string_lossy().replace('\\', "/"),
                blake3::hash(&bytes).to_hex().to_string(),
            );
        }
    }
    out
}

/// Return true for volatile shell or CI runner environment variables that should
/// not bust the replay scope key across invocations or shards.
pub fn is_volatile_replay_env_key(k: &str) -> bool {
    matches!(
        k,
        "_" | "SHLVL"
            | "PWD"
            | "OLDPWD"
            | "RYJIN_RPC_TOKEN"
            | "COVERAGE_FILE"
            | "PYTEST_CURRENT_TEST"
            | "TERM"
            | "COLORTERM"
            | "TERM_PROGRAM"
            | "TERM_PROGRAM_VERSION"
            | "COLUMNS"
            | "LINES"
            | "TMPDIR"
            | "TMP"
            | "TEMP"
            | "CI"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "HOSTNAME"
            | "HOST"
            | "SHELL"
            | "VIRTUAL_ENV"
            | "CONDA_PREFIX"
            | "UV_CACHE_DIR"
            | "XDG_RUNTIME_DIR"
            | "XDG_CACHE_HOME"
            | "SSH_AUTH_SOCK"
            | "SSH_CLIENT"
            | "SSH_CONNECTION"
            | "SSH_TTY"
            | "DISPLAY"
            | "RYJIN_TEST_PYTHON"
    ) || k.starts_with("GITHUB_")
        || k.starts_with("RUNNER_")
        || k.starts_with("ACTIONS_")
        || k.starts_with("CI_")
        || k.starts_with("ITERM_")
        || k.starts_with("VSCODE_")
}

/// Build a portable runtime identity string so caches remain reusable across
/// different checkout paths and CI runner hosts with identical Python/OS/arch.
pub fn portable_runtime_identity(resolved_py: &Path) -> String {
    let ver = resolve_known_target_python_version(Path::new("."), Some(resolved_py))
        .map(|v| format!("{}.{}", v.major, v.minor))
        .unwrap_or_else(|| {
            let prof = resolve_target_runtime_profile(Path::new("."), Some(resolved_py));
            format!(
                "{}.{}",
                prof.python_version.major, prof.python_version.minor
            )
        });
    format!(
        "py{ver}-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Check a recorded binary dependency against its original path or, when restored
/// on a different runner/checkout, against matching basenames found on `PATH`.
pub fn used_binary_fresh_portable(
    entry_path: &str,
    base: &str,
    size: u64,
    mtime_ns: i128,
    digest: &str,
    check_file: impl Fn(&Path, u64, i128, &str) -> bool,
) -> bool {
    let orig = Path::new(entry_path);
    if orig.exists() {
        return check_file(orig, size, mtime_ns, digest);
    }
    let Some(path_os) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut candidates = vec![base.to_string()];
    #[cfg(windows)]
    if !base.ends_with(".exe") {
        candidates.push(format!("{base}.exe"));
    }
    for dir in std::env::split_paths(&path_os) {
        for cand_name in &candidates {
            let cand = dir.join(cand_name);
            if cand.is_file()
                && std::fs::read(&cand)
                    .ok()
                    .is_some_and(|bytes| verify_data_digest(&bytes, digest))
            {
                return true;
            }
        }
    }
    false
}

pub fn conftest_semantically_equal(
    old_conftests: &BTreeMap<String, String>,
    new_conftests: &BTreeMap<String, String>,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
) -> bool {
    if old_conftests.len() != new_conftests.len() {
        return false;
    }
    for (rel, new_hash) in new_conftests {
        let Some(old_hash) = old_conftests.get(rel) else {
            return false;
        };
        if old_hash == new_hash {
            continue;
        }
        let (Some(old_fp), Some(new_fp)) = (old_fps.get(rel), new_fps.get(rel)) else {
            return false;
        };
        if old_fp.unsafe_ast_shift
            || new_fp.unsafe_ast_shift
            || old_fp.module_init_fp.is_empty()
            || new_fp.module_init_fp.is_empty()
            || old_fp.module_init_fp != new_fp.module_init_fp
            || old_fp.symbols.len() != new_fp.symbols.len()
        {
            return false;
        }
        for (qn, old_sym) in &old_fp.symbols {
            let Some(new_sym) = new_fp.symbols.get(qn) else {
                return false;
            };
            if old_sym.body_fp != new_sym.body_fp {
                return false;
            }
        }
    }
    true
}

/// Retain only `module_fps` entries referenced by conftests, collection state, capsules,
/// or their transitive first-party import closures.
#[allow(clippy::too_many_arguments)]
pub fn prune_unused_module_fps(
    fps: &BTreeMap<String, ModuleFp>,
    conftest_hashes: &BTreeMap<String, String>,
    collection_symbols: &BTreeSet<(String, String)>,
    collection_cov_lines: &BTreeMap<String, Vec<u32>>,
    collection_branch_arcs: &BTreeMap<String, Vec<[i64; 2]>>,
    module_data_reads: &BTreeMap<String, Vec<super::DataReadEntry>>,
    module_dir_reads: &BTreeMap<String, Vec<super::DirReadEntry>>,
    capsules: &BTreeMap<String, super::CapsuleRecord>,
) -> BTreeMap<String, ModuleFp> {
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = Vec::new();
    let mut mark = |m: &str| {
        if needed.insert(m.to_string()) {
            stack.push(m.to_string());
        }
    };
    for k in conftest_hashes.keys() {
        mark(k);
    }
    for (mrel, _) in collection_symbols {
        mark(mrel);
    }
    for k in collection_cov_lines.keys() {
        mark(k);
    }
    for k in collection_branch_arcs.keys() {
        mark(k);
    }
    for k in module_data_reads.keys() {
        mark(k);
    }
    for k in module_dir_reads.keys() {
        mark(k);
    }
    for cap in capsules.values() {
        mark(&cap.test_file);
        for m in &cap.touched_modules {
            mark(m);
        }
        for (m, _) in &cap.touched_symbols {
            mark(m);
        }
        for m in cap.cov_lines.keys() {
            mark(m);
        }
        for m in cap.branch_arcs.keys() {
            mark(m);
        }
    }
    while let Some(cur) = stack.pop() {
        if let Some(fp) = fps.get(&cur) {
            for dep in &fp.direct_imports {
                if needed.insert(dep.clone()) {
                    stack.push(dep.clone());
                }
            }
        }
    }
    fps.iter()
        .filter(|(k, _)| needed.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub type RemappedCovMaps = (BTreeMap<String, Vec<u32>>, BTreeMap<String, Vec<[i64; 2]>>);

/// Remap line and branch coverage maps across semantic-preserving edits.
pub fn remap_cov_maps(
    cov_lines: &BTreeMap<String, Vec<u32>>,
    branch_arcs: &BTreeMap<String, Vec<[i64; 2]>>,
    data_reads: &[super::DataReadEntry],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    run_cov_branch: bool,
) -> Option<RemappedCovMaps> {
    let mut new_cov: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut cache: FxHashMap<String, Option<ModuleLineRemap>> = FxHashMap::default();
    for (mrel, lines) in cov_lines {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            if data_reads.iter().any(|d| d.rel_path == *mrel) {
                new_cov.insert(mrel.clone(), lines.clone());
                continue;
            }
            return None;
        };
        if old_m.file_hash == new_m.file_hash {
            new_cov.insert(mrel.clone(), lines.clone());
            continue;
        }
        if old_m.top_level_fp != new_m.top_level_fp {
            return None;
        }
        let rmap = cache
            .entry(mrel.clone())
            .or_insert_with(|| build_line_remap(old_m, new_m))
            .as_ref()?;
        let mut out = BTreeSet::new();
        for &ol in lines {
            out.insert(rmap.map_line(ol)?);
        }
        new_cov.insert(mrel.clone(), out.into_iter().collect());
    }

    let mut new_arcs: BTreeMap<String, Vec<[i64; 2]>> = BTreeMap::new();
    if run_cov_branch {
        for (mrel, arcs) in branch_arcs {
            let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
                if data_reads.iter().any(|d| d.rel_path == *mrel) {
                    new_arcs.insert(mrel.clone(), arcs.clone());
                    continue;
                }
                return None;
            };
            if old_m.file_hash == new_m.file_hash {
                new_arcs.insert(mrel.clone(), arcs.clone());
                continue;
            }
            let rmap = cache
                .entry(mrel.clone())
                .or_insert_with(|| build_line_remap(old_m, new_m))
                .as_ref()?;
            let mut out = BTreeSet::new();
            for &[a, b] in arcs {
                let is_module_exit = b == -1
                    && a > 0
                    && old_m.top_level_lines.binary_search(&(a as u32)).is_ok()
                    && !old_m
                        .symbols
                        .values()
                        .any(|s| s.first_lineno == 1 && (a as u32) <= s.end_lineno);
                let nb = if is_module_exit {
                    -1
                } else {
                    rmap.map_arc_endpoint(b)?
                };
                out.insert([rmap.map_arc_endpoint(a)?, nb]);
            }
            new_arcs.insert(mrel.clone(), out.into_iter().collect());
        }
    }
    Some((new_cov, new_arcs))
}

pub fn build_line_remap(old: &ModuleFp, new: &ModuleFp) -> Option<ModuleLineRemap> {
    if old.file_hash == new.file_hash || old.unsafe_ast_shift || new.unsafe_ast_shift {
        return None;
    }
    if old.top_level_lines.len() != new.top_level_lines.len() {
        return None;
    }
    let mut line_map = FxHashMap::default();
    let mut first_map = FxHashMap::default();
    let mut uniform_spans = Vec::new();
    let mut changed_old_lines = FxHashSet::default();
    for (&ol, &nl) in old.top_level_lines.iter().zip(new.top_level_lines.iter()) {
        line_map.insert(ol, nl);
    }
    if !old.function_spans.is_empty() || !new.function_spans.is_empty() {
        let mut old_counts: FxHashMap<(&str, bool), u32> = FxHashMap::default();
        let mut new_counts: FxHashMap<(&str, bool), u32> = FxHashMap::default();
        let mut new_by_key: FxHashMap<(&str, bool, u32), &FunctionSpanFp> = FxHashMap::default();
        for sp in &old.function_spans {
            *old_counts
                .entry((sp.qualname.as_str(), sp.is_overload))
                .or_insert(0) += 1;
        }
        for sp in &new.function_spans {
            *new_counts
                .entry((sp.qualname.as_str(), sp.is_overload))
                .or_insert(0) += 1;
            new_by_key.insert((sp.qualname.as_str(), sp.is_overload, sp.ordinal), sp);
        }
        for osym in &old.function_spans {
            let group_key = (osym.qualname.as_str(), osym.is_overload);
            if old_counts.get(&group_key) != new_counts.get(&group_key) {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            }
            let Some(nsym) =
                new_by_key.get(&(osym.qualname.as_str(), osym.is_overload, osym.ordinal))
            else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            };
            if !osym.is_overload {
                first_map.insert(osym.first_lineno, nsym.first_lineno);
            }
            if osym.body_fp == nsym.body_fp
                && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
            {
                let mut uniform_delta: Option<i64> = None;
                let mut is_uniform = !osym.is_overload && !osym.live_stmt_lines.is_empty();
                for (&ol, &nl) in osym.live_stmt_lines.iter().zip(nsym.live_stmt_lines.iter()) {
                    line_map.insert(ol, nl);
                    let d = nl as i64 - ol as i64;
                    if let Some(prev) = uniform_delta {
                        if prev != d {
                            is_uniform = false;
                        }
                    } else {
                        uniform_delta = Some(d);
                    }
                }
                if is_uniform
                    && let Some(delta) = uniform_delta
                    && (nsym.first_lineno as i64 - osym.first_lineno as i64) == delta
                    && (nsym.end_lineno as i64 - osym.end_lineno as i64) == delta
                {
                    uniform_spans.push((osym.first_lineno, osym.end_lineno, delta));
                }
            } else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            }
        }
    } else {
        for (qn, osym) in &old.symbols {
            let Some(nsym) = new.symbols.get(qn) else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            };
            let is_overload_stub = qn.contains("@overload#");
            if !is_overload_stub {
                first_map.insert(osym.first_lineno, nsym.first_lineno);
            }
            if osym.body_fp == nsym.body_fp
                && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
            {
                let mut uniform_delta: Option<i64> = None;
                let mut is_uniform = !is_overload_stub && !osym.live_stmt_lines.is_empty();
                for (&ol, &nl) in osym.live_stmt_lines.iter().zip(nsym.live_stmt_lines.iter()) {
                    line_map.insert(ol, nl);
                    let d = nl as i64 - ol as i64;
                    if let Some(prev) = uniform_delta {
                        if prev != d {
                            is_uniform = false;
                        }
                    } else {
                        uniform_delta = Some(d);
                    }
                }
                if is_uniform
                    && let Some(delta) = uniform_delta
                    && (nsym.first_lineno as i64 - osym.first_lineno as i64) == delta
                    && (nsym.end_lineno as i64 - osym.end_lineno as i64) == delta
                {
                    uniform_spans.push((osym.first_lineno, osym.end_lineno, delta));
                }
            } else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            }
        }
    }
    Some(ModuleLineRemap {
        line_map,
        first_map,
        uniform_spans,
        changed_old_lines,
    })
}

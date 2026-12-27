//! Fail-Closed reverse dependency graph construction, pure-barrel (`__init__.py`)
//! re-export forwarding, `conftest.py` fixture-level invalidation, and baseline tracking.

use super::affected_hints::{CachedLoadKind, patch_target_keys, resolve_import_hint_targets};
use super::{ModuleNode, RawImport};
use crate::semantic_hazards::{FileFixtureUsage, extract_fixture_def_meta};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{LineIndex, ParsedModule, Ranged};
use heki_semantic::{SemanticModel, resolve_relative_module};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DepBaselineEntry {
    pub module_init_fp: String,
    pub all_is_open: bool,
    pub conftest_fixture_fps: BTreeMap<String, String>,
    pub conftest_autouse_fps: BTreeMap<String, String>,
    pub has_pytest_hooks: bool,
    pub pytest_plugins: BTreeSet<String>,
    pub has_dynamic_pytest_plugins: bool,
}

impl DepBaselineEntry {
    pub(crate) fn from_node(node: &ModuleNode) -> Self {
        Self {
            module_init_fp: node.module_init_fp.clone(),
            all_is_open: node.all_is_open,
            conftest_fixture_fps: node.conftest_fixture_fps.clone(),
            conftest_autouse_fps: node.conftest_autouse_fps.clone(),
            has_pytest_hooks: node.fixture_usage.has_pytest_hooks,
            pytest_plugins: node.fixture_usage.pytest_plugins.clone(),
            has_dynamic_pytest_plugins: node.fixture_usage.has_dynamic_pytest_plugins,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct DepBaselineStore {
    pub entries: BTreeMap<String, DepBaselineEntry>,
}

pub(crate) fn load_dep_baseline(root: &Path) -> DepBaselineStore {
    let path = root.join(".ryjin_cache").join("dep_baseline_v1.json");
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save_dep_baseline(root: &Path, store: &DepBaselineStore) {
    let _ = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = root.join(".ryjin_cache").join("dep_baseline_v1.json");
    if let Ok(encoded) = serde_json::to_vec(store) {
        let _ = std::fs::write(path, encoded);
    }
}

/// Build the per-file previous-state baseline map for this run, and update
/// `baseline_store` so repeated calls after an edit keep comparing against the
/// pre-edit snapshot while newly modified files record their immediately prior cached node.
pub(crate) fn compute_prev_baselines(
    nodes: &[ModuleNode],
    cached_map: &FxHashMap<String, ModuleNode>,
    baseline_store: &mut DepBaselineStore,
) -> (FxHashMap<String, DepBaselineEntry>, bool) {
    let mut prev_map: FxHashMap<String, DepBaselineEntry> = FxHashMap::default();
    let mut dirty = false;

    for node in nodes {
        if let Some(old_node) = cached_map.get(&node.rel_path) {
            let content_changed = !old_node.content_hash.is_empty()
                && !node.content_hash.is_empty()
                && old_node.content_hash != node.content_hash;
            if content_changed {
                if let Some(stored) = baseline_store.entries.get(&node.rel_path) {
                    prev_map.insert(node.rel_path.clone(), stored.clone());
                } else {
                    let prev_entry = DepBaselineEntry::from_node(old_node);
                    baseline_store
                        .entries
                        .insert(node.rel_path.clone(), prev_entry.clone());
                    prev_map.insert(node.rel_path.clone(), prev_entry);
                    dirty = true;
                }
            } else if let Some(stored) = baseline_store.entries.get(&node.rel_path) {
                prev_map.insert(node.rel_path.clone(), stored.clone());
            } else {
                let entry = DepBaselineEntry::from_node(old_node);
                baseline_store
                    .entries
                    .insert(node.rel_path.clone(), entry.clone());
                prev_map.insert(node.rel_path.clone(), entry);
                dirty = true;
            }
        } else {
            if let Some(stored) = baseline_store.entries.get(&node.rel_path) {
                prev_map.insert(node.rel_path.clone(), stored.clone());
            } else {
                baseline_store
                    .entries
                    .insert(node.rel_path.clone(), DepBaselineEntry::from_node(node));
                dirty = true;
            }
        }
    }

    (prev_map, dirty)
}

/// Compute a `conftest.py` module initialization fingerprint that stubs ONLY
/// the bodies of top-level non-`autouse` `@pytest.fixture` functions (with a single
/// fixture decorator). Any edit to imports, decorators, fixture signatures, `autouse`
/// fixtures, `pytest_*` hooks, helper functions, top-level code, or comments outside
/// non-autouse fixture bodies alters this fingerprint and forces full-subtree fallback.
pub(crate) fn compute_conftest_module_init_fp(
    parsed: &ParsedModule,
    src: &str,
    line_idx: &LineIndex,
) -> String {
    let mut stub_ranges: Vec<(usize, usize)> = Vec::new();
    for stmt in parsed.suite() {
        if let Stmt::FunctionDef(f) = stmt
            && f.decorator_list.len() == 1
            && let Some(meta) = extract_fixture_def_meta(f, line_idx)
            && !meta.autouse
            && let (Some(first), Some(last)) = (f.body.first(), f.body.last())
        {
            let s = first.range().start().to_usize();
            let e = last.range().end().to_usize();
            if s < e && e <= src.len() {
                stub_ranges.push((s, e));
            }
        }
    }
    if stub_ranges.is_empty() {
        return blake3::hash(src.as_bytes()).to_hex().to_string();
    }
    stub_ranges.sort_by_key(|(s, _)| *s);
    let mut skeleton = String::with_capacity(src.len());
    let mut cursor = 0usize;
    for (s, e) in stub_ranges {
        if s >= cursor && e <= src.len() {
            skeleton.push_str(&src[cursor..s]);
            skeleton.push_str("pass");
            cursor = e;
        }
    }
    skeleton.push_str(&src[cursor..]);
    blake3::hash(skeleton.as_bytes()).to_hex().to_string()
}

pub(crate) fn build_conftest_autouse_fps(
    usage: &FileFixtureUsage,
    all_fps: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for fdef in &usage.fixture_defs {
        if fdef.autouse
            && let Some(fp) = all_fps.get(&fdef.name)
        {
            out.insert(fdef.name.clone(), fp.clone());
        }
    }
    out
}

fn collect_target_names(expr: &Expr, out: &mut FxHashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        Expr::Tuple(t) => t.elts.iter().for_each(|e| collect_target_names(e, out)),
        Expr::List(l) => l.elts.iter().for_each(|e| collect_target_names(e, out)),
        Expr::Starred(s) => collect_target_names(&s.value, out),
        _ => {}
    }
}

/// Extract pure top-level re-exports (`symbol -> defining_module`) for an `__init__.py`
/// package module, excluding any symbol that is locally defined, assigned, rebound,
/// deleted, or imported ambiguously from multiple sources.
pub(crate) fn extract_package_reexports(
    parsed: &ParsedModule,
    sem: &SemanticModel,
    module_name: &str,
) -> BTreeMap<String, String> {
    if module_name.is_empty() {
        return BTreeMap::new();
    }
    let mut locally_bound: FxHashSet<String> = FxHashSet::default();
    for stmt in parsed.suite() {
        let start = stmt.range().start().to_u32();
        if sem.in_type_checking(start) || sem.in_main_guard(start) {
            continue;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                locally_bound.insert(f.name.to_string());
            }
            Stmt::ClassDef(c) => {
                locally_bound.insert(c.name.to_string());
            }
            Stmt::Assign(a) => {
                for t in &a.targets {
                    collect_target_names(t, &mut locally_bound);
                }
            }
            Stmt::AnnAssign(a) => {
                collect_target_names(&a.target, &mut locally_bound);
            }
            Stmt::AugAssign(a) => {
                collect_target_names(&a.target, &mut locally_bound);
            }
            Stmt::Delete(d) => {
                for t in &d.targets {
                    collect_target_names(t, &mut locally_bound);
                }
            }
            Stmt::TypeAlias(ta) => {
                collect_target_names(&ta.name, &mut locally_bound);
            }
            _ => {}
        }
    }

    let mut reexports: BTreeMap<String, String> = BTreeMap::new();
    let mut ambiguous: FxHashSet<String> = FxHashSet::default();

    for imp in &sem.imports {
        if imp.scope.0 != 0 || imp.in_type_checking || sem.in_main_guard(imp.span.start) {
            continue;
        }
        if !imp.is_from || imp.imported_name.is_empty() || imp.imported_name == "*" {
            continue;
        }
        let base_mod = if imp.level > 0 {
            resolve_relative_module(module_name, true, imp.level, imp.module.as_deref(), false)
        } else {
            imp.module.clone()
        };
        let Some(base) = base_mod.filter(|b| !b.is_empty()) else {
            continue;
        };
        let defining_target = if base == module_name {
            format!("{base}.{}", imp.imported_name)
        } else if imp.imported_name != imp.bound_name {
            format!("{base}:{}", imp.imported_name)
        } else {
            base
        };
        let sym = &imp.bound_name;
        if locally_bound.contains(sym) || ambiguous.contains(sym) {
            continue;
        }
        if let Some(existing) = reexports.get(sym) {
            if existing != &defining_target {
                reexports.remove(sym);
                ambiguous.insert(sym.clone());
            }
        } else {
            reexports.insert(sym.clone(), defining_target);
        }
    }

    reexports
}

#[derive(Debug, Default)]
pub(crate) struct PatchedTargets {
    whole_packages: FxHashSet<String>,
    pkg_syms: FxHashSet<(String, String)>,
}

impl PatchedTargets {
    fn from_nodes(nodes: &[ModuleNode]) -> Self {
        let mut out = Self::default();
        for node in nodes {
            for hint in &node.load_hints {
                if hint.kind != CachedLoadKind::PatchTarget {
                    continue;
                }
                let (whole, pairs) = patch_target_keys(&hint.text);
                if let Some(pkg) = whole {
                    out.whole_packages.insert(pkg);
                }
                for pair in pairs {
                    out.pkg_syms.insert(pair);
                }
            }
        }
        out
    }

    fn is_patched(&self, pkg: &str, sym: &str) -> bool {
        self.whole_packages.contains(pkg)
            || self.pkg_syms.contains(&(pkg.to_string(), sym.to_string()))
    }
}

fn pkg_barrel_is_pure(
    pkg_idx: usize,
    nodes: &[ModuleNode],
    changed_indices: &FxHashSet<usize>,
    prev_baselines: &FxHashMap<String, DepBaselineEntry>,
    pkg_direct_imports: &[Vec<usize>],
) -> bool {
    let pkg = &nodes[pkg_idx];
    if !pkg.is_package || pkg.module_name.is_empty() {
        return false;
    }
    // Condition 1: `pkg/__init__.py` has `!all_is_open`, no import side effects,
    // is not directly changed, and its `module_init_fp` matches the prior baseline.
    if pkg.all_is_open || pkg.has_import_side_effects || changed_indices.contains(&pkg_idx) {
        return false;
    }
    let Some(prev_pkg) = prev_baselines.get(&pkg.rel_path) else {
        return false;
    };
    if prev_pkg.all_is_open
        || prev_pkg.module_init_fp.is_empty()
        || prev_pkg.module_init_fp != pkg.module_init_fp
    {
        return false;
    }

    // Condition 2: every changed sibling under `pkg.*` (or directly imported by `pkg/__init__.py`)
    // has unchanged `module_init_fp` relative to prior baseline AND `!has_import_side_effects`.
    let pkg_prefix = format!("{}.", pkg.module_name);
    for &cidx in changed_indices {
        let changed = &nodes[cidx];
        let is_sibling = changed.module_name.starts_with(&pkg_prefix)
            || pkg_direct_imports[pkg_idx].contains(&cidx);
        if !is_sibling {
            continue;
        }
        if changed.has_import_side_effects {
            return false;
        }
        let Some(prev_changed) = prev_baselines.get(&changed.rel_path) else {
            return false;
        };
        if prev_changed.module_init_fp.is_empty()
            || prev_changed.module_init_fp != changed.module_init_fp
        {
            return false;
        }
    }

    true
}

fn resolve_coarse_import_targets(
    importer: &ModuleNode,
    imp: &RawImport,
    mod_to_idx: &FxHashMap<String, usize>,
) -> Vec<usize> {
    let mut targets = Vec::new();
    let base_mod = if imp.level > 0 {
        resolve_relative_module(
            &importer.module_name,
            importer.is_package,
            imp.level,
            imp.module.as_deref(),
            false,
        )
    } else {
        imp.module.clone()
    };

    if imp.is_from {
        if let Some(base) = base_mod {
            let mut prefix = String::new();
            for part in base.split('.').filter(|s| !s.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(&idx) = mod_to_idx.get(&prefix) {
                    targets.push(idx);
                }
            }
            if !imp.imported_name.is_empty() && imp.imported_name != "*" {
                let candidate = if base.is_empty() {
                    imp.imported_name.clone()
                } else {
                    format!("{base}.{}", imp.imported_name)
                };
                if let Some(&sub_idx) = mod_to_idx.get(&candidate) {
                    targets.push(sub_idx);
                }
            }
        }
    } else {
        let full = base_mod.unwrap_or_else(|| imp.imported_name.clone());
        let mut prefix = String::new();
        for part in full.split('.').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(&idx) = mod_to_idx.get(&prefix) {
                targets.push(idx);
            }
        }
    }
    targets
}

fn try_forward_pure_barrel(
    base: &str,
    sym: &str,
    nodes: &[ModuleNode],
    mod_to_idx: &FxHashMap<String, usize>,
    pure_barrels: &[bool],
    patched: &PatchedTargets,
) -> Option<usize> {
    let mut cur_pkg = base.to_string();
    let mut cur_sym = sym.to_string();
    let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
    loop {
        if !seen.insert((cur_pkg.clone(), cur_sym.clone())) {
            return None;
        }
        let &pkg_idx = mod_to_idx.get(&cur_pkg)?;
        if !pure_barrels[pkg_idx] {
            return None;
        }
        // Condition 3: no PatchTarget anywhere in the repo references `pkg.X` or `pkg`.
        if patched.is_patched(&cur_pkg, &cur_sym) {
            return None;
        }
        let pkg_node = &nodes[pkg_idx];
        let (next_mod, next_sym) = if let Some(defining) = pkg_node.reexports.get(&cur_sym) {
            if let Some((m, orig)) = defining.split_once(':') {
                (m.to_string(), orig.to_string())
            } else {
                (defining.clone(), cur_sym.clone())
            }
        } else {
            let sub_cand = format!("{cur_pkg}.{cur_sym}");
            if mod_to_idx.contains_key(&sub_cand) {
                (sub_cand, cur_sym.clone())
            } else {
                return None;
            }
        };
        let &next_idx = mod_to_idx.get(&next_mod)?;
        if nodes[next_idx].is_package
            && pure_barrels[next_idx]
            && (nodes[next_idx].reexports.contains_key(&next_sym)
                || mod_to_idx.contains_key(&format!("{next_mod}.{next_sym}")))
        {
            cur_pkg = next_mod;
            cur_sym = next_sym;
            continue;
        }
        return Some(next_idx);
    }
}

pub(crate) fn build_reverse_deps(
    nodes: &[ModuleNode],
    mod_to_idx: &FxHashMap<String, usize>,
    changed_indices: &FxHashSet<usize>,
    prev_baselines: &FxHashMap<String, DepBaselineEntry>,
) -> Vec<Vec<usize>> {
    let patched = PatchedTargets::from_nodes(nodes);

    // Precompute each package's direct import targets for Condition 2 sibling checks.
    let mut pkg_direct_imports: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        if !node.is_package {
            continue;
        }
        for imp in &node.runtime_imports {
            if imp.prunable_tc {
                continue;
            }
            for t in resolve_coarse_import_targets(node, imp, mod_to_idx) {
                if t != idx && !pkg_direct_imports[idx].contains(&t) {
                    pkg_direct_imports[idx].push(t);
                }
            }
        }
    }

    let pure_barrels: Vec<bool> = (0..nodes.len())
        .map(|idx| {
            pkg_barrel_is_pure(
                idx,
                nodes,
                changed_indices,
                prev_baselines,
                &pkg_direct_imports,
            )
        })
        .collect();

    let mut reverse_deps: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        for imp in &node.runtime_imports {
            if imp.prunable_tc {
                continue;
            }
            let targets = resolve_import_targets_with_barrel(
                node,
                imp,
                nodes,
                mod_to_idx,
                &pure_barrels,
                &patched,
            );
            for target_idx in targets {
                if target_idx != idx {
                    reverse_deps[target_idx].push(idx);
                }
            }
        }
        for hint in &node.load_hints {
            for target_idx in
                resolve_import_hint_targets(&node.module_name, node.is_package, hint, mod_to_idx)
            {
                if target_idx != idx {
                    reverse_deps[target_idx].push(idx);
                }
            }
        }
        // Connect literal `pytest_plugins = [...]` declarations to plugin module nodes.
        for plugin_mod in &node.fixture_usage.pytest_plugins {
            let mut prefix = String::new();
            for part in plugin_mod.split('.').filter(|s| !s.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(&target_idx) = mod_to_idx.get(&prefix)
                    && target_idx != idx
                {
                    reverse_deps[target_idx].push(idx);
                }
            }
        }
    }

    reverse_deps
}

fn resolve_import_targets_with_barrel(
    importer: &ModuleNode,
    imp: &RawImport,
    nodes: &[ModuleNode],
    mod_to_idx: &FxHashMap<String, usize>,
    pure_barrels: &[bool],
    patched: &PatchedTargets,
) -> Vec<usize> {
    if imp.is_from && !imp.imported_name.is_empty() && imp.imported_name != "*" {
        let base_mod = if imp.level > 0 {
            resolve_relative_module(
                &importer.module_name,
                importer.is_package,
                imp.level,
                imp.module.as_deref(),
                false,
            )
        } else {
            imp.module.clone()
        };
        if let Some(base) = base_mod.filter(|b| !b.is_empty())
            && let Some(forwarded_idx) = try_forward_pure_barrel(
                &base,
                &imp.imported_name,
                nodes,
                mod_to_idx,
                pure_barrels,
                patched,
            )
        {
            let mut targets = vec![forwarded_idx];
            // Keep any impure ancestor package along `base` (skipping pure barrels).
            let mut prefix = String::new();
            for part in base.split('.').filter(|s| !s.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(&pidx) = mod_to_idx.get(&prefix)
                    && !pure_barrels[pidx]
                    && !targets.contains(&pidx)
                {
                    targets.push(pidx);
                }
            }
            return targets;
        }
    }
    resolve_coarse_import_targets(importer, imp, mod_to_idx)
}

fn is_under_conftest_dir(cdir: &str, rel_path: &str) -> bool {
    cdir.is_empty() || rel_path.starts_with(&format!("{cdir}/"))
}

/// Narrow a directly changed `conftest.py` to subtree test files transitively
/// requesting changed non-`autouse` fixture(s). Returns `None` when any soundness
/// condition fails, signaling full `conftest_dir` subtree invalidation.
fn narrow_conftest_targets(
    conftest_idx: usize,
    cdir: &str,
    nodes: &[ModuleNode],
    prev_baselines: &FxHashMap<String, DepBaselineEntry>,
) -> Option<Vec<usize>> {
    let curr = &nodes[conftest_idx];
    let prev = prev_baselines.get(&curr.rel_path)?;

    // Condition 1: `conftest.module_init_fp` is unchanged relative to prior cached entry.
    if curr.module_init_fp.is_empty()
        || prev.module_init_fp.is_empty()
        || curr.module_init_fp != prev.module_init_fp
    {
        return None;
    }

    // Condition 2: `pytest_plugins`, `!has_dynamic_pytest_plugins`, no `pytest_*` hooks,
    // `!all_is_open`, and ALL `autouse=True` fixtures are unchanged.
    if curr.all_is_open
        || prev.all_is_open
        || curr.fixture_usage.has_dynamic_pytest_plugins
        || prev.has_dynamic_pytest_plugins
        || curr.fixture_usage.pytest_plugins != prev.pytest_plugins
        || curr.fixture_usage.has_pytest_hooks
        || prev.has_pytest_hooks
        || curr.conftest_autouse_fps != prev.conftest_autouse_fps
    {
        return None;
    }

    // Condition 3: no file in the `conftest_dir` subtree uses non-literal
    // `request.getfixturevalue(var)`, dynamic `pytest_plugins`, or dynamic `@pytest.fixture`.
    let subtree_indices: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| is_under_conftest_dir(cdir, &n.rel_path))
        .map(|(i, _)| i)
        .collect();
    for &sidx in &subtree_indices {
        let u = &nodes[sidx].fixture_usage;
        if u.has_dynamic_getfixturevalue
            || u.has_dynamic_pytest_plugins
            || u.has_dynamic_fixture_def
        {
            return None;
        }
    }
    // Condition 4: if this conftest imports any module outside its subtree that defines
    // fixtures, fall back to full subtree invalidation so external fixture chains are not missed.
    let mod_to_idx_local: FxHashMap<String, usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.module_name.is_empty())
        .map(|(i, n)| (n.module_name.clone(), i))
        .collect();
    for imp in &curr.runtime_imports {
        if imp.prunable_tc {
            continue;
        }
        for tidx in resolve_coarse_import_targets(curr, imp, &mod_to_idx_local) {
            if !is_under_conftest_dir(cdir, &nodes[tidx].rel_path)
                && (!nodes[tidx].fixture_usage.fixture_defs.is_empty()
                    || nodes[tidx].fixture_usage.has_dynamic_fixture_def)
            {
                return None;
            }
        }
    }

    // Identify changed non-autouse fixture names.
    let mut changed_fixtures: BTreeSet<String> = BTreeSet::new();
    for (k, v) in &curr.conftest_fixture_fps {
        if prev.conftest_fixture_fps.get(k) != Some(v) {
            changed_fixtures.insert(k.clone());
        }
    }
    for k in prev.conftest_fixture_fps.keys() {
        if !curr.conftest_fixture_fps.contains_key(k) {
            changed_fixtures.insert(k.clone());
        }
    }
    if changed_fixtures.is_empty() {
        return None;
    }

    // Transitively resolve fixture-depends-on-fixture chains across the subtree
    // and applicable ancestor conftests (an ancestor autouse fixture may depend
    // on a fixture overridden in this child conftest).
    let ancestor_conftest_indices: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(i, n)| {
            *i != conftest_idx
                && n.is_conftest
                && !is_under_conftest_dir(cdir, &n.rel_path)
                && n.conftest_dir
                    .as_deref()
                    .is_some_and(|adir| is_under_conftest_dir(adir, &curr.rel_path))
        })
        .map(|(i, _)| i)
        .collect();
    let mut affected_fixtures = changed_fixtures;
    let mut forced_autouse_nodes: FxHashSet<usize> = FxHashSet::default();
    loop {
        let before_len = affected_fixtures.len();
        for &sidx in subtree_indices.iter().chain(&ancestor_conftest_indices) {
            let other = &nodes[sidx];
            for fdef in &other.fixture_usage.fixture_defs {
                if fdef
                    .requested_fixtures
                    .iter()
                    .any(|req| affected_fixtures.contains(req))
                {
                    if fdef.autouse && ancestor_conftest_indices.contains(&sidx) {
                        return None;
                    }
                    affected_fixtures.insert(fdef.name.clone());
                    if fdef.autouse {
                        forced_autouse_nodes.insert(sidx);
                    }
                }
            }
        }
        if affected_fixtures.len() == before_len {
            break;
        }
    }

    let mut targets: Vec<usize> = Vec::new();
    let mut target_set: FxHashSet<usize> = FxHashSet::default();

    // If an `autouse=True` fixture transitively depends on a changed fixture,
    // invalidate that autouse fixture's entire scope.
    for aidx in forced_autouse_nodes {
        let anode = &nodes[aidx];
        if anode.is_conftest
            && let Some(ref adir) = anode.conftest_dir
        {
            for &sidx in &subtree_indices {
                if is_under_conftest_dir(adir, &nodes[sidx].rel_path) && target_set.insert(sidx) {
                    targets.push(sidx);
                }
            }
        } else if target_set.insert(aidx) {
            targets.push(aidx);
        }
    }

    for &sidx in &subtree_indices {
        if sidx == conftest_idx {
            continue;
        }
        let other = &nodes[sidx];
        if other.is_test_file
            && other
                .fixture_usage
                .requested_fixtures
                .iter()
                .any(|req| affected_fixtures.contains(req))
            && target_set.insert(sidx)
        {
            targets.push(sidx);
        }
    }

    Some(targets)
}

pub(crate) fn expand_affected_bfs(
    nodes: &[ModuleNode],
    reverse_deps: &[Vec<usize>],
    initial_visited: FxHashSet<usize>,
    initial_queue: VecDeque<usize>,
    directly_changed_indices: &FxHashSet<usize>,
    prev_baselines: &FxHashMap<String, DepBaselineEntry>,
) -> FxHashSet<usize> {
    let mut visited = initial_visited;
    let mut queue = initial_queue;
    let mut reached_via_dep: FxHashSet<usize> = FxHashSet::default();
    let mut full_conftest_expanded: FxHashSet<usize> = FxHashSet::default();

    // If any module changed, conservatively include any test file or conftest with
    // dynamic `pytest_plugins` since static edges cannot bound its loaded plugins.
    if !visited.is_empty() {
        for (idx, node) in nodes.iter().enumerate() {
            if (node.is_conftest || node.is_test_file)
                && node.fixture_usage.has_dynamic_pytest_plugins
            {
                reached_via_dep.insert(idx);
                if visited.insert(idx) {
                    queue.push_back(idx);
                }
            }
        }
    }

    while let Some(curr) = queue.pop_front() {
        for &importer in &reverse_deps[curr] {
            let newly_dep = reached_via_dep.insert(importer);
            if visited.insert(importer) {
                queue.push_back(importer);
            } else if newly_dep
                && nodes[importer].is_conftest
                && !full_conftest_expanded.contains(&importer)
            {
                // A conftest previously narrowed as directly-changed was also reached
                // via a changed dependency: re-enqueue to force full subtree invalidation.
                queue.push_back(importer);
            }
        }

        if nodes[curr].is_conftest
            && let Some(ref cdir) = nodes[curr].conftest_dir
        {
            let can_try_narrow = directly_changed_indices.contains(&curr)
                && !reached_via_dep.contains(&curr)
                && !full_conftest_expanded.contains(&curr);
            if can_try_narrow
                && let Some(narrowed) = narrow_conftest_targets(curr, cdir, nodes, prev_baselines)
            {
                for target_idx in narrowed {
                    if visited.insert(target_idx) {
                        queue.push_back(target_idx);
                    }
                }
                continue;
            }
            if full_conftest_expanded.insert(curr) {
                for (other_idx, other) in nodes.iter().enumerate() {
                    if is_under_conftest_dir(cdir, &other.rel_path) {
                        reached_via_dep.insert(other_idx);
                        if visited.insert(other_idx) {
                            queue.push_back(other_idx);
                        }
                    }
                }
            }
        }
    }

    visited
}

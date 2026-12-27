//! Two-stage semantic AST fingerprinting and statement-bijection line/arc remapping
//! for `--replay-cache`, built on `heki_semantic::module_fingerprints`.

use crate::semantic_hazards::{
    ModuleHazardFlags, NON_DETERMINISTIC_CALLS, analyze_module_hazards,
    resolve_target_runtime_profile,
};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{LineIndex, parse_module, read_source};
use heki_env::project_layout::{detect_project_source_roots, module_of_path};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{ModuleIdentity, SemanticModel, analyze_module, module_fingerprints};
use ignore::WalkBuilder;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[path = "replay_env.rs"]
mod replay_env;
use replay_env::collect_env_access;
pub use replay_env::{
    EnvAccess, capture_volatile_replay_env, is_collection_sensitive, normalize_rel_path,
    validate_and_collect_test_parts, volatile_env_fresh,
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
pub struct ModuleFp {
    pub file_hash: String,
    pub top_level_fp: String,
    pub top_level_lines: Vec<u32>,
    pub unsafe_ast_shift: bool,
    pub symbols: BTreeMap<String, SymbolFp>,
    #[serde(default)]
    pub module_init_fp: String,
    #[serde(default)]
    pub uses_unmocked_nondeterminism: bool,
    #[serde(default)]
    pub env_access: EnvAccess,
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
            let &new_first = self.first_map.get(&old_first)?;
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
        ModuleIdentity {
            name: "",
            is_package: false,
            root_is_package: false,
        },
    )
}

fn fingerprint_module_source_with_identity(
    src: &str,
    profile: RuntimeProfile,
    identity: ModuleIdentity<'_>,
) -> ModuleFp {
    let file_hash = blake3::hash(src.as_bytes()).to_hex().to_string();
    let Ok(parsed) = parse_module(src) else {
        return ModuleFp {
            file_hash: file_hash.clone(),
            top_level_fp: file_hash.clone(),
            top_level_lines: Vec::new(),
            unsafe_ast_shift: true,
            symbols: BTreeMap::new(),
            module_init_fp: file_hash,
            uses_unmocked_nondeterminism: false,
            env_access: EnvAccess::All,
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
    let env_access = collect_env_access(parsed.suite(), introspects);
    let uses_unmocked_nondeterminism = hazards
        .flags
        .contains(ModuleHazardFlags::USES_NON_DETERMINISTIC_CALLS)
        && has_unmocked_nondeterminism_in_scopes(parsed.suite(), &model);

    let mfps = module_fingerprints(&parsed, src, &model, identity, profile);
    let mut non_ov_counts: FxHashMap<&str, u32> = FxHashMap::default();
    for fp in &mfps.functions {
        if !fp.is_overload {
            *non_ov_counts.entry(fp.qualname.as_str()).or_insert(0) += 1;
        }
    }
    let dup_non_overload = non_ov_counts.values().any(|&c| c > 1);
    let unsafe_ast_shift = introspects || dup_non_overload;

    let mut overload_ordinals: FxHashMap<&str, u32> = FxHashMap::default();
    let mut non_ov_ordinals: FxHashMap<&str, u32> = FxHashMap::default();
    let mut symbols = BTreeMap::new();
    for fp in &mfps.functions {
        let key = if fp.is_overload {
            let ord = overload_ordinals.entry(fp.qualname.as_str()).or_insert(0);
            let cur = *ord;
            *ord += 1;
            format!("{}@overload#{cur}", fp.qualname)
        } else if non_ov_counts
            .get(fp.qualname.as_str())
            .copied()
            .unwrap_or(0)
            > 1
        {
            let ord = non_ov_ordinals.entry(fp.qualname.as_str()).or_insert(0);
            let cur = *ord;
            *ord += 1;
            format!("{}#{cur}", fp.qualname)
        } else {
            fp.qualname.clone()
        };
        let body_fp = if unsafe_ast_shift {
            raw_lines_hash(&line_idx, src, fp.first_line, fp.end_line)
        } else {
            let mut h = blake3::Hasher::new();
            h.update(fp.signature.as_bytes());
            h.update(fp.body.as_bytes());
            h.finalize().to_hex().to_string()
        };
        symbols.insert(
            key,
            SymbolFp {
                body_fp,
                first_lineno: fp.first_line,
                end_lineno: fp.end_line,
                live_stmt_lines: fp.executable_lines.clone(),
            },
        );
    }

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
        module_init_fp: hazards.module_init_fp,
        uses_unmocked_nondeterminism,
        env_access,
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
    let mut fps = BTreeMap::new();
    let mut conftests = BTreeMap::new();
    let source_roots = detect_project_source_roots(root);
    let mut walker = WalkBuilder::new(root);
    walker
        .standard_filters(false)
        .hidden(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !SKIP_DIRS.contains(&name.as_ref());
            }
            true
        });
    for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let Ok(rel_p) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel_p.to_string_lossy().replace('\\', "/");
        let Ok(src) = read_source(path) else {
            continue;
        };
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
        let fp = fingerprint_module_source_with_identity(
            &src,
            profile,
            ModuleIdentity {
                name: &mod_name,
                is_package,
                root_is_package: false,
            },
        );
        if entry.file_name() == "conftest.py" {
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
            | "COLUMNS"
            | "LINES"
            | "TMPDIR"
            | "TMP"
            | "TEMP"
            | "CI"
    ) || k.starts_with("GITHUB_")
        || k.starts_with("RUNNER_")
        || k.starts_with("ACTIONS_")
        || k.starts_with("CI_")
}

/// Read opt-in `[tool.ryjin.replay].allow_pure_binaries` from `pyproject.toml`,
/// normalized to sorted, deduplicated lowercase executable basenames.
pub fn read_replay_allow_pure_binaries(root: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(root.join("pyproject.toml")) else {
        return Vec::new();
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = doc
        .get("tool")
        .and_then(|v| v.get("ryjin"))
        .and_then(|v| v.get("replay"))
        .and_then(|v| v.get("allow_pure_binaries"))
        .and_then(toml::Value::as_array)
    else {
        return Vec::new();
    };
    let mut out: Vec<String> = arr
        .iter()
        .filter_map(toml::Value::as_str)
        .map(|s| {
            let trimmed = s.trim();
            trimmed
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(trimmed)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn has_unmocked_nondeterminism_in_scopes(stmts: &[Stmt], sem: &SemanticModel) -> bool {
    use heki_ast::raw_ast::visitor::{self, Visitor};

    let mut base_aliases = FxHashMap::default();
    for imp in &sem.imports {
        if imp.level > 0 || imp.scope.0 != 0 || imp.in_type_checking {
            continue;
        }
        let full = if imp.is_from {
            match &imp.module {
                Some(m) => format!("{m}.{}", imp.imported_name),
                None => imp.imported_name.clone(),
            }
        } else {
            imp.module
                .clone()
                .unwrap_or_else(|| imp.imported_name.clone())
        };
        if imp.has_alias || imp.is_from {
            base_aliases.insert(imp.bound_name.clone(), full);
        }
    }

    struct ScopeCheck<'a> {
        aliases: &'a FxHashMap<String, String>,
        nondet_calls: Vec<String>,
        patched_targets: FxHashSet<String>,
        time_mocked: bool,
    }
    impl ScopeCheck<'_> {
        fn resolve(&self, expr: &Expr) -> Option<String> {
            match expr {
                Expr::Name(n) => Some(
                    self.aliases
                        .get(n.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| n.id.to_string()),
                ),
                Expr::Attribute(a) => Some(format!("{}.{}", self.resolve(&a.value)?, a.attr)),
                _ => None,
            }
        }
    }
    impl<'a> Visitor<'a> for ScopeCheck<'_> {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_)) {
                return;
            }
            visitor::walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Call(call) = expr
                && let Some(dotted) = self.resolve(&call.func)
            {
                if NON_DETERMINISTIC_CALLS.contains(&dotted.as_str()) {
                    self.nondet_calls.push(dotted.clone());
                }
                if dotted.starts_with("time_machine.")
                    || dotted == "time_machine"
                    || dotted.starts_with("freezegun.")
                    || dotted == "freeze_time"
                {
                    self.time_mocked = true;
                }
                if matches!(dotted.as_str(), "monkeypatch.setattr" | "mock.patch") {
                    if let Some(Expr::StringLiteral(s)) = call.arguments.args.first()
                        && call.arguments.args.len() >= 2
                    {
                        self.patched_targets.insert(s.value.to_str().to_string());
                    } else if call.arguments.args.len() >= 2
                        && let Some(obj) = self.resolve(&call.arguments.args[0])
                        && let Expr::StringLiteral(attr) = &call.arguments.args[1]
                    {
                        self.patched_targets
                            .insert(format!("{obj}.{}", attr.value.to_str()));
                    }
                }
            }
            visitor::walk_expr(self, expr);
        }
    }

    fn scope_has_unmocked(
        body: &[Stmt],
        decorators: &[heki_ast::raw_ast::Decorator],
        aliases: &FxHashMap<String, String>,
    ) -> bool {
        let mut sc = ScopeCheck {
            aliases,
            nondet_calls: Vec::new(),
            patched_targets: FxHashSet::default(),
            time_mocked: false,
        };
        for d in decorators {
            if let Some(name) = sc.resolve(&d.expression)
                && (name.contains("time_machine")
                    || name.contains("freezegun")
                    || name.ends_with("freeze_time"))
            {
                sc.time_mocked = true;
            }
            if let Expr::Call(c) = &d.expression
                && let Some(name) = sc.resolve(&c.func)
                && (name.contains("time_machine")
                    || name.contains("freezegun")
                    || name.ends_with("freeze_time"))
            {
                sc.time_mocked = true;
            }
        }
        for s in body {
            sc.visit_stmt(s);
        }
        sc.nondet_calls.iter().any(|c| {
            let is_time_call = c.starts_with("time.") || c.starts_with("datetime.");
            !(sc.patched_targets.contains(c) || (sc.time_mocked && is_time_call))
        })
    }

    fn walk_scopes(
        stmts: &[Stmt],
        class_decs: &[heki_ast::raw_ast::Decorator],
        aliases: &FxHashMap<String, String>,
    ) -> bool {
        for stmt in stmts {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let mut decs = class_decs.to_vec();
                    decs.extend(f.decorator_list.iter().cloned());
                    if scope_has_unmocked(&f.body, &decs, aliases)
                        || walk_scopes(&f.body, &[], aliases)
                    {
                        return true;
                    }
                }
                Stmt::ClassDef(c) => {
                    let mut decs = class_decs.to_vec();
                    decs.extend(c.decorator_list.iter().cloned());
                    if walk_scopes(&c.body, &decs, aliases) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    scope_has_unmocked(stmts, &[], &base_aliases) || walk_scopes(stmts, &[], &base_aliases)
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
    for (qn, osym) in &old.symbols {
        let Some(nsym) = new.symbols.get(qn) else {
            changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            continue;
        };
        let is_overload_stub = qn.contains("@overload#");
        if !is_overload_stub {
            first_map.insert(osym.first_lineno, nsym.first_lineno);
        }
        if osym.body_fp == nsym.body_fp && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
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
    Some(ModuleLineRemap {
        line_map,
        first_map,
        uniform_spans,
        changed_old_lines,
    })
}

const BLAKE2B_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
        m[i] = u64::from_le_bytes(*chunk);
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for r in 0..12 {
        let s = &BLAKE2B_SIGMA[r % 10];
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// Compute unkeyed BLAKE2b-256 (32-byte digest) lowercase hex string.
pub fn blake2b_256_hex(data: &[u8]) -> String {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0020;
    let mut offset = 0usize;
    while offset + 128 < data.len() {
        let mut block = [0u8; 128];
        block.copy_from_slice(&data[offset..offset + 128]);
        offset += 128;
        blake2b_compress(&mut h, &block, offset as u128, false);
    }
    let mut last_block = [0u8; 128];
    let rem = &data[offset..];
    last_block[..rem.len()].copy_from_slice(rem);
    blake2b_compress(&mut h, &last_block, data.len() as u128, true);
    let mut out = String::with_capacity(64);
    for word in &h[..4] {
        for b in word.to_le_bytes() {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
    }
    out
}

pub fn verify_data_digest(bytes: &[u8], expected: &str) -> bool {
    if let Some(hex) = expected.strip_prefix("blake3:") {
        blake3::hash(bytes).to_hex().as_str() == hex
    } else if let Some(hex) = expected.strip_prefix("blake2b:") {
        blake2b_256_hex(bytes) == hex
    } else if expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        blake3::hash(bytes).to_hex().as_str() == expected
    } else {
        false
    }
}

pub fn strip_test_part_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--test-part" {
            i += if i + 1 < args.len() { 2 } else { 1 };
            continue;
        }
        if arg.starts_with("--test-part=") {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

pub fn has_test_shard_flag(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|t| t == "--test-shard" || t.starts_with("--test-shard="))
}

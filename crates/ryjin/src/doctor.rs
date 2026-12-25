//! Static repository audit (`ryjin doctor`) and zero-execution scheduler visualizer (`ryjin plan`).

use crate::affected::discover_all_project_python_files;
use crate::cli::RunConfig;
use crate::collector::collect_suite;
use crate::pure_opt::audit_and_prune_test_files_with_ignores;
use anyhow::Result;
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{parse_module, read_source};
use rayon::prelude::*;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub indexed_python_files: usize,
    pub total_test_files: usize,
    pub zero_assert_test_files: usize,
    pub zero_assert_ratio: f64,
    pub module_global_mutations: Vec<String>,
    pub os_process_mutations: Vec<String>,
    pub single_phase_c_extensions: Vec<String>,
    pub fixed_port_session_fixtures: Vec<String>,
    pub recommended_backend: String,
}

const SINGLE_PHASE_CEXT_MODS: &[&str] = &[
    "faulthandler",
    "tracemalloc",
    "ctypes",
    "cffi",
    "numpy",
    "scipy",
    "torch",
    "tensorflow",
    "grpc",
    "uvloop",
    "setproctitle",
    "resource",
];

fn extract_imports(stmts: &[Stmt], out: &mut Vec<String>) {
    for s in stmts {
        match s {
            Stmt::Import(im) => {
                for a in &im.names {
                    if let Some(top) = a.name.split('.').next() {
                        out.push(top.to_string());
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                if im.level == 0
                    && let Some(m) = &im.module
                    && let Some(top) = m.split('.').next()
                {
                    out.push(top.to_string());
                }
            }
            Stmt::FunctionDef(f) => extract_imports(&f.body, out),
            Stmt::ClassDef(c) => extract_imports(&c.body, out),
            Stmt::If(i) => {
                extract_imports(&i.body, out);
                for cl in &i.elif_else_clauses {
                    extract_imports(&cl.body, out);
                }
            }
            Stmt::Try(t) => {
                extract_imports(&t.body, out);
                extract_imports(&t.orelse, out);
                extract_imports(&t.finalbody, out);
            }
            Stmt::With(w) => extract_imports(&w.body, out),
            _ => {}
        }
    }
}

fn has_global_mutation(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match s {
            Stmt::Global(_) => return true,
            Stmt::FunctionDef(f) if has_global_mutation(&f.body) => return true,
            Stmt::ClassDef(c) if has_global_mutation(&c.body) => return true,
            Stmt::If(i) => {
                if has_global_mutation(&i.body)
                    || i.elif_else_clauses
                        .iter()
                        .any(|cl| has_global_mutation(&cl.body))
                {
                    return true;
                }
            }
            Stmt::For(f) if has_global_mutation(&f.body) || has_global_mutation(&f.orelse) => {
                return true;
            }
            Stmt::While(w) if has_global_mutation(&w.body) || has_global_mutation(&w.orelse) => {
                return true;
            }
            Stmt::With(w) if has_global_mutation(&w.body) => return true,
            Stmt::Try(t)
                if has_global_mutation(&t.body)
                    || has_global_mutation(&t.orelse)
                    || has_global_mutation(&t.finalbody) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn has_fixed_port_session_fixture(stmts: &[Stmt], src: &str) -> bool {
    for s in stmts {
        if let Stmt::FunctionDef(f) = s {
            let is_session_fixture = f.decorator_list.iter().any(|dec| {
                if let Expr::Call(call) = &dec.expression {
                    let is_fix = matches!(&*call.func, Expr::Name(n) if n.id.as_str() == "fixture")
                        || matches!(&*call.func, Expr::Attribute(a) if a.attr.as_str() == "fixture");
                    if !is_fix {
                        return false;
                    }
                    call.arguments.keywords.iter().any(|kw| {
                        kw.arg.as_ref().map(|a| a.as_str()) == Some("scope")
                            && matches!(&kw.value, Expr::StringLiteral(sl) if sl.value.to_str() == "session")
                    })
                } else {
                    false
                }
            });
            if is_session_fixture && stmt_slice_has_fixed_port(src, f) {
                return true;
            }
        }
    }
    false
}

fn stmt_slice_has_fixed_port(src: &str, f: &heki_ast::raw_ast::StmtFunctionDef) -> bool {
    use heki_ast::Ranged;
    let start = f.range().start().to_usize().min(src.len());
    let end = f.range().end().to_usize().min(src.len());
    let body = &src[start..end];
    if !(body.contains(".bind(")
        || body.contains("HTTPServer")
        || body.contains("TCPServer")
        || body.contains("port=")
        || body.contains("uvicorn"))
    {
        return false;
    }
    // Match explicit non-zero port literals (e.g. `port=8000`, `("127.0.0.1", 8080)`).
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let j = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(num) = body[j..i].parse::<u32>()
                && (1024..=65535).contains(&num)
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

pub fn run_doctor(root: &Path) -> Result<DoctorReport> {
    let files = discover_all_project_python_files(root);
    struct FileFinding {
        rel: String,
        is_test: bool,
        zero_assert: bool,
        mod_global: bool,
        os_global: bool,
        cext: bool,
        fixed_port: bool,
    }

    let findings: Vec<FileFinding> = files
        .par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let fname = path.file_name()?.to_str()?;
            let is_test = (fname.starts_with("test_") && fname.ends_with(".py"))
                || fname.ends_with("_test.py");
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok()?;

            let mut imps = Vec::new();
            extract_imports(parsed.suite(), &mut imps);
            let cext = imps
                .iter()
                .any(|m| SINGLE_PHASE_CEXT_MODS.contains(&m.as_str()));

            let mod_global = has_global_mutation(parsed.suite())
                || src.contains("sys.modules[")
                || src.contains("os.environ[");

            let os_global = src.contains("os.umask(")
                || src.contains("os.chdir(")
                || src.contains("monkeypatch.chdir(")
                || src.contains("monkeypatch.setenv(")
                || src.contains("monkeypatch.delenv(")
                || src.contains("os.putenv(")
                || src.contains("pytester")
                || src.contains("testdir");

            let fixed_port = has_fixed_port_session_fixture(parsed.suite(), &src);
            let zero_assert = is_test && !crate::pure_opt::stmt_contains_assert(parsed.suite());

            Some(FileFinding {
                rel,
                is_test,
                zero_assert,
                mod_global,
                os_global,
                cext,
                fixed_port,
            })
        })
        .collect();

    let mut total_test_files = 0usize;
    let mut zero_assert_test_files = 0usize;
    let mut module_global_mutations = Vec::new();
    let mut os_process_mutations = Vec::new();
    let mut single_phase_c_extensions = Vec::new();
    let mut fixed_port_session_fixtures = Vec::new();

    for f in findings {
        if f.is_test {
            total_test_files += 1;
            if f.zero_assert {
                zero_assert_test_files += 1;
            }
        }
        if f.mod_global {
            module_global_mutations.push(f.rel.clone());
        }
        if f.os_global {
            os_process_mutations.push(f.rel.clone());
        }
        if f.cext {
            single_phase_c_extensions.push(f.rel.clone());
        }
        if f.fixed_port {
            fixed_port_session_fixtures.push(f.rel);
        }
    }

    module_global_mutations.sort();
    os_process_mutations.sort();
    single_phase_c_extensions.sort();
    fixed_port_session_fixtures.sort();

    let zero_assert_ratio = if total_test_files == 0 {
        0.0
    } else {
        zero_assert_test_files as f64 / total_test_files as f64
    };
    let recommended_backend =
        if !os_process_mutations.is_empty() || !single_phase_c_extensions.is_empty() {
            "fork".to_string()
        } else {
            "subinterp".to_string()
        };

    Ok(DoctorReport {
        indexed_python_files: files.len(),
        total_test_files,
        zero_assert_test_files,
        zero_assert_ratio,
        module_global_mutations,
        os_process_mutations,
        single_phase_c_extensions,
        fixed_port_session_fixtures,
        recommended_backend,
    })
}

pub fn print_doctor_report(rep: &DoctorReport) {
    println!(
        "ryjin doctor: {} Python files scanned ({} test files, zero-assert ratio {:.1}%)",
        rep.indexed_python_files,
        rep.total_test_files,
        rep.zero_assert_ratio * 100.0
    );
    println!("  recommended backend:       {}", rep.recommended_backend);
    println!(
        "  module global mutations:   {}",
        rep.module_global_mutations.len()
    );
    println!(
        "  OS process mutations:      {}",
        rep.os_process_mutations.len()
    );
    println!(
        "  single-phase C-extensions: {}",
        rep.single_phase_c_extensions.len()
    );
    println!(
        "  fixed-port session fix.:   {}",
        rep.fixed_port_session_fixtures.len()
    );
    for (label, list) in [
        ("module_global", &rep.module_global_mutations),
        ("os_process", &rep.os_process_mutations),
        ("single_phase_cext", &rep.single_phase_c_extensions),
        ("fixed_port_fixture", &rep.fixed_port_session_fixtures),
    ] {
        for item in list.iter().take(10) {
            println!("    [{label}] {item}");
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanShard {
    pub shard_index: usize,
    pub total_weight_ms: f64,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanReport {
    pub backend: String,
    pub workers: usize,
    pub shard: Option<(usize, usize)>,
    pub total_test_files: usize,
    pub surviving_test_files: usize,
    pub kleene_pruned_files: usize,
    pub zero_assert_files: usize,
    pub stateful_order_locked_files: usize,
    pub shards: Vec<PlanShard>,
}

fn load_duration_weights(root: &Path) -> BTreeMap<String, f64> {
    let p = root.join(".ryjin_cache").join("durations_v1.json");
    std::fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice::<BTreeMap<String, f64>>(&b).ok())
        .unwrap_or_default()
}

pub fn build_plan_report(root: &Path, cfg: &RunConfig) -> Result<PlanReport> {
    let audit = audit_and_prune_test_files_with_ignores(
        root,
        &cfg.paths,
        &cfg.ignores,
        cfg.keyword.as_deref(),
        cfg.markexpr.as_deref(),
    );
    let path_bufs: Vec<std::path::PathBuf> = audit
        .surviving_test_files
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    let collected = collect_suite(root, &path_bufs, cfg.keyword.as_deref())?;
    let durations = load_duration_weights(root);

    let shard_count = cfg.shard.map(|(_, n)| n).unwrap_or(1).max(1);
    let mut weighted_files: Vec<(f64, String)> = audit
        .surviving_test_files
        .iter()
        .map(|rel| {
            let static_cases = collected
                .files
                .iter()
                .find(|f| &f.rel_path == rel)
                .map(|f| f.tests.iter().map(|t| t.static_cases).sum::<usize>())
                .unwrap_or(1)
                .max(1) as f64;
            let weight = durations.get(rel).copied().unwrap_or(static_cases * 10.0);
            (weight, rel.clone())
        })
        .collect();
    weighted_files.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    let mut buckets: Vec<PlanShard> = (1..=shard_count)
        .map(|idx| {
            heap.push(Reverse((0, idx - 1)));
            PlanShard {
                shard_index: idx,
                total_weight_ms: 0.0,
                files: Vec::new(),
            }
        })
        .collect();

    for (weight, rel) in weighted_files {
        if let Some(Reverse((load_us, bidx))) = heap.pop() {
            let add_us = (weight * 1000.0).max(1.0) as u64;
            buckets[bidx].total_weight_ms += weight;
            buckets[bidx].files.push(rel);
            heap.push(Reverse((load_us + add_us, bidx)));
        }
    }
    for b in &mut buckets {
        b.files.sort();
    }

    let backend = if cfg.backend == "spawn" {
        "spawn".to_string()
    } else if cfg.backend == "fork" || audit.requires_process_isolation {
        "fork".to_string()
    } else if cfg.backend == "subinterp" || cfg.subinterp {
        "subinterp".to_string()
    } else {
        "auto (subinterp on 3.14+, fork/spawn on 3.11-3.13)".to_string()
    };

    Ok(PlanReport {
        backend,
        workers: cfg.workers,
        shard: cfg.shard,
        total_test_files: audit.total_test_files,
        surviving_test_files: audit.surviving_test_files.len(),
        kleene_pruned_files: audit.pruned_by_kleene,
        zero_assert_files: audit.zero_assert_files.len(),
        stateful_order_locked_files: audit.stateful_order_locked_files.len(),
        shards: buckets,
    })
}

pub fn print_plan_report(rep: &PlanReport) {
    println!(
        "ryjin plan: backend={}, workers={}, tests={}/{} (pruned={}, zero_assert={}, order_locked={})",
        rep.backend,
        rep.workers,
        rep.surviving_test_files,
        rep.total_test_files,
        rep.kleene_pruned_files,
        rep.zero_assert_files,
        rep.stateful_order_locked_files
    );
    if let Some((m, n)) = rep.shard {
        println!("  active shard: {m}/{n}");
    }
    for s in &rep.shards {
        println!(
            "  shard {}: {} file(s), est {:.1} ms",
            s.shard_index,
            s.files.len(),
            s.total_weight_ms
        );
    }
}

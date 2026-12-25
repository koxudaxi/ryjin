//! Python scope tree, bindings, LEGB resolution, PEP 709/649/695/810 semantics,
//! module imports, and lightweight Class Hierarchy Analysis (CHA).
//!
//! Verified bidirectionally against CPython 3.11-3.15 `symtable` via `tests/symtable_verify/`.

use heki_ast::raw_ast::{self as ast, Expr, ExprContext, Pattern, Stmt, TypeParam};
use heki_ast::{LineIndex, ParsedModule, Ranged, Span};
use heki_env::RuntimeProfile;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

pub mod mangling;
mod top_level;

pub use top_level::TopLevel;
use top_level::unconditional_bindings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopeId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SymbolId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClassId(pub u32);

/// Python lexical scope kind (aligned with CPython `symtable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Module,
    Function,
    Class,
    Comprehension,
    TypeParameters,
    /// The lazily evaluated bound, constraints, or default of one PEP 695 / PEP 696 type
    /// parameter (`T: Base`, `T = int`).
    TypeVariable,
    /// The lazily evaluated value of a PEP 695 `type` statement.
    TypeAlias,
    Annotation,
}

/// Resolution category of a name read (verified against CPython `symtable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameResolution {
    Local,
    Enclosing,
    Global,
    Builtin,
}

/// A name a scope binds: assigned, imported, deleted, defined, or a parameter. A `global` /
/// `nonlocal` declaration alone binds nothing ([`Scope::global_decls`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub name: String,
    pub span: Span,
    pub is_parameter: bool,
    /// True when bound by Python 3.15 PEP 810 `lazy import` / `lazy from ... import ...`.
    pub is_lazy_import: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleImport {
    pub scope: ScopeId,
    pub module: Option<String>,
    pub imported_name: String,
    pub bound_name: String,
    /// An explicit `as` clause: `import a.b as x` binds `x` to `a.b`, while `import a.b`
    /// binds `a` to `a` (also when the alias spells the first component, `import a.b as a`).
    #[serde(default)]
    pub has_alias: bool,
    pub level: u32,
    pub is_from: bool,
    pub is_lazy: bool,
    pub in_type_checking: bool,
    /// The start of the first later statement of the module body that always runs and rebinds
    /// `bound_name` (`from time import sleep`, then `def sleep(n): ...`): once the module has
    /// run, the name no longer holds the import; a statement from there on sees the new
    /// binding, except the bases of a class statement rebinding it (`class Parser(Parser)`),
    /// which are evaluated before it binds its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebound_at: Option<u32>,
    /// From Python 3.15 on, the module's `__lazy_modules__` may make this import lazy, and heki
    /// cannot tell: the list is not one literal bound once and never changed, or it may name
    /// the module of a relative import, or the import is in the `else` or `finally` clause of a
    /// `try` statement, where CPython decides by the shape of the code around it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lazy_open: bool,
    /// PEP 810 allows `lazy` on the statement: it is in the module body, outside class bodies
    /// and every clause of a `try` statement (CPython 3.15 rejects the keyword there).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lazy_allowed: bool,
    pub span: Span,
}

/// Lightweight class metadata for CHA and strict nested-class isolation (`owner_class`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassInfo {
    pub id: ClassId,
    pub scope: ScopeId,
    pub name: String,
    /// Python's `__qualname__`: `Outer.Inner`, `factory.<locals>.Local`, and `Local` when
    /// `factory` declares the name `global`.
    pub qualname: String,
    /// The class whose body holds this class statement directly, as one of its members (not
    /// under a `global` declaration of the name).
    pub parent_class: Option<ClassId>,
    /// The positional bases in order: each one's dotted name (`Base`, `core.Base`, `Base` of
    /// `Base[int]`), or `None` for another expression (`with_metaclass(Meta)`, `*bases`), whose
    /// class heki cannot name.
    pub bases: Vec<Option<String>>,
    /// The bases with a subscript (`Generic[K, T]`): the index of the base among `bases`, and the
    /// dotted names in order, none where it holds another expression (`Base[list[T]]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_type_args: Vec<(usize, Vec<String>)>,

    /// The names of the class statement's type parameter list (`class Site[K, T]:`), in order;
    /// empty without one. A list holding a `TypeVarTuple` keeps the parameters before it, as an
    /// argument's position names no one parameter after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    /// Class keywords with the source text of their value (`metaclass=Meta`, `frozen=False`),
    /// the entries of an unpacked dict display with string keys among them
    /// (`**{"metaclass": Meta}`), and any other mapping unpacked (`**options`) under the name
    /// `**`.
    pub keywords: Vec<(String, String)>,
    /// The functions defined directly in the class body, by the names the class holds them
    /// under (`_Parser__run` for `def __run`).
    pub methods: Vec<String>,
    pub span: Span,
}

/// Lexical scope node matching CPython `symtable` structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub id: ScopeId,
    pub parent: Option<ScopeId>,
    pub kind: ScopeKind,
    pub name: String,
    pub line: u32,
    pub bindings: Vec<Binding>,
    /// Names declared `global` here, sorted (a PEP 572 walrus in a comprehension declares its
    /// target like the scope that receives it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_decls: Vec<String>,
    /// Names declared `nonlocal` here, sorted (walrus targets as for `global_decls`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonlocal_decls: Vec<String>,
    pub reads: Vec<(String, NameResolution)>,
    /// Reads occurring exclusively inside a PEP 709 inlined comprehension
    /// (CPython 3.12+ `symtable` drops `is_referenced()` on outer symbols read only there).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inlined_comp_only_reads: Vec<String>,
}

/// A `from m import *` statement (only allowed at module level), which binds the names `m`
/// exports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarImport {
    pub module: Option<String>,
    pub level: u32,
    pub span: Span,
    /// Under `if TYPE_CHECKING:`: the import never runs, and binds nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_type_checking: bool,
}

/// What a [`Guard`] clause is guarded by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardKind {
    TypeChecking,
    MainGuard,
}

/// A clause of an `if` statement that a guard decides, by where its code stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    pub kind: GuardKind,
    pub span: Span,
}

/// Per-module semantic analysis result (JSON-serializable for `symtable` differential verification).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticModel {
    pub has_future_annotations: bool,
    pub scopes: Vec<Scope>,
    pub imports: Vec<ModuleImport>,
    pub classes: Vec<ClassInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub star_imports: Vec<StarImport>,
    /// The outermost clauses of `if` statements that no run takes ([`GuardKind::TypeChecking`]:
    /// the body of `if TYPE_CHECKING:`, and the clauses after `if not TYPE_CHECKING:`, as
    /// [`ModuleImport::in_type_checking`] decides them for the imports there) and the outermost
    /// bodies of `if __name__ == "__main__":` clauses ([`GuardKind::MainGuard`]): code that runs
    /// only when the module runs as a script (`python -m`), never when it is imported. Sorted by
    /// kind, then by position ([`Self::in_type_checking`], [`Self::in_main_guard`]); one list, so
    /// that a module without a guard keeps no second one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<Guard>,
    #[serde(skip)]
    pub top_level: TopLevel,
}

/// The function scopes of a module by where the names of their parameters end, sorted
/// ([`SemanticModel::parameters`]).
pub struct Parameters(Vec<(u32, ScopeId)>);

impl Parameters {
    /// The function scope of the parameter an annotation starting at `at` belongs to: the
    /// parameter whose name ends last before it (`rows` of `rows: list[int]`).
    pub fn function_at(&self, at: u32) -> Option<ScopeId> {
        let i = self.0.partition_point(|(end, _)| *end <= at);
        Some(self.0.get(i.checked_sub(1)?)?.1)
    }
}

/// The function scopes of a module by `(line of the def, name)`, sorted
/// ([`SemanticModel::function_scopes`]).
pub struct FunctionScopes<'s>(Vec<(u32, &'s str, ScopeId)>);

impl FunctionScopes<'_> {
    /// The scope of the function whose `def` names it `name` on line `line` (the line of the
    /// `def` keyword, past its decorators): two `def` statements never start on one line.
    pub fn get(&self, name: &str, line: u32) -> Option<ScopeId> {
        let i = self.0.partition_point(|&(l, n, _)| (l, n) < (line, name));
        (self.0.get(i)).and_then(|&(l, n, id)| (l == line && n == name).then_some(id))
    }
}

impl SemanticModel {
    /// Whether the code at offset `at` stands under `if TYPE_CHECKING:` ([`GuardKind::TypeChecking`]).
    pub fn in_type_checking(&self, at: u32) -> bool {
        self.in_guard(GuardKind::TypeChecking, at)
    }

    /// Whether the code at offset `at` stands under `if __name__ == "__main__":`
    /// ([`GuardKind::MainGuard`]).
    pub fn in_main_guard(&self, at: u32) -> bool {
        self.in_guard(GuardKind::MainGuard, at)
    }

    fn in_guard(&self, kind: GuardKind, at: u32) -> bool {
        let from = self.guards.partition_point(|g| g.kind < kind);
        let to = self.guards.partition_point(|g| g.kind <= kind);
        let run = &self.guards[from..to];
        let i = run.partition_point(|g| g.span.end <= at);
        run.get(i).is_some_and(|g| g.span.start <= at)
    }

    fn scope(&self, id: ScopeId) -> Option<&Scope> {
        self.scopes.get(id.0 as usize).filter(|s| s.id == id)
    }

    pub fn parameters(&self) -> Parameters {
        let mut ends: Vec<(u32, ScopeId)> = (self.scopes.iter())
            .flat_map(|s| {
                (s.bindings.iter())
                    .filter(|b| b.is_parameter)
                    .map(|b| (b.span.end, s.id))
            })
            .collect();
        ends.sort_unstable_by_key(|(end, _)| *end);
        Parameters(ends)
    }

    /// The function scopes of the module by the line of their `def` and their name
    /// ([`FunctionScopes::get`]), sorted once.
    pub fn function_scopes(&self) -> FunctionScopes<'_> {
        let mut scopes: Vec<(u32, &str, ScopeId)> = (self.scopes.iter())
            .filter(|s| s.kind == ScopeKind::Function)
            .map(|s| (s.line, s.name.as_str(), s.id))
            .collect();
        scopes.sort_by_key(|&(line, name, _)| (line, name));
        FunctionScopes(scopes)
    }

    /// The scope short of the module that binds `name` where the annotations of the `def` of
    /// the function scope `function` read it. They are evaluated in the block running the
    /// statement, past its PEP 695 type-parameter scope: a class body's names are seen there
    /// (and by the PEP 649 annotation scope of a class), those of the scopes around that block
    /// as from any nested scope, which skips class bodies.
    pub fn annotation_binder(&self, function: ScopeId, name: &str) -> Option<&Scope> {
        let block = self.scope(function)?.parent.and_then(|p| self.scope(p));
        self.binder_seen_from(block, name)
    }

    /// The scope short of the module that binds `name` where the PEP 649 annotation scope of
    /// the class body `class` reads it (its fields' annotations): the class body, then the
    /// scopes around it as from any nested scope, which skips class bodies.
    pub fn class_annotation_binder(&self, class: ScopeId, name: &str) -> Option<&Scope> {
        self.binder_seen_from(self.scope(class), name)
    }

    /// The scope short of the module that binds `name` as read from code evaluated in `block`,
    /// which sees the class body `block` is, past a type-parameter scope.
    fn binder_seen_from<'s>(&'s self, block: Option<&'s Scope>, name: &str) -> Option<&'s Scope> {
        let mut sees_class = true;
        std::iter::successors(block, |s| s.parent.and_then(|p| self.scope(p)))
            .take_while(|s| s.kind != ScopeKind::Module)
            .filter(|s| {
                let seen = s.kind != ScopeKind::Class || sees_class;
                sees_class &= s.kind == ScopeKind::TypeParameters;
                seen
            })
            .find(|s| s.bindings.iter().any(|b| b.name == name))
    }
}

struct ScopeBuilder {
    id: ScopeId,
    parent: Option<ScopeId>,
    kind: ScopeKind,
    name: String,
    line: u32,
    /// Enclosing class name for Python private name mangling (`__x` -> `_Cls__x`).
    enclosing_class_name: Option<String>,
    bindings: Vec<Binding>,
    bound_names: FxHashSet<String>,
    /// Names bound exclusively as PEP 709 inlined comprehension targets (lexically isolated).
    comp_target_bindings: Vec<(String, Span)>,
    /// The PEP 709 inlined comprehensions open at the current point of this scope's body
    /// (indices into `Analyzer::comp_regions`), innermost last.
    open_comp_regions: Vec<usize>,
    /// The PEP 649 `__annotate__` scope of this module, class, or function body's variable
    /// annotations, once it has one.
    annotation_scope: Option<ScopeId>,
    /// A function body's `__annotate__` scope: never evaluated, so its own name loads are no
    /// references (names read inside its comprehensions and lambdas are).
    unevaluated: bool,
    /// The inlined comprehensions of the parent scope that lexically enclose this scope: their
    /// targets are cells this scope can capture (`[lambda: i for i in r]`), unlike every other
    /// comprehension target of the parent.
    enclosing_comp_regions: Vec<usize>,
    /// Names assigned via walrus (`:=`) inside a module-level inlined comprehension.
    module_walrus_globals: FxHashSet<String>,
    global_decls: FxHashSet<String>,
    nonlocal_decls: FxHashSet<String>,
    raw_reads: Vec<String>,
    raw_read_set: FxHashSet<String>,
    /// Reads that occurred OUTSIDE any PEP 709 inlined comprehension.
    non_comp_reads: FxHashSet<String>,
    /// Reads that occurred INSIDE a PEP 709 inlined comprehension.
    in_comp_reads: FxHashSet<String>,
    /// True for reads occurring inside an inlined class-body comprehension
    /// (which in Python 3.12+ PEP 709 cannot read the enclosing class namespace).
    class_comp_reads: FxHashSet<String>,
    /// Names bound by an inlined class-body comprehension itself (which ARE visible in it).
    class_comp_bindings: FxHashSet<String>,
    /// How many times the scope binds `__lazy_modules__` ([`Analyzer::mark_lazy_modules`]),
    /// up to 2.
    lazy_modules_bindings: u8,
}

impl ScopeBuilder {
    fn new(
        id: ScopeId,
        parent: Option<ScopeId>,
        kind: ScopeKind,
        name: String,
        line: u32,
        enclosing_class_name: Option<String>,
    ) -> Self {
        Self {
            id,
            parent,
            kind,
            name,
            line,
            enclosing_class_name,
            bindings: Vec::new(),
            bound_names: FxHashSet::default(),
            comp_target_bindings: Vec::new(),
            open_comp_regions: Vec::new(),
            annotation_scope: None,
            unevaluated: false,
            enclosing_comp_regions: Vec::new(),
            module_walrus_globals: FxHashSet::default(),
            global_decls: FxHashSet::default(),
            nonlocal_decls: FxHashSet::default(),
            raw_reads: Vec::new(),
            raw_read_set: FxHashSet::default(),
            non_comp_reads: FxHashSet::default(),
            in_comp_reads: FxHashSet::default(),
            class_comp_reads: FxHashSet::default(),
            class_comp_bindings: FxHashSet::default(),
            lazy_modules_bindings: 0,
        }
    }

    fn mangle(&self, name: &str) -> String {
        match &self.enclosing_class_name {
            Some(class) => mangling::mangle(class, name).into_owned(),
            None => name.to_owned(),
        }
    }

    fn add_binding(
        &mut self,
        raw_name: &str,
        span: Span,
        is_parameter: bool,
        is_lazy_import: bool,
    ) {
        let name = self.mangle(raw_name);
        if name == LAZY_MODULES {
            self.lazy_modules_bindings = self.lazy_modules_bindings.saturating_add(1).min(2);
        }
        if self.bound_names.insert(name.clone()) {
            self.bindings.push(Binding {
                name,
                span,
                is_parameter,
                is_lazy_import,
            });
        }
    }

    fn add_global(&mut self, raw_name: &str) {
        let name = self.mangle(raw_name);
        self.global_decls.insert(name);
    }

    fn add_nonlocal(&mut self, raw_name: &str) {
        let name = self.mangle(raw_name);
        self.nonlocal_decls.insert(name);
    }

    /// Declared `global` or `nonlocal` here: a comprehension target of the same name stays
    /// isolated instead of becoming a local of this scope.
    fn declares(&self, name: &str) -> bool {
        self.global_decls.contains(name) || self.nonlocal_decls.contains(name)
    }

    fn add_comp_target_binding(&mut self, name: String, span: Span) {
        if !self.comp_target_bindings.iter().any(|(n, _)| *n == name) {
            self.comp_target_bindings.push((name, span));
        }
    }

    fn in_inlined_comp(&self) -> bool {
        !self.open_comp_regions.is_empty()
    }

    fn add_read(&mut self, raw_name: &str, in_inlined_comp: bool, in_class_comp: bool) {
        if self.unevaluated && !in_inlined_comp {
            return;
        }
        let name = self.mangle(raw_name);
        if in_inlined_comp {
            self.in_comp_reads.insert(name.clone());
        } else {
            self.non_comp_reads.insert(name.clone());
        }
        if in_class_comp {
            // In PEP 709 class-body comprehension, reading a class-local var does not see the class scope.
            self.class_comp_reads.insert(name.clone());
        }
        if self.raw_read_set.insert(name.clone()) {
            self.raw_reads.push(name);
        }
    }

    /// The bindings plus the PEP 709 inlined comprehension targets that materialize as locals of
    /// this scope, and those targets; the other targets stay isolated because the scope
    /// references a global or enclosing name of the same identifier.
    fn bindings_with_comp_locals(&self) -> (Vec<Binding>, FxHashSet<String>) {
        let mut effective_bindings = self.bindings.clone();
        let mut effective_comp_locals = FxHashSet::default();
        for (cname, cspan) in &self.comp_target_bindings {
            if self.bound_names.contains(cname) || self.declares(cname) {
                continue;
            }
            // If the enclosing scope itself reads `cname` OUTSIDE the comprehension
            // (or assigns it via module-level comprehension walrus), preserve outer global/enclosing resolution.
            if self.non_comp_reads.contains(cname) || self.module_walrus_globals.contains(cname) {
                continue;
            }
            effective_comp_locals.insert(cname.clone());
            effective_bindings.push(Binding {
                name: cname.clone(),
                span: *cspan,
                is_parameter: false,
                is_lazy_import: false,
            });
        }
        (effective_bindings, effective_comp_locals)
    }
}

/// What a module-scope binding makes a name, for `TYPE_CHECKING` guards.
enum GuardBinding {
    /// `typing.TYPE_CHECKING` itself, or `False`.
    TypeChecking,
    /// Any other imported name (a module whose `TYPE_CHECKING` attribute a guard may read).
    Import,
    Other,
}

struct Analyzer<'a> {
    profile: RuntimeProfile,
    lines: LineIndex,
    has_future_annotations: bool,
    scopes: Vec<ScopeBuilder>,
    scope_stack: Vec<ScopeId>,
    class_stack: Vec<(ClassId, String)>,
    /// Python `__qualname__` of each enclosing `def` / `class`, and whether it is a function
    /// (whose nested definitions are `<locals>`).
    qualnames: Vec<(String, bool)>,
    imports: Vec<ModuleImport>,
    classes: Vec<ClassInfo>,
    in_type_checking: bool,
    /// Module names holding `typing.TYPE_CHECKING` (`from typing import TYPE_CHECKING as TC`,
    /// a re-export of it, or `TYPE_CHECKING = False`): false whenever the program runs.
    type_checking_names: FxHashSet<String>,
    /// Module names bound by an import, which `X.TYPE_CHECKING` guards read through
    /// (`typing.TYPE_CHECKING`); a class attribute of that name is no guard.
    imported_names: FxHashSet<String>,
    /// `from m import *` (only allowed at module level).
    has_star_import: bool,
    star_imports: Vec<StarImport>,
    guards: Vec<Guard>,
    /// Target names of every PEP 709 inlined comprehension, by region index.
    comp_regions: Vec<FxHashSet<String>>,
    /// The parts of the `try` statements around the statement being visited.
    try_parts: Vec<TryPart>,
    /// Per import (same index as `imports`), whether a listing in `__lazy_modules__` makes it
    /// lazy ([`Analyzer::mark_lazy_modules`]).
    lazy_listing: Vec<LazyListing>,
    source: &'a str,
}

/// A part of a `try` statement, for the imports `__lazy_modules__` makes lazy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TryPart {
    /// The body or an `except` clause: CPython imports there at once.
    BodyOrHandler,
    /// The `else` or `finally` clause: CPython makes some of them lazy and not others.
    ElseOrFinally,
}

/// What a listing in the module's `__lazy_modules__` does to one import (PEP 810).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LazyListing {
    /// Nothing: a lazy import already, an import in a function or class body, or one in the
    /// body or an `except` clause of a `try` statement.
    Never,
    /// It makes the import lazy.
    Applies,
    /// It may (`TryPart::ElseOrFinally`).
    Open,
}

impl<'a> Analyzer<'a> {
    fn new(source: &'a str, profile: RuntimeProfile, suite: &[Stmt]) -> Self {
        let has_future_annotations = detect_future_annotations(suite);
        let root = ScopeBuilder::new(
            ScopeId(0),
            None,
            ScopeKind::Module,
            "top".to_string(),
            0,
            None,
        );
        Self {
            profile,
            lines: LineIndex::from_source(source),
            has_future_annotations,
            scopes: vec![root],
            scope_stack: vec![ScopeId(0)],
            class_stack: Vec::new(),
            qualnames: Vec::new(),
            imports: Vec::new(),
            classes: Vec::new(),
            in_type_checking: false,
            type_checking_names: FxHashSet::default(),
            imported_names: FxHashSet::default(),
            has_star_import: false,
            star_imports: Vec::new(),
            guards: Vec::new(),
            comp_regions: Vec::new(),
            try_parts: Vec::new(),
            lazy_listing: Vec::new(),
            source,
        }
    }

    /// PEP 709 inlines list / set / dict comprehensions (3.12+), except in the annotation
    /// scopes that can see a class body's names: annotation, type-parameter, type-variable, and
    /// type-alias scopes of a class body or of such a scope.
    fn inlines_comprehensions(&self) -> bool {
        self.profile.pep709_inlined_comprehensions
            && visible_class(&self.scopes, self.cur_scope_id()).is_none()
    }

    fn cur_scope_id(&self) -> ScopeId {
        *self.scope_stack.last().expect("scope stack non-empty")
    }

    fn cur_scope_mut(&mut self) -> &mut ScopeBuilder {
        let id = self.cur_scope_id().0 as usize;
        &mut self.scopes[id]
    }

    /// `__qualname__` of a definition named `name` in the current block: `f.<locals>.C` in a
    /// function, `C.m` in a class body, and the name alone where the block declares it
    /// `global`, as CPython names it: the statement binds the module's name.
    fn child_qualname(&self, name: &str) -> String {
        if self.binds_global(name) {
            return name.to_owned();
        }
        match self.qualnames.last() {
            None => name.to_owned(),
            Some((outer, true)) => format!("{outer}.<locals>.{name}"),
            Some((outer, false)) => format!("{outer}.{name}"),
        }
    }

    /// Whether the current block declares `name` `global`: a `def` or `class` statement of the
    /// name there binds the module's name, not a local or a member of the class.
    fn binds_global(&self, name: &str) -> bool {
        let scope = &self.scopes[self.cur_scope_id().0 as usize];
        scope.global_decls.contains(&scope.mangle(name))
    }

    /// The class whose body the current statement is directly in (not in one of its methods).
    fn cur_class_body(&self) -> Option<ClassId> {
        let (cid, _) = self.class_stack.last()?;
        (self.classes[cid.0 as usize].scope == self.cur_scope_id()).then_some(*cid)
    }

    fn cur_enclosing_class_name(&self) -> Option<String> {
        self.class_stack.last().map(|(_, name)| name.clone())
    }

    fn push_scope(&mut self, kind: ScopeKind, name: String, line: u32) -> ScopeId {
        let id = ScopeId(self.scopes.len() as u32);
        let parent = Some(self.cur_scope_id());
        let cls_name = self.cur_enclosing_class_name();
        let mut scope = ScopeBuilder::new(id, parent, kind, name, line, cls_name);
        scope.enclosing_comp_regions = self.cur_scope_mut().open_comp_regions.clone();
        self.scopes.push(scope);
        self.scope_stack.push(id);
        id
    }

    fn pop_scope(&mut self) {
        self.scope_stack.pop();
    }

    /// Find the target scope for a PEP 572 walrus (`:=`) binding:
    /// the innermost enclosing scope that is NOT a `Comprehension`.
    fn walrus_target_scope(&self) -> ScopeId {
        self.scope_stack
            .iter()
            .rev()
            .copied()
            .find(|sid| self.scopes[sid.0 as usize].kind != ScopeKind::Comprehension)
            .unwrap_or(ScopeId(0))
    }

    fn bind_walrus_target(&mut self, n: &ast::ExprName) {
        let cur_sid = self.cur_scope_id();
        let target_sid = self.walrus_target_scope();
        if self.scopes[target_sid.0 as usize].kind == ScopeKind::Module
            && (cur_sid != target_sid || self.scopes[cur_sid.0 as usize].in_inlined_comp())
        {
            // PEP 572 + PEP 709: walrus inside a module-level generator or inlined
            // comprehension writes a global dynamically without binding a static module local.
            if cur_sid != target_sid {
                let cur = &mut self.scopes[cur_sid.0 as usize];
                cur.add_binding(n.id.as_str(), Span::from(n.range), false, false);
                cur.add_global(n.id.as_str());
            } else {
                let mangled = self.scopes[cur_sid.0 as usize].mangle(n.id.as_str());
                self.scopes[cur_sid.0 as usize]
                    .module_walrus_globals
                    .insert(mangled);
            }
        } else if target_sid == cur_sid {
            self.scopes[cur_sid.0 as usize].add_binding(
                n.id.as_str(),
                Span::from(n.range),
                false,
                false,
            );
        } else {
            let target = &mut self.scopes[target_sid.0 as usize];
            target.add_binding(n.id.as_str(), Span::from(n.range), false, false);
            // The comprehension declares the target as the receiving function does: `global`
            // there writes the module global, otherwise the function's local.
            let target_is_global = target.global_decls.contains(&target.mangle(n.id.as_str()));
            let cur = &mut self.scopes[cur_sid.0 as usize];
            cur.add_binding(n.id.as_str(), Span::from(n.range), false, false);
            if target_is_global {
                cur.add_global(n.id.as_str());
            } else {
                cur.add_nonlocal(n.id.as_str());
            }
        }
    }

    /// Mark the module-scope imports a later module-body statement always rebinds
    /// (`ModuleImport::rebound_at`).
    fn mark_overridden_imports(&mut self, suite: &[Stmt]) {
        // Per name, the starts of the statements binding it, in order.
        let mut rebinds: FxHashMap<&str, Vec<u32>> = FxHashMap::default();
        let mut names = Vec::new();
        for stmt in suite {
            names.clear();
            unconditional_bindings(stmt, &mut names);
            for name in &names {
                rebinds
                    .entry(name)
                    .or_default()
                    .push(stmt.range().start().to_u32());
            }
        }
        for imp in self.imports.iter_mut().filter(|i| i.scope == ScopeId(0)) {
            imp.rebound_at = rebinds
                .get(imp.bound_name.as_str())
                .and_then(|starts| starts.iter().copied().find(|&s| s > imp.span.end));
        }
    }

    /// Whether PEP 810 allows `lazy` on an import statement at the current point.
    fn lazy_allowed_here(&self) -> bool {
        self.cur_scope_id() == ScopeId(0) && self.try_parts.is_empty()
    }

    /// What a listing in `__lazy_modules__` does to an import statement at the current point
    /// (lazy already when `is_lazy`). CPython checks the list only for imports in the module
    /// body, outside the body and the `except` clauses of a `try` statement (checked on
    /// CPython 3.15).
    fn lazy_listing_here(&self, is_lazy: bool) -> LazyListing {
        if is_lazy || self.cur_scope_id() != ScopeId(0) {
            return LazyListing::Never;
        }
        match self.try_parts.as_slice() {
            [] => LazyListing::Applies,
            parts if parts.iter().all(|p| *p == TryPart::BodyOrHandler) => LazyListing::Never,
            _ => LazyListing::Open,
        }
    }

    /// PEP 810 (3.15+): the module body's `__lazy_modules__` makes the imports of the modules
    /// it lists lazy, when they run after it is bound. heki reads it only when the module body
    /// binds it once, at its top level, to a list, tuple, or set of string literals, and
    /// nothing else in the module reads, binds, or deletes it (`__lazy_modules__.append(...)`
    /// changes it). An import is listed by its full module name (`import a.b` by `a.b`, `from
    /// a.b import c` by `a.b`; a relative import by the absolute name it resolves to, which
    /// needs the module's [`ModuleIdentity`]). The list may also be a `frozenset`, `set`,
    /// `tuple` or `list` call on such a display, and its strings f-strings and `+` of
    /// literals and the module's `__name__`, `__package__` and `__spec__.parent`. Whatever
    /// heki cannot read leaves the import's laziness open. So does a listing for a target
    /// below 3.15: Python ignores the list before 3.15, and the code may still run on 3.15,
    /// which is what the list is for.
    fn mark_lazy_modules(&mut self, suite: &[Stmt], identity: Option<ModuleIdentity<'_>>) {
        const NAME: &str = LAZY_MODULES;
        let bindings = self.scopes[0].lazy_modules_bindings;
        let mentioned = (self.scopes.iter())
            .any(|sc| sc.raw_read_set.contains(NAME) || sc.global_decls.contains(NAME));
        if bindings == 0 && !mentioned {
            return;
        }
        let is_name = |target: &Expr| matches!(target, Expr::Name(n) if n.id.as_str() == NAME);
        // A nested scope declaring a name `global` and binding it rebinds the module's.
        let globals = ModuleGlobals::of(&self.scopes, self.has_star_import);
        let bound = |n: &str| globals.bound.contains(n);
        // A project whose root is a package names its modules without it, so no real package
        // name is known there.
        let known = identity.filter(|i| !i.root_is_package);
        let package = known.map(|i| match (i.is_package, i.name.rsplit_once('.')) {
            (true, _) => i.name.to_owned(),
            (false, Some((parent, _))) => parent.to_owned(),
            (false, None) => String::new(),
        });
        let names = LazyNames {
            package: package.filter(|_| !bound("__package__") && !bound("__spec__")),
            // `python -m pkg.mod` and a `__main__` module run under the name `__main__`.
            name: (known.filter(|i| i.name.rsplit('.').next() != Some("__main__")))
                .map(|i| i.name.to_owned())
                .filter(|_| !bound("__name__")),
            builtins: !self.has_star_import
                && !["frozenset", "set", "tuple", "list"]
                    .iter()
                    .any(|n| bound(n)),
        };
        // An annotated assignment binds it too (`__lazy_modules__: list[str] = [...]`); an
        // annotation without a value binds nothing.
        let assigned = suite.iter().find_map(|stmt| {
            let value = match stmt {
                Stmt::Assign(a) if matches!(a.targets.as_slice(), [t] if is_name(t)) => &a.value,
                Stmt::AnnAssign(a) if is_name(&a.target) => a.value.as_ref()?,
                _ => return None,
            };
            Some((stmt.range().end().to_u32(), string_literals(value, &names)))
        });
        // The listed names and where the list starts to apply; `None`: a list heki cannot read.
        let list = match assigned {
            Some((after, Some(names))) if bindings == 1 && !mentioned => Some((after, names)),
            _ => None,
        };
        for (imp, listing) in self.imports.iter_mut().zip(&self.lazy_listing) {
            if *listing == LazyListing::Never {
                continue;
            }
            let Some((after, listed_names)) = &list else {
                imp.lazy_open = true;
                continue;
            };
            if imp.span.start < *after {
                continue;
            }
            let module = if imp.is_from {
                imp.module.as_deref()
            } else {
                Some(imp.imported_name.as_str())
            };
            let resolved = if imp.level == 0 {
                module.map(str::to_owned)
            } else {
                // Relative: the resolved name, or open when it is not known (no identity, a
                // root package, a level climbing past the top).
                let Some(id) = known else {
                    imp.lazy_open = true;
                    continue;
                };
                let Some(m) =
                    resolve_relative_module(id.name, id.is_package, imp.level, module, false)
                else {
                    imp.lazy_open = true;
                    continue;
                };
                Some(m)
            };
            let listed = resolved.is_some_and(|m| listed_names.contains(&m));
            match listing {
                LazyListing::Applies if self.profile.pep810_lazy_imports => imp.is_lazy |= listed,
                _ => imp.lazy_open |= listed,
            }
        }
    }

    /// Record what a module-scope statement binds `name` to, for the `TYPE_CHECKING` guards
    /// later statements test.
    fn note_guard_binding(&mut self, name: &str, binding: GuardBinding) {
        if self.cur_scope_id() != ScopeId(0) {
            return;
        }
        self.type_checking_names.remove(name);
        self.imported_names.remove(name);
        match binding {
            GuardBinding::TypeChecking => {
                self.type_checking_names.insert(name.to_owned());
            }
            GuardBinding::Import => {
                self.imported_names.insert(name.to_owned());
            }
            GuardBinding::Other => {}
        }
    }

    /// The value an `if` test has when the program runs, when it is a `TYPE_CHECKING` guard:
    /// `TYPE_CHECKING` is false, `not TYPE_CHECKING` true.
    fn runtime_guard_value(&self, test: &Expr) -> Option<bool> {
        match test {
            Expr::Name(n) => self
                .type_checking_names
                .contains(n.id.as_str())
                .then_some(false),
            Expr::Attribute(a) => (a.attr.as_str() == "TYPE_CHECKING"
                && matches!(a.value.as_ref(), Expr::Name(m) if self.imported_names.contains(m.id.as_str())))
            .then_some(false),
            Expr::UnaryOp(u) if u.op == ast::UnaryOp::Not => {
                self.runtime_guard_value(&u.operand).map(|v| !v)
            }
            _ => None,
        }
    }

    /// The names an assignment binds, for [`Self::note_guard_binding`]: `TYPE_CHECKING = False`
    /// holds the guard's run-time value.
    fn note_assignment_guards(&mut self, target: &Expr, value: Option<&Expr>) {
        match target {
            Expr::Name(n) => {
                let false_flag = n.id.as_str() == "TYPE_CHECKING"
                    && matches!(value, Some(Expr::BooleanLiteral(b)) if !b.value);
                let binding = if false_flag {
                    GuardBinding::TypeChecking
                } else {
                    GuardBinding::Other
                };
                self.note_guard_binding(n.id.as_str(), binding);
            }
            Expr::Tuple(t) => t
                .elts
                .iter()
                .for_each(|e| self.note_assignment_guards(e, None)),
            Expr::List(l) => l
                .elts
                .iter()
                .for_each(|e| self.note_assignment_guards(e, None)),
            Expr::Starred(st) => self.note_assignment_guards(&st.value, None),
            _ => {}
        }
    }

    fn visit_suite(&mut self, suite: &[Stmt]) {
        for stmt in suite {
            self.visit_stmt(stmt);
        }
    }

    /// The annotation of a variable annotation statement (`x: T`) of the current block.
    fn visit_variable_annotation(&mut self, annotation: &Expr) {
        if self.has_future_annotations {
            return;
        }
        if !self.profile.pep649_deferred_annotations {
            // Evaluated in place in module and class bodies; a function's are never evaluated,
            // but CPython's symtable still records their names.
            self.visit_expr(annotation);
            return;
        }
        // PEP 649: the block's annotations share one `__annotate__` scope, opened at its first
        // annotation (wherever it is nested in the block's statements).
        let block = self.cur_scope_id();
        let annotate = match self.scopes[block.0 as usize].annotation_scope {
            Some(id) => id,
            None => {
                let line = self.lines.line(annotation.range().start().to_u32());
                let id = self.push_scope(ScopeKind::Annotation, "__annotate__".to_string(), line);
                self.pop_scope();
                let block_kind = self.scopes[block.0 as usize].kind;
                // A function's annotations are never evaluated: the names they read directly
                // are no references (CPython 3.14 `ste_in_unevaluated_annotation`).
                self.scopes[id.0 as usize].unevaluated = block_kind == ScopeKind::Function;
                self.scopes[block.0 as usize].annotation_scope = Some(id);
                id
            }
        };
        self.scope_stack.push(annotate);
        self.visit_expr(annotation);
        self.scope_stack.pop();
    }

    /// `x: T` binds `x` even without a value (an unassigned local in a function); a
    /// parenthesized `(x): T` binds it only when it assigns a value. An attribute or subscript
    /// target evaluates its object.
    fn visit_ann_assign_target(&mut self, aa: &ast::StmtAnnAssign) {
        match aa.target.as_ref() {
            Expr::Name(n) => {
                if aa.simple || aa.value.is_some() {
                    self.cur_scope_mut().add_binding(
                        n.id.as_str(),
                        Span::from(n.range),
                        false,
                        false,
                    );
                }
            }
            target => self.visit_expr(target),
        }
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::FunctionDef(func) => self.visit_function_def(func),
            Stmt::ClassDef(cls) => self.visit_class_def(cls),
            Stmt::TypeAlias(ta) => {
                // The parser always produces a plain name for `type X = ...`.
                if let Expr::Name(name) = ta.name.as_ref() {
                    self.visit_type_alias(ta, name);
                }
            }
            Stmt::Return(ret) => {
                if let Some(v) = &ret.value {
                    self.visit_expr(v);
                }
            }
            Stmt::Delete(del) => {
                for t in &del.targets {
                    self.visit_expr(t);
                }
            }
            Stmt::Assign(assign) => {
                for t in &assign.targets {
                    self.visit_expr(t);
                    self.note_assignment_guards(t, Some(&assign.value));
                }
                self.visit_expr(&assign.value);
            }
            Stmt::AugAssign(aug) => {
                // CPython symtable marks `Name += ...` as assigned without adding a separate read flag.
                if let Expr::Name(n) = aug.target.as_ref() {
                    self.cur_scope_mut().add_binding(
                        n.id.as_str(),
                        Span::from(n.range),
                        false,
                        false,
                    );
                } else {
                    self.visit_expr(&aug.target);
                }
                self.visit_expr(&aug.value);
            }
            Stmt::AnnAssign(aa) => {
                self.visit_ann_assign_target(aa);
                if aa.value.is_some() {
                    self.note_assignment_guards(&aa.target, aa.value.as_deref());
                }
                self.visit_variable_annotation(&aa.annotation);
                if let Some(val) = &aa.value {
                    self.visit_expr(val);
                }
            }
            Stmt::For(f) => {
                self.visit_expr(&f.iter);
                self.visit_expr(&f.target);
                self.visit_suite(&f.body);
                self.visit_suite(&f.orelse);
            }
            Stmt::While(w) => {
                self.visit_expr(&w.test);
                self.visit_suite(&w.body);
                self.visit_suite(&w.orelse);
            }
            Stmt::If(if_stmt) => {
                let prev_tc = self.in_type_checking;
                // A clause runs only when every earlier test is false: after `not TYPE_CHECKING`
                // (true at run time) no later clause does.
                let mut reached_at_runtime = true;
                let clauses = std::iter::once((Some(&*if_stmt.test), &if_stmt.body)).chain(
                    if_stmt
                        .elif_else_clauses
                        .iter()
                        .map(|c| (c.test.as_ref(), &c.body)),
                );
                for (test, body) in clauses {
                    let value = test.and_then(|t| {
                        self.visit_expr(t);
                        self.runtime_guard_value(t)
                    });
                    self.in_type_checking = prev_tc || !reached_at_runtime || value == Some(false);
                    // A suite is never empty.
                    let range = body.first().zip(body.last()).map_or_else(
                        heki_ast::TextRange::default,
                        |(first, last)| {
                            heki_ast::TextRange::new(first.range().start(), last.range().end())
                        },
                    );
                    let span = Span::from(range);
                    // A main guard inside another adds nothing.
                    if test.is_some_and(is_main_guard)
                        && !self
                            .guards
                            .iter()
                            .rev()
                            .find(|g| g.kind == GuardKind::MainGuard)
                            .is_some_and(|g| g.span.end > span.start)
                    {
                        self.guards.push(Guard {
                            kind: GuardKind::MainGuard,
                            span,
                        });
                    }
                    if self.in_type_checking && !prev_tc {
                        self.guards.push(Guard {
                            kind: GuardKind::TypeChecking,
                            span,
                        });
                    }
                    self.visit_suite(body);
                    if value == Some(true) {
                        reached_at_runtime = false;
                    }
                }
                self.in_type_checking = prev_tc;
            }
            Stmt::With(w) => {
                for item in &w.items {
                    self.visit_expr(&item.context_expr);
                    if let Some(opt) = &item.optional_vars {
                        self.visit_expr(opt);
                    }
                }
                self.visit_suite(&w.body);
            }
            Stmt::Match(m) => {
                self.visit_expr(&m.subject);
                for case in &m.cases {
                    self.visit_pattern(&case.pattern);
                    if let Some(guard) = &case.guard {
                        self.visit_expr(guard);
                    }
                    self.visit_suite(&case.body);
                }
            }
            Stmt::Raise(r) => {
                if let Some(exc) = &r.exc {
                    self.visit_expr(exc);
                }
                if let Some(cause) = &r.cause {
                    self.visit_expr(cause);
                }
            }
            Stmt::Try(t) => {
                self.try_parts.push(TryPart::BodyOrHandler);
                self.visit_suite(&t.body);
                for h in &t.handlers {
                    let ast::ExceptHandler::ExceptHandler(eh) = h;
                    if let Some(ty) = &eh.type_ {
                        self.visit_expr(ty);
                    }
                    if let Some(name) = &eh.name {
                        self.cur_scope_mut().add_binding(
                            name.as_str(),
                            Span::from(name.range),
                            false,
                            false,
                        );
                    }
                    self.visit_suite(&eh.body);
                }
                self.try_parts.pop();
                self.try_parts.push(TryPart::ElseOrFinally);
                self.visit_suite(&t.orelse);
                self.visit_suite(&t.finalbody);
                self.try_parts.pop();
            }
            Stmt::Assert(a) => {
                self.visit_expr(&a.test);
                if let Some(msg) = &a.msg {
                    self.visit_expr(msg);
                }
            }
            Stmt::Import(imp) => {
                let scope = self.cur_scope_id();
                for alias in &imp.names {
                    let bound = alias
                        .asname
                        .as_ref()
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| alias.name.split('.').next().unwrap_or("").to_string());
                    self.cur_scope_mut().add_binding(
                        &bound,
                        Span::from(alias.range),
                        false,
                        imp.is_lazy,
                    );
                    self.note_guard_binding(&bound, GuardBinding::Import);
                    self.imports.push(ModuleImport {
                        scope,
                        module: None,
                        imported_name: alias.name.to_string(),
                        bound_name: bound,
                        has_alias: alias.asname.is_some(),
                        level: 0,
                        is_from: false,
                        is_lazy: imp.is_lazy,
                        in_type_checking: self.in_type_checking,
                        rebound_at: None,
                        lazy_open: false,
                        lazy_allowed: self.lazy_allowed_here(),
                        span: Span::from(alias.range),
                    });
                    self.lazy_listing.push(self.lazy_listing_here(imp.is_lazy));
                }
            }
            Stmt::ImportFrom(imp) => {
                let scope = self.cur_scope_id();
                let module = imp.module.as_ref().map(|m| m.to_string());
                for alias in &imp.names {
                    if alias.name.as_str() == "*" {
                        self.has_star_import = true;
                        self.star_imports.push(StarImport {
                            module: module.clone(),
                            level: imp.level,
                            span: Span::from(imp.range),
                            in_type_checking: self.in_type_checking,
                        });
                        continue;
                    }
                    let bound = alias
                        .asname
                        .as_ref()
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| alias.name.to_string());
                    self.cur_scope_mut().add_binding(
                        &bound,
                        Span::from(alias.range),
                        false,
                        imp.is_lazy,
                    );
                    let binding = if alias.name.as_str() == "TYPE_CHECKING" {
                        GuardBinding::TypeChecking
                    } else {
                        GuardBinding::Import
                    };
                    self.note_guard_binding(&bound, binding);
                    self.imports.push(ModuleImport {
                        scope,
                        module: module.clone(),
                        imported_name: alias.name.to_string(),
                        bound_name: bound,
                        has_alias: alias.asname.is_some(),
                        level: imp.level,
                        is_from: true,
                        is_lazy: imp.is_lazy,
                        in_type_checking: self.in_type_checking,
                        rebound_at: None,
                        lazy_open: false,
                        lazy_allowed: self.lazy_allowed_here(),
                        span: Span::from(alias.range),
                    });
                    self.lazy_listing.push(self.lazy_listing_here(imp.is_lazy));
                }
            }
            Stmt::Global(g) => {
                for name in &g.names {
                    self.cur_scope_mut().add_global(name.as_str());
                }
            }
            Stmt::Nonlocal(nl) => {
                for name in &nl.names {
                    self.cur_scope_mut().add_nonlocal(name.as_str());
                }
            }
            Stmt::Expr(e) => self.visit_expr(&e.value),
            Stmt::Pass(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::IpyEscapeCommand(_) => {}
        }
    }

    /// Line of the `def` / `async def` / `class` keyword, CPython's line of the definition:
    /// a decorated statement's range starts at its first decorator.
    fn definition_line(&self, stmt: heki_ast::TextRange, decorators: &[ast::Decorator]) -> u32 {
        let start = decorators.last().map_or(stmt.start().to_usize(), |d| {
            skip_trivia(self.source, d.range().end().to_usize())
        });
        self.lines.line(start as u32)
    }

    fn visit_function_def(&mut self, func: &ast::StmtFunctionDef) {
        let line = self.definition_line(func.range, &func.decorator_list);
        // Decorators and defaults are evaluated in the enclosing scope.
        for dec in &func.decorator_list {
            self.visit_expr(&dec.expression);
        }
        self.visit_param_defaults(&func.parameters);
        self.bind_function_name(func);
        let qualname = self.child_qualname(func.name.as_str());
        let has_type_params =
            self.push_type_params_scope(func.type_params.as_deref(), func.name.as_str(), line);
        self.visit_signature_annotations(func, line);
        self.visit_function_body(func, qualname, line);
        if has_type_params {
            self.pop_scope();
        }
    }

    /// In the enclosing scope; a function a class body defines directly is also one of the
    /// class's methods (CHA), unless the body declares its name `global`.
    fn bind_function_name(&mut self, func: &ast::StmtFunctionDef) {
        self.cur_scope_mut().add_binding(
            func.name.as_str(),
            Span::from(func.name.range),
            false,
            false,
        );
        self.note_guard_binding(func.name.as_str(), GuardBinding::Other);
        if let Some(cid) = self.cur_class_body()
            && !self.binds_global(func.name.as_str())
        {
            let member = self.cur_scope_mut().mangle(func.name.as_str());
            self.classes[cid.0 as usize].methods.push(member);
        }
    }

    /// Opens the PEP 695 type-parameter scope of a definition that declares type parameters,
    /// left open for the caller to pop: whether it opened one.
    fn push_type_params_scope(
        &mut self,
        type_params: Option<&ast::TypeParams>,
        name: &str,
        line: u32,
    ) -> bool {
        let has_type_params = type_params.is_some_and(|tp| !tp.type_params.is_empty());
        if let Some(tp) = type_params
            && !tp.type_params.is_empty()
        {
            self.push_scope(ScopeKind::TypeParameters, name.to_string(), line);
            self.bind_type_params(tp);
        }
        has_type_params
    }

    fn visit_signature_annotations(&mut self, func: &ast::StmtFunctionDef, line: u32) {
        let func_anns = collect_func_annotations(func);
        if !self.has_future_annotations {
            if self.profile.pep649_deferred_annotations {
                // CPython 3.14+ (PEP 649) always opens a sibling `__annotate__` scope for `def`
                // whenever `from __future__ import annotations` is not active.
                self.push_scope(ScopeKind::Annotation, "__annotate__".to_string(), line);
                for ann in func_anns {
                    self.visit_expr(ann);
                }
                self.pop_scope();
            } else {
                for ann in func_anns {
                    self.visit_expr(ann);
                }
            }
        }
    }

    fn visit_function_body(&mut self, func: &ast::StmtFunctionDef, qualname: String, line: u32) {
        self.push_scope(ScopeKind::Function, func.name.to_string(), line);
        self.bind_parameters(&func.parameters);
        self.qualnames.push((qualname, true));
        self.visit_suite(&func.body);
        self.qualnames.pop();
        self.pop_scope();
    }

    fn visit_class_def(&mut self, cls: &ast::StmtClassDef) {
        let line = self.definition_line(cls.range, &cls.decorator_list);
        let parent_class = self
            .cur_class_body()
            .filter(|_| !self.binds_global(cls.name.as_str()));
        let qualname = self.child_qualname(cls.name.as_str());
        for dec in &cls.decorator_list {
            self.visit_expr(&dec.expression);
        }
        self.cur_scope_mut().add_binding(
            cls.name.as_str(),
            Span::from(cls.name.range),
            false,
            false,
        );
        self.note_guard_binding(cls.name.as_str(), GuardBinding::Other);

        let has_type_params =
            self.push_type_params_scope(cls.type_params.as_deref(), cls.name.as_str(), line);

        let mut bases = Vec::new();
        let mut base_type_args = Vec::new();
        let mut keywords = Vec::new();
        if let Some(args) = &cls.arguments {
            for arg in &args.args {
                if let Some(names) = subscript_names(arg) {
                    base_type_args.push((bases.len(), names));
                }
                bases.push(expr_dotted_name(arg));
                self.visit_expr(arg);
            }
            for kw in &args.keywords {
                let text = |e: &Expr| self.source[e.range()].to_owned();
                match (&kw.arg, string_keyed_entries(&kw.value)) {
                    (Some(name), _) => keywords.push((name.to_string(), text(&kw.value))),
                    (None, Some(entries)) => {
                        keywords.extend(entries.into_iter().map(|(k, v)| (k.to_owned(), text(v))))
                    }
                    (None, None) => keywords.push(("**".to_owned(), text(&kw.value))),
                }
                self.visit_expr(&kw.value);
            }
        }

        let class_id = ClassId(self.classes.len() as u32);

        self.class_stack.push((class_id, cls.name.to_string()));
        let scope = self.push_scope(ScopeKind::Class, cls.name.to_string(), line);
        self.qualnames.push((qualname.clone(), false));
        self.classes.push(ClassInfo {
            id: class_id,
            scope,
            name: cls.name.to_string(),
            qualname,
            parent_class,
            bases,
            base_type_args,
            type_params: type_param_names(cls.type_params.as_deref()),
            keywords,
            methods: Vec::new(),
            span: Span::from(cls.range),
        });
        self.visit_suite(&cls.body);
        self.qualnames.pop();
        self.pop_scope();
        self.class_stack.pop();

        if has_type_params {
            self.pop_scope();
        }
    }

    fn visit_type_alias(&mut self, ta: &ast::StmtTypeAlias, name: &ast::ExprName) {
        let line = self.lines.line(ta.range.start().to_u32());
        self.cur_scope_mut()
            .add_binding(name.id.as_str(), Span::from(name.range), false, false);
        let alias_name = name.id.to_string();

        let has_type_params =
            self.push_type_params_scope(ta.type_params.as_deref(), &alias_name, line);
        self.push_scope(ScopeKind::TypeAlias, alias_name, line);
        self.visit_expr(&ta.value);
        self.pop_scope();
        if has_type_params {
            self.pop_scope();
        }
    }

    fn bind_type_params(&mut self, tp: &ast::TypeParams) {
        for param in &tp.type_params {
            let (name, bound, default) = match param {
                TypeParam::TypeVar(tv) => (&tv.name, tv.bound.as_deref(), tv.default.as_deref()),
                TypeParam::TypeVarTuple(tvt) => (&tvt.name, None, tvt.default.as_deref()),
                TypeParam::ParamSpec(ps) => (&ps.name, None, ps.default.as_deref()),
            };
            self.cur_scope_mut()
                .add_binding(name.as_str(), Span::from(name.range), false, false);
            // The bound (or constraints) and the default are evaluated lazily, each in its own
            // scope named after the parameter.
            for lazy in [bound, default].into_iter().flatten() {
                let line = self.lines.line(param.range().start().to_u32());
                self.push_scope(ScopeKind::TypeVariable, name.to_string(), line);
                self.visit_expr(lazy);
                self.pop_scope();
            }
        }
    }

    fn visit_param_defaults(&mut self, params: &ast::Parameters) {
        for p in params
            .posonlyargs
            .iter()
            .chain(params.args.iter())
            .chain(params.kwonlyargs.iter())
        {
            if let Some(def) = &p.default {
                self.visit_expr(def);
            }
        }
    }

    fn bind_parameters(&mut self, params: &ast::Parameters) {
        for p in params
            .posonlyargs
            .iter()
            .chain(params.args.iter())
            .chain(params.kwonlyargs.iter())
        {
            self.cur_scope_mut().add_binding(
                p.parameter.name.as_str(),
                Span::from(p.parameter.name.range),
                true,
                false,
            );
        }
        if let Some(v) = &params.vararg {
            self.cur_scope_mut().add_binding(
                v.name.as_str(),
                Span::from(v.name.range),
                true,
                false,
            );
        }
        if let Some(k) = &params.kwarg {
            self.cur_scope_mut().add_binding(
                k.name.as_str(),
                Span::from(k.name.range),
                true,
                false,
            );
        }
    }

    fn visit_comprehension(
        &mut self,
        name: &str,
        range: heki_ast::TextRange,
        generators: &[ast::Comprehension],
        inlined: bool,
        visit_elts: impl FnOnce(&mut Self),
    ) {
        if let Some(first) = generators.first() {
            self.visit_expr(&first.iter);
        }
        if inlined {
            let region = self.comp_regions.len();
            self.comp_regions.push(FxHashSet::default());
            self.cur_scope_mut().open_comp_regions.push(region);
            for (idx, g) in generators.iter().enumerate() {
                if idx > 0 {
                    self.visit_expr(&g.iter);
                }
                self.visit_expr(&g.target);
                for cond in &g.ifs {
                    self.visit_expr(cond);
                }
            }
            visit_elts(self);
            self.cur_scope_mut().open_comp_regions.pop();
        } else {
            let line = self.lines.line(range.start().to_u32());
            self.push_scope(ScopeKind::Comprehension, name.to_string(), line);
            for (idx, g) in generators.iter().enumerate() {
                if idx > 0 {
                    self.visit_expr(&g.iter);
                }
                self.visit_expr(&g.target);
                for cond in &g.ifs {
                    self.visit_expr(cond);
                }
            }
            visit_elts(self);
            self.pop_scope();
        }
    }

    fn visit_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::MatchValue(mv) => self.visit_expr(&mv.value),
            Pattern::MatchSingleton(_) => {}
            Pattern::MatchSequence(ms) => {
                for p in &ms.patterns {
                    self.visit_pattern(p);
                }
            }
            Pattern::MatchMapping(mm) => {
                for (k, _) in mm.key_pattern_pairs() {
                    self.visit_expr(k);
                }
                for (_, p) in mm.key_pattern_pairs() {
                    self.visit_pattern(p);
                }
                if let Some(rest) = mm.rest() {
                    self.cur_scope_mut().add_binding(
                        rest.as_str(),
                        Span::from(rest.range),
                        false,
                        false,
                    );
                }
            }
            Pattern::MatchClass(mc) => {
                self.visit_expr(&mc.cls);
                for item in &mc.arguments.items {
                    self.visit_pattern(item.pattern());
                }
            }
            Pattern::MatchStar(ms) => {
                if let Some(name) = &ms.name {
                    self.cur_scope_mut().add_binding(
                        name.as_str(),
                        Span::from(name.range),
                        false,
                        false,
                    );
                }
            }
            Pattern::MatchAs(ma) => {
                if let Some(p) = &ma.pattern {
                    self.visit_pattern(p);
                }
                if let Some(name) = &ma.name {
                    self.cur_scope_mut().add_binding(
                        name.as_str(),
                        Span::from(name.range),
                        false,
                        false,
                    );
                }
            }
            Pattern::MatchOr(mo) => {
                for p in &mo.patterns {
                    self.visit_pattern(p);
                }
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Name(n) => match n.ctx {
                ExprContext::Store | ExprContext::Del => {
                    let sid = self.cur_scope_id().0 as usize;
                    let sc = &mut self.scopes[sid];
                    match sc.open_comp_regions.last() {
                        Some(&region) => {
                            let name = sc.mangle(n.id.as_str());
                            if sc.kind == ScopeKind::Class {
                                sc.class_comp_bindings.insert(name.clone());
                            }
                            self.comp_regions[region].insert(name.clone());
                            sc.add_comp_target_binding(name, Span::from(n.range));
                        }
                        None => sc.add_binding(n.id.as_str(), Span::from(n.range), false, false),
                    }
                }
                ExprContext::Load | ExprContext::Invalid => {
                    let sc = self.cur_scope_mut();
                    let in_ic = sc.in_inlined_comp();
                    let in_cc = in_ic && sc.kind == ScopeKind::Class;
                    sc.add_read(n.id.as_str(), in_ic, in_cc);
                }
            },
            Expr::Named(named) => {
                self.visit_expr(&named.value);
                // The target is always a name (`InvalidNamedAssignmentTarget`).
                if let Expr::Name(n) = named.target.as_ref() {
                    self.bind_walrus_target(n);
                }
            }
            Expr::Lambda(lam) => {
                if let Some(params) = &lam.parameters {
                    self.visit_param_defaults(params);
                }
                let line = self.lines.line(lam.range.start().to_u32());
                self.push_scope(ScopeKind::Function, "<lambda>".to_string(), line);
                if let Some(params) = &lam.parameters {
                    self.bind_parameters(params);
                }
                self.visit_expr(&lam.body);
                self.pop_scope();
            }
            Expr::ListComp(lc) => {
                let inlined = self.inlines_comprehensions();
                self.visit_comprehension("<listcomp>", lc.range, &lc.generators, inlined, |a| {
                    a.visit_expr(&lc.elt);
                });
            }
            Expr::SetComp(sc) => {
                let inlined = self.inlines_comprehensions();
                self.visit_comprehension("<setcomp>", sc.range, &sc.generators, inlined, |a| {
                    a.visit_expr(&sc.elt);
                });
            }
            Expr::DictComp(dc) => {
                let inlined = self.inlines_comprehensions();
                self.visit_comprehension("<dictcomp>", dc.range, &dc.generators, inlined, |a| {
                    if let Some(k) = &dc.key {
                        a.visit_expr(k);
                    }
                    a.visit_expr(&dc.value);
                });
            }
            Expr::Generator(gen_expr) => {
                // Generator expressions ALWAYS create their own scope (even on 3.12+ PEP 709).
                self.visit_comprehension(
                    "<genexpr>",
                    gen_expr.range,
                    &gen_expr.generators,
                    false,
                    |a| {
                        a.visit_expr(&gen_expr.elt);
                    },
                );
            }
            Expr::BoolOp(b) => {
                for v in &b.values {
                    self.visit_expr(v);
                }
            }
            Expr::BinOp(b) => {
                self.visit_expr(&b.left);
                self.visit_expr(&b.right);
            }
            Expr::UnaryOp(u) => self.visit_expr(&u.operand),
            Expr::If(i) => {
                self.visit_expr(&i.test);
                self.visit_expr(&i.body);
                self.visit_expr(&i.orelse);
            }
            Expr::Dict(d) => {
                for item in &d.items {
                    if let Some(k) = &item.key {
                        self.visit_expr(k);
                    }
                    self.visit_expr(&item.value);
                }
            }
            Expr::Set(s) => {
                for e in &s.elts {
                    self.visit_expr(e);
                }
            }
            Expr::List(l) => {
                for e in &l.elts {
                    self.visit_expr(e);
                }
            }
            Expr::Tuple(t) => {
                for e in &t.elts {
                    self.visit_expr(e);
                }
            }
            Expr::Await(a) => self.visit_expr(&a.value),
            Expr::Yield(y) => {
                if let Some(v) = &y.value {
                    self.visit_expr(v);
                }
            }
            Expr::YieldFrom(y) => self.visit_expr(&y.value),
            Expr::Compare(c) => {
                for operand in &c.operands {
                    self.visit_expr(operand);
                }
            }
            Expr::Call(c) => {
                self.visit_expr(&c.func);
                for arg in &c.arguments.args {
                    self.visit_expr(arg);
                }
                for kw in &c.arguments.keywords {
                    self.visit_expr(&kw.value);
                }
            }
            Expr::FString(_) | Expr::TString(_) => {
                for field in heki_ast::interpolated_expressions(expr) {
                    self.visit_expr(field);
                }
            }
            Expr::Attribute(a) => self.visit_expr(&a.value),
            Expr::Subscript(s) => {
                self.visit_expr(&s.value);
                self.visit_expr(&s.slice);
            }
            Expr::Starred(s) => self.visit_expr(&s.value),
            Expr::Slice(s) => {
                if let Some(l) = &s.lower {
                    self.visit_expr(l);
                }
                if let Some(u) = &s.upper {
                    self.visit_expr(u);
                }
                if let Some(st) = &s.step {
                    self.visit_expr(st);
                }
            }
            Expr::StringLiteral(_)
            | Expr::BytesLiteral(_)
            | Expr::NumberLiteral(_)
            | Expr::BooleanLiteral(_)
            | Expr::NoneLiteral(_)
            | Expr::EllipsisLiteral(_)
            | Expr::IpyEscapeCommand(_) => {}
        }
    }

    fn resolve_all(self) -> SemanticModel {
        let module_globals = ModuleGlobals::of(&self.scopes, self.has_star_import);
        let resolver = Resolver {
            scopes: &self.scopes,
            comp_regions: &self.comp_regions,
            module_globals,
        };

        let scopes = self
            .scopes
            .iter()
            .map(|sc| {
                let (mut bindings, comp_locals) = sc.bindings_with_comp_locals();
                let (reads, inlined_comp_only_reads) = resolver.resolve_reads(sc, &comp_locals);
                bindings.sort_by(|a, b| a.name.cmp(&b.name));
                // A scope that sees a class's names reads a name the class declares `global`
                // as declared `global` itself (CPython's explicit global scope).
                let mut global_decls = sorted(&sc.global_decls);
                if let Some(class) = visible_class(&self.scopes, sc.id) {
                    global_decls.extend(
                        (reads.iter().map(|r| &r.0))
                            .filter(|n| {
                                class.global_decls.contains(*n) && !sc.bound_names.contains(*n)
                            })
                            .cloned(),
                    );
                    global_decls.sort();
                }
                Scope {
                    id: sc.id,
                    parent: sc.parent,
                    kind: sc.kind,
                    name: sc.name.clone(),
                    line: sc.line,
                    bindings,
                    global_decls,
                    nonlocal_decls: sorted(&sc.nonlocal_decls),
                    reads,
                    inlined_comp_only_reads,
                }
            })
            .collect();

        SemanticModel {
            has_future_annotations: self.has_future_annotations,
            scopes,
            imports: self.imports,
            classes: self.classes,
            star_imports: self.star_imports,
            guards: sorted_guards(self.guards),
            top_level: TopLevel::default(),
        }
    }
}

/// `guards` ordered by kind, then by position ([`SemanticModel::guards`]).
fn sorted_guards(mut guards: Vec<Guard>) -> Vec<Guard> {
    guards.sort_by_key(|g| (g.kind, g.span.start));
    guards
}

/// `__name__ == "__main__"`, either way round: true only when the module runs as a script.
fn is_main_guard(test: &Expr) -> bool {
    let Expr::Compare(compare) = test else {
        return false;
    };
    let is_name = |e: &Expr| matches!(e, Expr::Name(n) if n.id.as_str() == "__name__");
    let is_main = |e: &Expr| matches!(e, Expr::StringLiteral(s) if s.value.to_str() == "__main__");
    match (&*compare.ops, &*compare.operands) {
        ([ast::CmpOp::Eq], [left, right]) => {
            (is_name(left) && is_main(right)) || (is_main(left) && is_name(right))
        }
        _ => false,
    }
}

/// The names a module's globals may hold, for telling a module global from a builtin.
struct ModuleGlobals {
    bound: FxHashSet<String>,
    /// `from m import *` binds names no static view lists: no read is known to be a builtin.
    star_import: bool,
}

impl ModuleGlobals {
    /// Module-scope bindings plus what nested scopes write into the module: a name declared
    /// `global` and bound there (`global state; state = 1` in a function), and walrus targets
    /// of module-level comprehensions.
    fn of(scopes: &[ScopeBuilder], star_import: bool) -> Self {
        let module = &scopes[0];
        let mut bound = module.bound_names.clone();
        bound.extend(module.module_walrus_globals.iter().cloned());
        for sc in &scopes[1..] {
            bound.extend(
                sc.global_decls
                    .iter()
                    .filter(|n| sc.bound_names.contains(*n))
                    .cloned(),
            );
        }
        Self { bound, star_import }
    }

    fn resolve(&self, name: &str) -> NameResolution {
        if self.star_import || self.bound.contains(name) {
            NameResolution::Global
        } else {
            NameResolution::Builtin
        }
    }
}

/// LEGB resolution of a name read over the finished scope tree.
struct Resolver<'s> {
    scopes: &'s [ScopeBuilder],
    comp_regions: &'s [FxHashSet<String>],
    module_globals: ModuleGlobals,
}

impl Resolver<'_> {
    fn scope(&self, id: ScopeId) -> &ScopeBuilder {
        &self.scopes[id.0 as usize]
    }

    /// The resolution of each name `sc` reads, and the names it reads only inside its PEP 709
    /// inlined comprehensions, both sorted; `comp_locals` are the comprehension targets that
    /// materialized as locals of `sc`.
    fn resolve_reads(
        &self,
        sc: &ScopeBuilder,
        comp_locals: &FxHashSet<String>,
    ) -> (Vec<(String, NameResolution)>, Vec<String>) {
        let mut reads = Vec::new();
        let mut inlined_comp_only_reads = Vec::new();
        for name in &sc.raw_reads {
            let comp_only = sc.in_comp_reads.contains(name) && !sc.non_comp_reads.contains(name);
            // CPython 3.12+ PEP 709: a class-body comprehension does not see the class's own
            // names or declarations, so a name read only there (and not bound by the
            // comprehension itself) resolves past the class. A name the class body also reads
            // outside a comprehension keeps the class's resolution, as CPython's symbol table
            // shows it.
            let past_class = comp_only
                && sc.kind == ScopeKind::Class
                && sc.class_comp_reads.contains(name)
                && !sc.class_comp_bindings.contains(name);
            let res = if comp_locals.contains(name) {
                if sc.kind == ScopeKind::Module {
                    NameResolution::Global
                } else {
                    NameResolution::Local
                }
            } else if past_class {
                self.resolve_enclosing(sc, name)
            } else {
                self.resolve(sc.id, name)
            };
            if comp_only {
                inlined_comp_only_reads.push(name.clone());
            }
            reads.push((name.clone(), res));
        }
        reads.sort_by(|a, b| a.0.cmp(&b.0));
        inlined_comp_only_reads.sort();
        (reads, inlined_comp_only_reads)
    }

    fn resolve(&self, scope_id: ScopeId, name: &str) -> NameResolution {
        let sc = self.scope(scope_id);
        if sc.global_decls.contains(name) {
            return self.module_globals.resolve(name);
        }
        if sc.nonlocal_decls.contains(name) {
            return NameResolution::Enclosing;
        }
        if sc.kind == ScopeKind::Module {
            return self.module_globals.resolve(name);
        }
        if sc.bound_names.contains(name) {
            return NameResolution::Local;
        }
        // A name the class body binds, read by a scope that sees that class's names, is looked
        // up in the class namespace and then in the module's (`__classdict__`): never in a
        // function around the class. A `nonlocal` declaration in the class keeps the
        // enclosing binding.
        if let Some(class) = visible_class(self.scopes, scope_id)
            && (class.global_decls.contains(name)
                || class.bound_names.contains(name) && !class.nonlocal_decls.contains(name))
        {
            return self.module_globals.resolve(name);
        }
        self.resolve_enclosing(sc, name)
    }

    /// The resolution of `name` read in a scope nested in `sc` that does not bind or declare
    /// it: the enclosing function-like scopes, class bodies skipped (Python LEGB rule), then
    /// the module.
    fn resolve_enclosing(&self, sc: &ScopeBuilder, name: &str) -> NameResolution {
        let mut child = sc;
        while let Some(pid) = child.parent {
            let p = self.scope(pid);
            // A target of an inlined comprehension of `p` around `child` is that
            // comprehension's cell, whatever kind of scope `p` is.
            if child
                .enclosing_comp_regions
                .iter()
                .any(|r| self.comp_regions[*r].contains(name))
            {
                return NameResolution::Enclosing;
            }
            match p.kind {
                ScopeKind::Module => break,
                // A class body hides its names from nested scopes but gives them the implicit
                // `__class__` cell (what zero-argument `super()` reads).
                ScopeKind::Class if name == "__class__" => return NameResolution::Enclosing,
                ScopeKind::Class => {}
                ScopeKind::Function
                | ScopeKind::Comprehension
                | ScopeKind::TypeParameters
                | ScopeKind::TypeVariable
                | ScopeKind::TypeAlias
                | ScopeKind::Annotation => {
                    if p.global_decls.contains(name) {
                        return self.module_globals.resolve(name);
                    }
                    if p.nonlocal_decls.contains(name) || p.bound_names.contains(name) {
                        return NameResolution::Enclosing;
                    }
                }
            }
            child = p;
        }

        self.module_globals.resolve(name)
    }
}

/// The class whose names the annotation, type-parameter, type-variable, or type-alias scope
/// `id` sees: the class body it is in, directly or through PEP 695 type-parameter scopes.
fn visible_class(scopes: &[ScopeBuilder], id: ScopeId) -> Option<&ScopeBuilder> {
    let sc = &scopes[id.0 as usize];
    let annotation_scope = matches!(
        sc.kind,
        ScopeKind::Annotation
            | ScopeKind::TypeParameters
            | ScopeKind::TypeVariable
            | ScopeKind::TypeAlias
    );
    let parent = |s: &ScopeBuilder| s.parent.map(|p| &scopes[p.0 as usize]);
    std::iter::successors(parent(sc).filter(|_| annotation_scope), |s| parent(s))
        .find(|s| s.kind != ScopeKind::TypeParameters)
        .filter(|s| s.kind == ScopeKind::Class)
}

/// The offset of the first token at or after `at`: whitespace, line continuations, and
/// comments skipped.
fn skip_trivia(source: &str, mut at: usize) -> usize {
    let bytes = source.as_bytes();
    while let Some(&b) = bytes.get(at) {
        match b {
            b' ' | b'\t' | b'\x0c' | b'\r' | b'\n' | b'\\' => at += 1,
            b'#' => {
                at = bytes[at..]
                    .iter()
                    .position(|&c| c == b'\n' || c == b'\r')
                    .map_or(bytes.len(), |n| at + n);
            }
            _ => break,
        }
    }
    at
}

fn sorted(names: &FxHashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = names.iter().cloned().collect();
    out.sort();
    out
}

fn detect_future_annotations(suite: &[Stmt]) -> bool {
    for stmt in suite {
        match stmt {
            Stmt::Expr(e) if matches!(e.value.as_ref(), Expr::StringLiteral(_)) => continue,
            // `from .__future__ import x` is an ordinary relative import.
            Stmt::ImportFrom(imp)
                if imp.level == 0 && imp.module.as_deref() == Some("__future__") =>
            {
                if imp.names.iter().any(|a| a.name.as_str() == "annotations") {
                    return true;
                }
            }
            _ => break,
        }
    }
    false
}

fn collect_func_annotations(func: &ast::StmtFunctionDef) -> Vec<&Expr> {
    let mut out = Vec::new();
    let p = &func.parameters;
    for arg in p
        .posonlyargs
        .iter()
        .chain(p.args.iter())
        .chain(p.kwonlyargs.iter())
    {
        if let Some(ann) = &arg.parameter.annotation {
            out.push(ann.as_ref());
        }
    }
    if let Some(v) = &p.vararg
        && let Some(ann) = &v.annotation
    {
        out.push(ann.as_ref());
    }
    if let Some(k) = &p.kwarg
        && let Some(ann) = &k.annotation
    {
        out.push(ann.as_ref());
    }
    if let Some(ret) = &func.returns {
        out.push(ret.as_ref());
    }
    out
}

fn expr_dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(n.id.to_string()),
        Expr::Attribute(a) => Some(format!("{}.{}", expr_dotted_name(&a.value)?, a.attr)),
        Expr::Subscript(s) => expr_dotted_name(&s.value),
        _ => None,
    }
}

/// The dotted names a subscript passes (`Generic[K, T]`), none when it passes more than names.
fn subscript_names(expr: &Expr) -> Option<Vec<String>> {
    let passed = &*expr.as_subscript_expr()?.slice;
    // The dotted name of `list[T]` is the one of `list`.
    let name = |e: &Expr| expr_dotted_name(e).filter(|_| !e.is_subscript_expr());
    let names = match passed {
        Expr::Tuple(t) => t.elts.iter().map(name).collect(),
        one => name(one).map(|name| vec![name]),
    };
    names.or_else(|| Some(Vec::new()))
}

/// The names of a type parameter list, by position ([`ClassInfo::type_params`]): those before
/// a `TypeVarTuple`, which takes any number of arguments, so a parameter after it has no
/// position of its own among them.
fn type_param_names(type_params: Option<&ast::TypeParams>) -> Vec<String> {
    let params = type_params.map_or(&[][..], |tp| &tp.type_params[..]);
    (params.iter())
        .take_while(|p| !matches!(p, TypeParam::TypeVarTuple(_)))
        .map(|p| p.name().to_string())
        .collect()
}

/// Build the lexical scope, binding, import, and CHA model for a parsed Python module.
pub fn analyze_module(
    module: &ParsedModule,
    source: &str,
    profile: RuntimeProfile,
) -> SemanticModel {
    analyze_module_as(module, source, profile, None)
}

/// Where a module sits in its project: what relative imports and the module's own
/// `__name__` / `__package__` resolve to.
#[derive(Debug, Clone, Copy)]
pub struct ModuleIdentity<'a> {
    pub name: &'a str,
    pub is_package: bool,
    /// The project root is itself a package, so its modules are named without it.
    pub root_is_package: bool,
}

/// [`analyze_module`] for a module whose place in the project is known. Without it
/// `__lazy_modules__` leaves relative imports and `__name__` / `__package__` entries open.
pub fn analyze_module_as(
    module: &ParsedModule,
    source: &str,
    profile: RuntimeProfile,
    identity: Option<ModuleIdentity<'_>>,
) -> SemanticModel {
    let mut analyzer = Analyzer::new(source, profile, module.suite());
    analyzer.visit_suite(module.suite());
    analyzer.mark_overridden_imports(module.suite());
    analyzer.mark_lazy_modules(module.suite(), identity);
    let mut model = analyzer.resolve_all();
    model.top_level = TopLevel::of(module.suite());
    model
}

/// A project root that is itself a package (it holds an `__init__.py`). heki names its modules
/// below it (`a` for `tools/a.py` of the root `tools`), while the code in it may import them by
/// the name Python gives them (`tools.a`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootPackage {
    /// The package's own dotted name, from the first directory above it that is no package
    /// (`app.tools` for `app/tools/` in the package `app`). `None` where an absolute import
    /// starting with it may mean something else: the standard library, which Python may find
    /// first, or a module of the package named like its first part.
    pub name: Option<String>,
    /// The modules and directories directly in the package, sorted.
    pub modules: Vec<String>,
    /// Those of `modules` whose name the package's `__init__.py` does not bind, sorted: what the
    /// package holds under another name may be no module (`from .cache import cache`).
    pub children: Vec<String>,
}

impl RootPackage {
    /// The module heki takes the package's `__init__.py` for.
    pub const FILE: &'static str = "__init__";

    /// The module of the package that the absolute name `name` gives by the package's own name:
    /// `a.b` for `tools.a.b`. `None` when `name` does not start with it or goes on with no module
    /// of the package: the package itself, or another package of its name (a library).
    pub fn own_module<'n>(&self, name: &'n str) -> Option<&'n str> {
        let module = (name.strip_prefix(self.name.as_deref()?)?).strip_prefix('.')?;
        let first = module.split('.').next().unwrap_or(module);
        listed(&self.modules, first).then_some(module)
    }

    /// The name heki gives the object the absolute name `name` names by the package's own name:
    /// `a.f` for `tools.a.f`, and a name of its `__init__.py` ([`Self::FILE`]) for the package
    /// itself and for one that goes on with no module of it. `None` for any other name.
    pub fn own_object(&self, name: &str) -> Option<String> {
        let rest = name.strip_prefix(self.name.as_deref()?)?;
        (rest.is_empty() || rest.starts_with('.')).then(|| {
            (self.own_module(name)).map_or_else(|| format!("{}{rest}", Self::FILE), str::to_owned)
        })
    }

    /// Whether `from <package> import <name>` takes a module of this package: `package` is its
    /// own name, and `name` one of its [`Self::children`].
    pub fn own_child(&self, package: &str, name: &str) -> bool {
        self.name.as_deref() == Some(package) && listed(&self.children, name)
    }
}

fn listed(sorted: &[String], name: &str) -> bool {
    sorted
        .binary_search_by(|listed| listed.as_str().cmp(name))
        .is_ok()
}

/// Resolve the module part of `from <level dots><module> import ...` inside `current`.
/// A package `__init__` is its own base; a plain module's base is its parent package. `None`
/// when the level climbs past the top-level package, where Python raises `ImportError`; when
/// `root_is_package`, the import root is that package (heki names its modules top-level), and
/// `""` is the root package itself.
pub fn resolve_relative_module(
    current: &str,
    current_is_package: bool,
    level: u32,
    module: Option<&str>,
    root_is_package: bool,
) -> Option<String> {
    if level == 0 {
        return module.map(str::to_owned);
    }
    let mut package: Vec<&str> = current.split('.').collect();
    if !current_is_package {
        package.pop();
    }
    // Each dot after the first climbs one package; at least the top-level one must remain.
    let keep = (package.len() + 1).checked_sub(usize::try_from(level).ok()?)?;
    if keep == 0 && !root_is_package {
        return None;
    }
    package.truncate(keep);
    let base = package.join(".");
    Some(match module {
        None => base,
        Some(m) if base.is_empty() => m.to_owned(),
        Some(m) => format!("{base}.{m}"),
    })
}

/// [`resolve_relative_module`] for what an import statement loads, where `root` is the project
/// root that is a package: an absolute name may start with a name of it
/// ([`RootPackage::own_module`]). Only the import graph and the lists of imports read it: the
/// calls through such an import are not followed, as heki follows no store through every way to
/// name the module (`import tools.a`, `sys.modules["tools.a"]`).
pub fn loaded_module(
    current: &str,
    current_is_package: bool,
    level: u32,
    module: Option<&str>,
    root: Option<&RootPackage>,
) -> Option<String> {
    let module = match (level, root) {
        (0, Some(root)) => module.map(|m| root.own_module(m).unwrap_or(m)),
        _ => module,
    };
    resolve_relative_module(current, current_is_package, level, module, root.is_some())
}

/// The dotted name the import `imp` of the module `current` names: the module of `import a.b`,
/// the name a `from` import takes below its module (`a.b.c` of `from a.b import c`). `None` when
/// it climbs past the top-level package ([`loaded_module`]).
pub fn imported_name(
    current: &str,
    current_is_package: bool,
    imp: &ModuleImport,
    root: Option<&RootPackage>,
) -> Option<String> {
    let (level, module, name) = (imp.level, imp.module.as_deref(), &imp.imported_name);
    if !imp.is_from {
        // `import tools.a as x` binds what the package holds under `a`.
        let own = root.and_then(|root| {
            let module = root.own_module(name)?;
            let first = module.split('.').next().unwrap_or(module);
            listed(&root.children, first).then_some(module)
        });
        return Some(own.unwrap_or(name).to_owned());
    }
    if level == 0
        && let (Some(root), Some(package)) = (root, module)
        && root.own_child(package, name)
    {
        return Some(name.clone());
    }
    let base = loaded_module(current, current_is_package, level, module, root)?;
    Some(if base.is_empty() {
        name.clone()
    } else {
        format!("{base}.{name}")
    })
}

/// The module global listing the modules whose imports are lazy (PEP 810).
const LAZY_MODULES: &str = "__lazy_modules__";

/// The entries of a dict display whose every key is a string literal, by key.
fn string_keyed_entries(value: &Expr) -> Option<Vec<(&str, &Expr)>> {
    let Expr::Dict(d) = value else {
        return None;
    };
    (d.items.iter())
        .map(|item| match &item.key {
            Some(Expr::StringLiteral(k)) => Some((k.value.to_str(), &item.value)),
            _ => None,
        })
        .collect()
}

/// What the module's own name globals hold when it is imported, and whether the builtin
/// constructors are the builtins, for reading a `__lazy_modules__` value.
struct LazyNames {
    /// `__spec__.parent` and `__package__`: `""` for a top-level module.
    package: Option<String>,
    /// `__name__`.
    name: Option<String>,
    /// `frozenset`, `set`, `tuple` and `list` are not rebound by the module.
    builtins: bool,
}

/// The strings of a list, tuple, or set display, or of a `frozenset` / `set` / `tuple` /
/// `list` call on one, whose elements are string expressions ([`lazy_string`]).
fn string_literals(value: &Expr, names: &LazyNames) -> Option<Vec<String>> {
    let elts = match value {
        Expr::List(l) => &l.elts,
        Expr::Tuple(t) => &t.elts,
        Expr::Set(s) => &s.elts,
        Expr::Call(c) if names.builtins && c.arguments.keywords.is_empty() => {
            let Expr::Name(f) = &*c.func else {
                return None;
            };
            if !matches!(f.id.as_str(), "frozenset" | "set" | "tuple" | "list") {
                return None;
            }
            return match &*c.arguments.args {
                [] => Some(Vec::new()),
                [one] if !matches!(one, Expr::Call(_)) => string_literals(one, names),
                _ => None,
            };
        }
        _ => return None,
    };
    elts.iter().map(|e| lazy_string(e, names)).collect()
}

/// The value of a string expression a module can know when it is imported: literals, the
/// module's name globals, f-strings of those, and `+` of them.
fn lazy_string(expr: &Expr, names: &LazyNames) -> Option<String> {
    use heki_ast::raw_ast::{FStringPartRef as FStringPart, InterpolatedStringElement};
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_owned()),
        Expr::Name(n) => match n.id.as_str() {
            "__name__" => names.name.clone(),
            "__package__" => names.package.clone(),
            _ => None,
        },
        Expr::Attribute(a) if a.attr.as_str() == "parent" => {
            matches!(&*a.value, Expr::Name(n) if n.id.as_str() == "__spec__")
                .then(|| names.package.clone())?
        }
        Expr::BinOp(b) if b.op == ast::Operator::Add => {
            Some(lazy_string(&b.left, names)? + &lazy_string(&b.right, names)?)
        }
        Expr::FString(f) => {
            let mut out = String::new();
            for part in &f.value {
                match part {
                    FStringPart::Literal(lit) => out.push_str(&lit.value),
                    FStringPart::FString(f) => {
                        for element in &f.elements {
                            match element {
                                InterpolatedStringElement::Literal(lit) => out.push_str(&lit.value),
                                InterpolatedStringElement::Interpolation(i)
                                    if i.conversion == ast::ConversionFlag::None
                                        && i.format_spec.is_none()
                                        && i.debug_text.is_none() =>
                                {
                                    out.push_str(&lazy_string(&i.expression, names)?);
                                }
                                InterpolatedStringElement::Interpolation(_) => return None,
                            }
                        }
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use heki_ast::parse_module;
    use heki_env::PythonVersion;

    #[test]
    fn resolves_closures_pep709_pep649_pep810_and_cha() {
        let src = "\
import os
lazy import json
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    import collections

class Base:
    pass

class Child(Base):
    class Nested:
        def f(self): pass
    def method(self, x: int) -> int:
        y = [i for i in range(x)]
        return len(y)
";
        let parsed = parse_module(src).unwrap();
        let m315 = analyze_module(&parsed, src, RuntimeProfile::from(PythonVersion::PY315));
        assert!(
            m315.imports
                .iter()
                .any(|i| i.bound_name == "json" && i.is_lazy)
        );
        assert!(
            m315.imports
                .iter()
                .any(|i| i.bound_name == "collections" && i.in_type_checking)
        );
        assert_eq!(m315.classes.len(), 3);
        let child = m315.classes.iter().find(|c| c.name == "Child").unwrap();
        let nested = m315.classes.iter().find(|c| c.name == "Nested").unwrap();
        assert_eq!(child.bases, vec![Some("Base".to_owned())]);
        assert_eq!(nested.parent_class, Some(child.id));
        assert_eq!(nested.qualname, "Child.Nested");
        // Python 3.11 vs 3.12 PEP 709 comprehension scope difference
        let m311 = analyze_module(&parsed, src, RuntimeProfile::from(PythonVersion::PY311));
        assert!(
            m311.scopes
                .iter()
                .any(|s| s.kind == ScopeKind::Comprehension)
        );
        assert!(
            !m315
                .scopes
                .iter()
                .any(|s| s.kind == ScopeKind::Comprehension)
        );
    }

    /// A class body looks a name it binds up in its own namespace, then the module's, and a
    /// name it never binds in the functions around it. A class nested in another class skips
    /// the outer class body, and a method's `nonlocal` names the function's variable beside the
    /// implicit `__class__` cell zero-argument `super()` reads, as CPython's symbol table has
    /// them on 3.11 to 3.15.
    #[test]
    fn class_bodies_resolve_names_past_class_scopes() {
        let src = "\
def make(x, count):
    class Before:
        a = x
        x = 42

    class Free:
        a = x

    class Outer:
        x = 1

        class Inner:
            a = x

    class Child(Base):
        count = 10

        def method(self):
            nonlocal count
            count += 1
            return super().method(), count

    return Before, Free, Outer, Child
";
        let parsed = parse_module(src).unwrap();
        for version in [PythonVersion::PY311, PythonVersion::PY315] {
            let m = analyze_module(&parsed, src, RuntimeProfile::from(version));
            let read = |scope: &str, name: &str| {
                let sc = m.scopes.iter().find(|s| s.name == scope).unwrap();
                (sc.reads.iter().find(|(n, _)| n == name)).map(|(_, r)| *r)
            };
            assert_eq!(read("Before", "x"), Some(NameResolution::Local));
            assert_eq!(read("Free", "x"), Some(NameResolution::Enclosing));
            assert_eq!(read("Inner", "x"), Some(NameResolution::Enclosing));
            assert_eq!(read("method", "count"), Some(NameResolution::Enclosing));
            assert_eq!(read("method", "super"), Some(NameResolution::Builtin));
            let method = m.scopes.iter().find(|s| s.name == "method").unwrap();
            assert_eq!(method.nonlocal_decls, ["count"]);
        }
    }

    /// Each import's `(is_lazy, lazy_open)` under `__lazy_modules__`, by its bound name, on
    /// CPython 3.15 (as `tests/import_verify/` checks on the interpreter), and for a target of
    /// 3.14, where the list makes an import lazy only when the code runs on 3.15: whatever the
    /// list makes lazy or open on 3.15 is open there.
    #[test]
    fn lazy_modules_lists_make_later_module_body_imports_lazy() {
        let listed = "__lazy_modules__ = [\"a.b\", \"c\", \"d\", \"e\", \"f\", \"g\"]\n";
        for (src, expected) in [
            (
                "__lazy_modules__: list[str] = [\"c\"]\nimport c\nimport d\n".to_owned(),
                vec![("c", true, false), ("d", false, false)],
            ),
            (
                // The model counts the annotation as a binding it cannot read.
                "__lazy_modules__: list[str]\nimport c\n".to_owned(),
                vec![("c", false, true)],
            ),
            (
                format!("import c\n{listed}import a.b as ab\nimport a\nfrom c import x\n"),
                vec![
                    ("c", false, false),
                    ("ab", true, false),
                    ("a", false, false),
                    ("x", true, false),
                ],
            ),
            (
                format!("{listed}if 1:\n    import d\nwith o:\n    import e as e\n"),
                vec![("d", true, false), ("e", true, false)],
            ),
            (
                format!(
                    "{listed}try:\n    import c\nexcept ImportError:\n    import d\nelse:\n    import e\nfinally:\n    import f\n    import h\n"
                ),
                vec![
                    ("c", false, false),
                    ("d", false, false),
                    ("e", false, true),
                    ("f", false, true),
                    ("h", false, false),
                ],
            ),
            (
                format!(
                    "{listed}def f():\n    import c\nclass K:\n    import d\nfrom . import g\nfrom .z import y\n"
                ),
                vec![
                    ("c", false, false),
                    ("d", false, false),
                    ("g", false, true),
                    ("y", false, true),
                ],
            ),
            (
                format!("{listed}__lazy_modules__.append(\"h\")\nimport c\nimport h\n"),
                vec![("c", false, true), ("h", false, true)],
            ),
            (
                format!("{listed}{listed}import c\n"),
                vec![("c", false, true)],
            ),
            (
                "def f():\n    global __lazy_modules__\n    __lazy_modules__ = []\nimport c\n"
                    .to_owned(),
                vec![("c", false, true)],
            ),
            (
                "__lazy_modules__ = [name]\nimport c\nlazy import d\n".to_owned(),
                vec![("c", false, true), ("d", true, false)],
            ),
            (
                "__lazy_modules__ = (\"c\",)\nimport c\n".to_owned(),
                vec![("c", true, false)],
            ),
            (
                "__lazy_modules__ = {\"c\"}\nimport c\n".to_owned(),
                vec![("c", true, false)],
            ),
            (
                "__lazy_modules__ = make()\nimport c\n".to_owned(),
                vec![("c", false, true)],
            ),
            ("import c\n".to_owned(), vec![("c", false, false)]),
        ] {
            let parsed = parse_module(&src).unwrap();
            let model = analyze_module(&parsed, &src, RuntimeProfile::from(PythonVersion::PY315));
            let got: Vec<(&str, bool, bool)> = (model.imports.iter())
                .map(|i| (i.bound_name.as_str(), i.is_lazy, i.lazy_open))
                .collect();
            assert_eq!(got, expected, "{src}");
            let older = analyze_module(&parsed, &src, RuntimeProfile::from(PythonVersion::PY314));
            for (now, old) in model.imports.iter().zip(&older.imports) {
                let keyword = old.bound_name == "d" && src.contains("lazy import d");
                assert_eq!(old.is_lazy, keyword, "{src}");
                assert_eq!(
                    old.lazy_open,
                    (now.is_lazy && !keyword) || now.lazy_open,
                    "{src}"
                );
            }
        }
    }

    /// `__lazy_modules__` entries that need the module's place in its project: relative
    /// imports by their resolved name, calls on displays, f-strings of the name globals. The
    /// tuples are `(is_lazy, lazy_open)` by bound name.
    #[test]
    fn lazy_modules_entries_use_the_modules_identity() {
        let id = |name, is_package, root_is_package| ModuleIdentity {
            name,
            is_package,
            root_is_package,
        };
        let pkg_mod = id("pkg.mod", false, false);
        for (src, identity, expected) in [
            (
                "__lazy_modules__ = frozenset({\"pkg.x\", f\"{__spec__.parent}.y\"})\nfrom .x import a\nfrom .y import b\nfrom .z import c\nfrom . import d\n",
                Some(pkg_mod),
                vec![
                    ("a", true, false),
                    ("b", true, false),
                    ("c", false, false),
                    ("d", false, false),
                ],
            ),
            (
                "__lazy_modules__ = [\"pkg\", f\"{__package__}.y\", __name__ + \"\"]\nfrom . import a\nfrom ..x import b\nimport pkg.mod\n",
                Some(pkg_mod),
                vec![("a", true, false), ("b", false, true), ("pkg", true, false)],
            ),
            (
                "__lazy_modules__ = set((\"pkg\",))\nfrom . import a\n",
                Some(id("pkg", true, false)),
                vec![("a", true, false)],
            ),
            (
                "__lazy_modules__ = list([f\"{__name__}.q\"])\nimport pkg.q\nimport pkg.r\n",
                Some(id("pkg", true, false)),
                vec![("pkg", true, false), ("pkg", false, false)],
            ),
            (
                "__lazy_modules__ = tuple()\nimport q\nfrom .x import a\n",
                Some(id("top", false, false)),
                vec![("q", false, false), ("a", false, true)],
            ),
            (
                "__lazy_modules__ = [f\"{__spec__.parent}.x\", \"q\"]\nimport q\nimport x\n",
                Some(id("top", false, false)),
                vec![("q", true, false), ("x", false, false)],
            ),
            // Unknown placeholders, formatting, `__main__`, a package root, no identity.
            (
                "__lazy_modules__ = [f\"{other}.x\"]\nimport q\n",
                Some(pkg_mod),
                vec![("q", false, true)],
            ),
            (
                "__lazy_modules__ = [f\"{__name__!r}\"]\nimport q\n",
                Some(pkg_mod),
                vec![("q", false, true)],
            ),
            (
                "__lazy_modules__ = [f\"{__name__}\"]\nimport q\n",
                Some(id("pkg.__main__", false, false)),
                vec![("q", false, true)],
            ),
            (
                "__lazy_modules__ = [\"x\"]\nfrom .x import a\nimport x\n",
                Some(id("mod", false, true)),
                vec![("a", false, true), ("x", true, false)],
            ),
            (
                "__lazy_modules__ = [f\"{__package__}.x\"]\nimport q\n",
                None,
                vec![("q", false, true)],
            ),
            (
                "frozenset = f\n__lazy_modules__ = frozenset([\"q\"])\nimport q\n",
                Some(pkg_mod),
                vec![("q", false, true)],
            ),
            (
                "__lazy_modules__ = frozenset(x for x in [\"q\"])\nimport q\n",
                Some(pkg_mod),
                vec![("q", false, true)],
            ),
        ] {
            let parsed = parse_module(src).unwrap();
            let model = analyze_module_as(
                &parsed,
                src,
                RuntimeProfile::from(PythonVersion::PY315),
                identity,
            );
            let got: Vec<(&str, bool, bool)> = (model.imports.iter())
                .map(|i| (i.bound_name.as_str(), i.is_lazy, i.lazy_open))
                .collect();
            assert_eq!(got, expected, "{src}");
        }
    }
}

/-
  Ryjin Formal Verification Suite (Lean 4.15.0)
  Machine-checked proofs for the pure optimizations used in `pure_opt.rs` and `zygote_host.py`:
  1. Direct call fast path and direct-parameter fixture identity
  2. Lazy Cartesian product chunking
  3. 3-valued static `-m` / `-k` filtering
  4. Zero-`assert` AST rewrite identity
  5. Chunked work queue completeness and fixture-scope grouping
  6. Semantic AST normalization and early cutoff
-/

namespace RyjinSpecs

/-!
## 1. Direct Call Fast Path & Direct-Param Fixture Identity
-/

inductive Outcome where
  | passed
  | failed
  | skipped
  | xfailed
  deriving DecidableEq, Repr

structure ExecState where
  envCacheVersion : Nat
  sideEffects     : List Nat
  deriving DecidableEq, Repr

inductive FixtureDef (Val : Type) where
  | directParam (argName : Nat)
  | dynamic     (argName : Nat) (setup : ExecState → Val × ExecState) (teardown : ExecState → ExecState)

def isDirectParam {Val : Type} : FixtureDef Val → Bool
  | .directParam _ => true
  | .dynamic _ _ _ => false

def allDirectParams {Val : Type} (fds : List (FixtureDef Val)) : Bool :=
  fds.all isDirectParam

def evalFixturesPytest {Val : Type}
    (callspec : Nat → Val)
    (fds : List (FixtureDef Val))
    (st : ExecState) : List Val × List (ExecState → ExecState) × ExecState :=
  match fds with
  | [] => ([], [], st)
  | .directParam k :: rest =>
      let (vals, fins, st') := evalFixturesPytest callspec rest st
      (callspec k :: vals, fins, st')
  | .dynamic _ setup td :: rest =>
      let (v, st1) := setup st
      let (vals, fins, st2) := evalFixturesPytest callspec rest st1
      (v :: vals, fins ++ [td], st2)

def argNamesOf {Val : Type} : List (FixtureDef Val) → List Nat
  | [] => []
  | .directParam k :: rest => k :: argNamesOf rest
  | .dynamic k _ _ :: rest => k :: argNamesOf rest

theorem direct_param_identity {Val : Type}
    (callspec : Nat → Val)
    (fds : List (FixtureDef Val))
    (st : ExecState)
    (h : allDirectParams fds = true) :
    evalFixturesPytest callspec fds st = ((argNamesOf fds).map callspec, [], st) := by
  induction fds generalizing st with
  | nil => rfl
  | cons fd rest ih =>
      cases fd with
      | directParam k =>
          simp only [allDirectParams, List.all_cons, isDirectParam, Bool.true_and] at h
          simp only [evalFixturesPytest, argNamesOf, List.map_cons, ih st h]
      | dynamic k setup td =>
          simp [allDirectParams, isDirectParam] at h

inductive HookDescriptor where
  | builtinScaffold
  | directZeroArg (run : ExecState → ExecState)
  | customWrapper (wrap : (ExecState → Outcome × ExecState) → (ExecState → Outcome × ExecState))

def isDirectCallCompatibleHook : HookDescriptor → Bool
  | .builtinScaffold => true
  | .directZeroArg _ => true
  | .customWrapper _ => false

def compileDirectHooks : List HookDescriptor → (ExecState → ExecState)
  | [] => id
  | .builtinScaffold :: rest => compileDirectHooks rest
  | .directZeroArg f :: rest => fun st => compileDirectHooks rest (f st)
  | .customWrapper _ :: rest => compileDirectHooks rest

def runHooksPytest : List HookDescriptor → ExecState → ExecState
  | [] => id
  | .builtinScaffold :: rest => runHooksPytest rest
  | .directZeroArg f :: rest => fun st => runHooksPytest rest (f st)
  | .customWrapper w :: rest =>
      fun st => (w (fun s => (.passed, runHooksPytest rest s)) st).2

theorem direct_hooks_compile_exact (hooks : List HookDescriptor)
    (h : hooks.all isDirectCallCompatibleHook = true) (st : ExecState) :
    compileDirectHooks hooks st = runHooksPytest hooks st := by
  induction hooks generalizing st with
  | nil => rfl
  | cons hd tl ih =>
      cases hd with
      | builtinScaffold =>
          simp only [List.all_cons, isDirectCallCompatibleHook, Bool.true_and] at h
          exact ih h st
      | directZeroArg f =>
          simp only [List.all_cons, isDirectCallCompatibleHook, Bool.true_and] at h
          exact ih h (f st)
      | customWrapper w =>
          simp [isDirectCallCompatibleHook] at h

def runPytestProtocol {Val : Type}
    (setupHooks teardownHooks : List HookDescriptor)
    (callspec : Nat → Val)
    (fds : List (FixtureDef Val))
    (body : List Val → ExecState → Outcome × ExecState)
    (st0 : ExecState) : Outcome × ExecState :=
  match evalFixturesPytest callspec fds (runHooksPytest setupHooks st0) with
  | (args, fins, st2) =>
      match body args st2 with
      | (out, st3) =>
          let st4 := fins.foldl (fun s td => td s) st3
          (out, runHooksPytest teardownHooks st4)

def runDirectCallFastPath {Val : Type}
    (compiledSetup compiledTeardown : ExecState → ExecState)
    (paramValues : List Val)
    (body : List Val → ExecState → Outcome × ExecState)
    (st0 : ExecState) : Outcome × ExecState :=
  match body paramValues (compiledSetup st0) with
  | (out, st2) => (out, compiledTeardown st2)

theorem direct_call_observational_equivalence {Val : Type}
    (setupHooks teardownHooks : List HookDescriptor)
    (callspec : Nat → Val)
    (fds : List (FixtureDef Val))
    (body : List Val → ExecState → Outcome × ExecState)
    (st0 : ExecState)
    (hSetup : setupHooks.all isDirectCallCompatibleHook = true)
    (hTeardown : teardownHooks.all isDirectCallCompatibleHook = true)
    (hFix : allDirectParams fds = true) :
    runDirectCallFastPath
      (compileDirectHooks setupHooks)
      (compileDirectHooks teardownHooks)
      ((argNamesOf fds).map callspec)
      body st0
    = runPytestProtocol setupHooks teardownHooks callspec fds body st0 := by
  unfold runDirectCallFastPath runPytestProtocol
  rw [direct_hooks_compile_exact setupHooks hSetup st0]
  rw [direct_param_identity callspec fds (runHooksPytest setupHooks st0) hFix]
  dsimp only [List.foldl_nil]
  cases hBody : body ((argNamesOf fds).map callspec) (runHooksPytest setupHooks st0) with
  | mk out st2 =>
      dsimp only []
      rw [direct_hooks_compile_exact teardownHooks hTeardown st2]


/-!
## 2. Lazy Cartesian Product Chunking
-/

def cartesian2D {A B : Type} (ax0 : List A) (ax1 : List B) : List (A × B) :=
  ax0.flatMap (fun a => ax1.map (fun b => (a, b)))

theorem symbolic_cartesian2D_append {A B : Type} (slice1 slice2 : List A) (ax1 : List B) :
    cartesian2D slice1 ax1 ++ cartesian2D slice2 ax1 = cartesian2D (slice1 ++ slice2) ax1 := by
  unfold cartesian2D
  rw [List.flatMap_append]

theorem symbolic_cartesian2D_chunks {A B : Type} (chunks : List (List A)) (ax1 : List B) :
    (chunks.flatMap (fun sl => cartesian2D sl ax1)) = cartesian2D chunks.flatten ax1 := by
  induction chunks with
  | nil => rfl
  | cons c cs ih =>
      simp only [List.flatMap_cons, List.flatten_cons]
      rw [ih, symbolic_cartesian2D_append]


/-!
## 3. 3-Valued Static Filter Evaluation (`-m` / `-k`)
-/

inductive KBool where
  | kTrue
  | kFalse
  | kUnknown
  deriving DecidableEq, Repr

def kNot : KBool → KBool
  | .kTrue    => .kFalse
  | .kFalse   => .kTrue
  | .kUnknown => .kUnknown

def kAnd : KBool → KBool → KBool
  | .kFalse, _        => .kFalse
  | _, .kFalse        => .kFalse
  | .kTrue, .kTrue    => .kTrue
  | _, _              => .kUnknown

def kOr : KBool → KBool → KBool
  | .kTrue, _         => .kTrue
  | _, .kTrue         => .kTrue
  | .kFalse, .kFalse  => .kFalse
  | _, _              => .kUnknown

inductive FilterExpr where
  | atom (id : Nat)
  | notE (e : FilterExpr)
  | andE (e1 e2 : FilterExpr)
  | orE  (e1 e2 : FilterExpr)
  deriving DecidableEq, Repr

def eval2 : FilterExpr → (Nat → Bool) → Bool
  | .atom a, env     => env a
  | .notE e, env     => !(eval2 e env)
  | .andE e1 e2, env => eval2 e1 env && eval2 e2 env
  | .orE e1 e2, env  => eval2 e1 env || eval2 e2 env

def eval3 (e : FilterExpr) (staticMarks : Nat → Bool) (hasDynamic : Bool) : KBool :=
  match e with
  | .atom a =>
      if staticMarks a then .kTrue
      else if hasDynamic then .kUnknown else .kFalse
  | .notE sub => kNot (eval3 sub staticMarks hasDynamic)
  | .andE e1 e2 => kAnd (eval3 e1 staticMarks hasDynamic) (eval3 e2 staticMarks hasDynamic)
  | .orE e1 e2 => kOr (eval3 e1 staticMarks hasDynamic) (eval3 e2 staticMarks hasDynamic)

theorem kleene_eval3_sound
    (e : FilterExpr)
    (staticMarks runtimeMarks : Nat → Bool)
    (hasDynamic : Bool)
    (hMono : ∀ a, staticMarks a = true → runtimeMarks a = true)
    (hExact : hasDynamic = false → ∀ a, runtimeMarks a = staticMarks a) :
    (eval3 e staticMarks hasDynamic = .kTrue → eval2 e runtimeMarks = true) ∧
    (eval3 e staticMarks hasDynamic = .kFalse → eval2 e runtimeMarks = false) := by
  induction e with
  | atom a =>
      simp only [eval3, eval2]
      by_cases hs : staticMarks a = true
      · simp [hs, hMono a hs]
      · simp only [Bool.not_eq_true] at hs
        by_cases hd : hasDynamic = true
        · simp [hs, hd]
        · simp only [Bool.not_eq_true] at hd
          simp [hs, hd, hExact hd a]
  | notE sub ih =>
      rcases ih with ⟨ihT, ihF⟩
      constructor
      · intro h
        simp only [eval3] at h
        cases hSub : eval3 sub staticMarks hasDynamic <;> simp [hSub, kNot] at h
        simp [eval2, ihF hSub]
      · intro h
        simp only [eval3] at h
        cases hSub : eval3 sub staticMarks hasDynamic <;> simp [hSub, kNot] at h
        simp [eval2, ihT hSub]
  | andE e1 e2 ih1 ih2 =>
      rcases ih1 with ⟨ih1T, ih1F⟩
      rcases ih2 with ⟨ih2T, ih2F⟩
      constructor
      · intro h
        simp only [eval3] at h
        cases h1 : eval3 e1 staticMarks hasDynamic <;>
        cases h2 : eval3 e2 staticMarks hasDynamic <;>
        simp_all [kAnd, eval2]
      · intro h
        simp only [eval3] at h
        cases h1 : eval3 e1 staticMarks hasDynamic <;>
        cases h2 : eval3 e2 staticMarks hasDynamic <;>
        simp_all [kAnd, eval2]
  | orE e1 e2 ih1 ih2 =>
      rcases ih1 with ⟨ih1T, ih1F⟩
      rcases ih2 with ⟨ih2T, ih2F⟩
      constructor
      · intro h
        simp only [eval3] at h
        cases h1 : eval3 e1 staticMarks hasDynamic <;>
        cases h2 : eval3 e2 staticMarks hasDynamic <;>
        simp_all [kOr, eval2]
      · intro h
        simp only [eval3] at h
        cases h1 : eval3 e1 staticMarks hasDynamic <;>
        cases h2 : eval3 e2 staticMarks hasDynamic <;>
        simp_all [kOr, eval2]

theorem kleene_pruning_no_false_deselection
    (e : FilterExpr)
    (staticMarks runtimeMarks : Nat → Bool)
    (hasDynamic : Bool)
    (hMono : ∀ a, staticMarks a = true → runtimeMarks a = true)
    (hExact : hasDynamic = false → ∀ a, runtimeMarks a = staticMarks a)
    (hPrune : eval3 e staticMarks hasDynamic = .kFalse) :
    eval2 e runtimeMarks = false :=
  (kleene_eval3_sound e staticMarks runtimeMarks hasDynamic hMono hExact).2 hPrune


/-!
## 4. Zero-`assert` AST Identity Bypass (`AssertionRewriter(M) = M`)
-/

inductive PyStmt where
  | assertStmt (cond : Nat) (msg : Option Nat)
  | rewrittenAssert (cond : Nat) (introspectionHelper : Nat)
  | assignStmt (lhs rhs : Nat)
  | exprStmt (e : Nat)
  | ifStmt (cond : Nat) (thenBody elseBody : PyStmt)
  | funcDef (name : Nat) (body : PyStmt)
  | classDef (name : Nat) (body : PyStmt)
  | seqStmt (s1 s2 : PyStmt)
  deriving DecidableEq, Repr

def hasAssert : PyStmt → Bool
  | .assertStmt _ _      => true
  | .rewrittenAssert _ _ => false
  | .assignStmt _ _      => false
  | .exprStmt _          => false
  | .ifStmt _ t e        => hasAssert t || hasAssert e
  | .funcDef _ b         => hasAssert b
  | .classDef _ b        => hasAssert b
  | .seqStmt s1 s2       => hasAssert s1 || hasAssert s2

def assertionRewriter : PyStmt → PyStmt
  | .assertStmt c _      => .rewrittenAssert c 1
  | .rewrittenAssert c h => .rewrittenAssert c h
  | .assignStmt l r      => .assignStmt l r
  | .exprStmt e          => .exprStmt e
  | .ifStmt c t e        => .ifStmt c (assertionRewriter t) (assertionRewriter e)
  | .funcDef n b         => .funcDef n (assertionRewriter b)
  | .classDef n b        => .classDef n (assertionRewriter b)
  | .seqStmt s1 s2       => .seqStmt (assertionRewriter s1) (assertionRewriter s2)

theorem zero_assert_rewrite_identity (s : PyStmt) (h : hasAssert s = false) :
    assertionRewriter s = s := by
  induction s with
  | assertStmt _ _ => simp [hasAssert] at h
  | rewrittenAssert _ _ => rfl
  | assignStmt _ _ => rfl
  | exprStmt _ => rfl
  | ifStmt c t e iht ihe =>
      simp only [hasAssert, Bool.or_eq_false_iff] at h
      simp [assertionRewriter, iht h.1, ihe h.2]
  | funcDef n b ih =>
      simp only [hasAssert] at h
      simp [assertionRewriter, ih h]
  | classDef n b ih =>
      simp only [hasAssert] at h
      simp [assertionRewriter, ih h]
  | seqStmt s1 s2 ih1 ih2 =>
      simp only [hasAssert, Bool.or_eq_false_iff] at h
      simp [assertionRewriter, ih1 h.1, ih2 h.2]


/-!
## 5. Fixture-Scope Grouping & Chunked Work Queue Completeness
-/

def gssChunkSize (rem workers : Nat) : Nat :=
  let denom := 3 * max 1 workers
  let raw := (rem + denom - 1) / denom
  max 1 (min 32 raw)

theorem gssChunkSize_pos (rem workers : Nat) : 1 ≤ gssChunkSize rem workers := by
  unfold gssChunkSize
  exact Nat.le_max_left 1 _

def gssPartitionAux {α : Type} (workers : Nat) : Nat → List α → List (List α)
  | _, [] => []
  | 0, items => [items]
  | fuel + 1, x :: xs =>
      let list := x :: xs
      let k := gssChunkSize list.length workers
      list.take k :: gssPartitionAux workers fuel (list.drop k)

def gssPartition {α : Type} (workers : Nat) (items : List α) : List (List α) :=
  gssPartitionAux workers items.length items

theorem gssPartitionAux_flatten {α : Type} (workers fuel : Nat) (items : List α) :
    (gssPartitionAux workers fuel items).flatten = items := by
  induction fuel generalizing items with
  | zero =>
      cases items <;> simp [gssPartitionAux]
  | succ f ih =>
      cases items with
      | nil => rfl
      | cons x xs =>
          simp only [gssPartitionAux, List.flatten_cons]
          rw [ih]
          exact List.take_append_drop (gssChunkSize (x :: xs).length workers) (x :: xs)

theorem gssPartition_flatten_exact {α : Type} (workers : Nat) (items : List α) :
    (gssPartition workers items).flatten = items :=
  gssPartitionAux_flatten workers items.length items

def sameWorkerForGroup {α : Type} (assignWorker : Nat → Nat) (groupItems : List (Nat × α)) : Prop :=
  ∀ p1 ∈ groupItems, ∀ p2 ∈ groupItems, p1.1 = p2.1 → assignWorker p1.1 = assignWorker p2.1

theorem scope_grouping_no_cross_worker_collision {α : Type}
    (groupToWorker : Nat → Nat)
    (items : List (Nat × α)) :
    sameWorkerForGroup groupToWorker items := by
  intro p1 _ p2 _ hEq
  rw [hEq]


/-!
## 6. Semantic AST Normalization & Early Cutoff
-/

inductive ModuleElem where
  | docstring       (text : Nat)
  | ifTypeChecking  (deadTypeImports : List Nat)
  | localVarAnn     (varName : Nat) (annType : Nat) (initExpr : Option Nat)
  | localVarAssign  (varName : Nat) (initExpr : Nat)
  | localNoop
  | classFieldAnn   (clsName : Nat) (fieldName : Nat) (annType : Nat) (defaultVal : Option Nat)
  | funcSig         (fnName : Nat) (paramAnns : List Nat) (retAnn : Option Nat)
  | runtimeCode     (bytecodeOp : Nat)
  deriving DecidableEq, Repr

inductive RuntimeEffect where
  | noopEffect
  | docEffect      (text : Nat)
  | typeChkEffect  (imps : List Nat)
  | localAssignEff (varName : Nat) (initExpr : Nat)
  | classAnnEff    (clsName fieldName annType : Nat) (defaultVal : Option Nat)
  | funcSigEff     (fnName : Nat) (paramAnns : List Nat) (retAnn : Option Nat)
  | execOpEff      (op : Nat)
  deriving DecidableEq, Repr

def evalElem (doctestOrDocRef typeCheckingTrue : Bool) : ModuleElem → RuntimeEffect
  | .docstring t =>
      if doctestOrDocRef then .docEffect t else .noopEffect
  | .ifTypeChecking imps =>
      if typeCheckingTrue then .typeChkEffect imps else .noopEffect
  | .localVarAnn v _ (some e) => .localAssignEff v e
  | .localVarAnn _ _ none     => .noopEffect
  | .localVarAssign v e       => .localAssignEff v e
  | .localNoop                => .noopEffect
  | .classFieldAnn c f ty d   => .classAnnEff c f ty d
  | .funcSig fn ps r          => .funcSigEff fn ps r
  | .runtimeCode op           => .execOpEff op

def evalModule (doctestOrDocRef typeCheckingTrue : Bool) (m : List ModuleElem) : List RuntimeEffect :=
  (m.map (evalElem doctestOrDocRef typeCheckingTrue)).filter (· != .noopEffect)

def eraseSemElem (stripDoc stripTypeChecking : Bool) : ModuleElem → Option ModuleElem
  | .docstring t =>
      if stripDoc then none else some (.docstring t)
  | .ifTypeChecking imps =>
      if stripTypeChecking then none else some (.ifTypeChecking imps)
  | .localVarAnn v _ (some e) => some (.localVarAssign v e)
  | .localVarAnn _ _ none     => none
  | .localNoop                => none
  | other                     => some other

def eraseSem (stripDoc stripTypeChecking : Bool) (m : List ModuleElem) : List ModuleElem :=
  m.filterMap (eraseSemElem stripDoc stripTypeChecking)

theorem evalModule_eraseSem_eq
    (doctestOrDocRef typeCheckingTrue : Bool)
    (m : List ModuleElem) :
    evalModule doctestOrDocRef typeCheckingTrue (eraseSem (!doctestOrDocRef) (!typeCheckingTrue) m)
    = evalModule doctestOrDocRef typeCheckingTrue m := by
  induction m with
  | nil => rfl
  | cons hd tl ih =>
      cases hd with
      | docstring t =>
          cases doctestOrDocRef <;> simp [eraseSem, eraseSemElem, evalModule, evalElem] at * <;> exact ih
      | ifTypeChecking imps =>
          cases typeCheckingTrue <;> simp [eraseSem, eraseSemElem, evalModule, evalElem] at * <;> exact ih
      | localVarAnn v ty val =>
          cases val with
          | none =>
              simp [eraseSem, eraseSemElem, evalModule, evalElem]
              exact ih
          | some e =>
              simp [eraseSem, eraseSemElem, evalModule, evalElem]
              exact ih
      | localVarAssign v e =>
          simp [eraseSem, eraseSemElem, evalModule, evalElem]
          exact ih
      | localNoop =>
          simp [eraseSem, eraseSemElem, evalModule, evalElem]
          exact ih
      | classFieldAnn c f ty d =>
          simp [eraseSem, eraseSemElem, evalModule, evalElem]
          exact ih
      | funcSig fn ps r =>
          simp [eraseSem, eraseSemElem, evalModule, evalElem]
          exact ih
      | runtimeCode op =>
          simp [eraseSem, eraseSemElem, evalModule, evalElem]
          exact ih

theorem early_cutoff_zero_false_green
    (doctestOrDocRef typeCheckingTrue : Bool)
    (m1 m2 : List ModuleElem)
    (hHashEq : eraseSem (!doctestOrDocRef) (!typeCheckingTrue) m1 =
               eraseSem (!doctestOrDocRef) (!typeCheckingTrue) m2) :
    evalModule doctestOrDocRef typeCheckingTrue m1 =
    evalModule doctestOrDocRef typeCheckingTrue m2 := by
  rw [← evalModule_eraseSem_eq doctestOrDocRef typeCheckingTrue m1]
  rw [← evalModule_eraseSem_eq doctestOrDocRef typeCheckingTrue m2]
  rw [hHashEq]

theorem pydantic_class_annotation_never_erased
    (stripDoc stripTC : Bool)
    (cls fld ty1 ty2 : Nat)
    (d : Option Nat)
    (hNe : ty1 ≠ ty2) :
    eraseSem stripDoc stripTC [.classFieldAnn cls fld ty1 d] ≠
    eraseSem stripDoc stripTC [.classFieldAnn cls fld ty2 d] := by
  simp only [eraseSem, List.filterMap_cons, List.filterMap_nil, eraseSemElem, ne_eq,
             List.cons.injEq, ModuleElem.classFieldAnn.injEq, and_true, true_and]
  exact hNe

end RyjinSpecs

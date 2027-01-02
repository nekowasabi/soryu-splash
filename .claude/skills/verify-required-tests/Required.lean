namespace Required

-- Each row belongs to the same selected candidate and frozen public version.
-- "ran none" is inconclusive. Unreadable includes an empty source.
inductive Source where
  | ran (result : Option Bool)
  | overLimit
  | unreadable

structure Test where
  id : String
  source : Source

inductive Receipt where
  | checked (id : String) (result : Option Bool)
  | skipped (id : String)

def name : Receipt → String
  | .checked id _ | .skipped id => id

-- BlindInput::existing_tests; checks and skipped are disjoint by construction.
def register (keep : Bool) (t : Test) : Option Receipt :=
  match t.source with
  | .ran result => some (.checked t.id result)
  | .overLimit => some (.skipped t.id)
  | .unreadable => if keep then some (.skipped t.id) else none

def passed : Receipt → Bool
  | .checked _ (some true) => true
  | _ => false

-- For existing hard tests alone, any skip, failure or unknown blocks adoption.
-- With no recorded originals, falsify may accept another suite instead.
def approve (keep alternative : Bool) (tests : List Test) : Bool :=
  match tests.filterMap (register keep) with
  | [] => alternative
  | first :: rest => passed first && rest.all passed

/-- An unreadable required test disappears even when another original passes. -/
theorem one_missing (a b : String) (alternate : Bool) :
    approve false alternate [⟨a, .ran (some true)⟩, ⟨b, .unreadable⟩] = true := by
  rfl

/-- When both originals disappear, a substitute can authorize completion. -/
theorem both_missing (a b : String) :
    approve false true [⟨a, .unreadable⟩, ⟨b, .unreadable⟩] = true := by
  rfl

/-- The loader keeps the identity of every requested test. -/
theorem names_preserved (tests : List Test) :
    (tests.filterMap (register true)).map name = tests.map Test.id := by
  induction tests with
  | nil => rfl
  | cons head tail ih =>
    obtain ⟨id, source⟩ := head
    cases source <;> simp [register, name, ih]

/-- All retained receipts pass exactly when every requested test succeeded. -/
theorem all_pass (tests : List Test) :
    (tests.filterMap (register true)).all passed = true ↔
      ∀ t ∈ tests, t.source = .ran (some true) := by
  simp only [List.all_filterMap, List.all_eq_true]
  apply forall_congr'
  intro t
  apply forall_congr'
  intro _
  cases t with
  | mk id source =>
    cases source with
    | ran result =>
      cases result with
      | none => simp [register, passed]
      | some value => cases value <;> simp [register, passed]
    | overLimit | unreadable => simp [register, passed]

/-- Recording every required test prevents fallback, without rejecting a clean suite. -/
theorem exact_admission (tests : List Test) (alternative : Bool) (required : tests ≠ []) :
    approve true alternative tests = true ↔ ∀ t ∈ tests, t.source = .ran (some true) := by
  have retained := names_preserved tests
  rw [← all_pass tests]
  unfold approve
  cases found : tests.filterMap (register true) with
  | nil => simp [found, required] at retained
  | cons first rest => rfl

/-- Two counterexamples to the former rule, and the exact boundary of the current rule. -/
theorem audit (tests : List Test) (alternative : Bool) (required : tests ≠ []) :
    approve false alternative [⟨"test_a.py", .ran (some true)⟩, ⟨"test_b.py", .unreadable⟩] = true ∧
    approve false true [⟨"test_a.py", .unreadable⟩, ⟨"test_b.py", .unreadable⟩] = true ∧
    (approve true alternative tests = true ↔ ∀ t ∈ tests, t.source = .ran (some true)) := by
  constructor
  · exact one_missing _ _ _
  constructor
  · exact both_missing _ _
  · exact exact_admission tests alternative required

#print axioms audit
end Required

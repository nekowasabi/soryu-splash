namespace FinalAnswer

inductive Decision where
  | retry | incomplete | complete
  deriving DecidableEq

/-- The final-answer branch when verification is required and digest reading succeeds. -/
def finish (verified : Option String) (current : String) (reminders : Nat) : Decision :=
  let remaining := verified.bind fun saved => if current = saved then some saved else none
  if remaining.isNone then
    if reminders < 2 then .retry else .incomplete
  else .complete

/-- A required check allows completion exactly when its recorded digest still matches. -/
theorem complete_iff_current (verified : Option String) (current : String) (reminders : Nat) :
    finish verified current reminders = .complete ↔ verified = some current := by
  cases verified with
  | none => by_cases early : reminders < 2 <;> simp [finish, early]
  | some saved =>
    by_cases same : current = saved
    · subst saved
      simp [finish]
    · by_cases early : reminders < 2 <;> simp [finish, same, Ne.symm same, early]

/-- Public behavior for a missing verification record. -/
theorem missing_record (current : String) (n : Nat) :
    finish none current n = (if n < 2 then .retry else .incomplete) := by
  simp [finish]

/-- A changed tree follows the same reminder policy as an absent check. -/
theorem changed_tree (saved current : String) (n : Nat) (changed : saved ≠ current) :
    finish (some saved) current n = (if n < 2 then .retry else .incomplete) := by
  simp [finish, Ne.symm changed]

/-- Operator-facing map, specified independently of the digest invalidation step. -/
def expected (saved : Option String) (current : String) (n : Nat) : Decision :=
  if saved = some current then .complete
  else if n < 2 then .retry else .incomplete

/-- Every required-check final answer follows one of the mapped outcomes. -/
theorem feature_map (saved : Option String) (current : String) (n : Nat) :
    finish saved current n = expected saved current n := by
  cases saved with
  | none => simpa [expected] using missing_record current n
  | some previous =>
    by_cases matchesTree : previous = current
    · subst previous
      simpa [expected] using (complete_iff_current (some current) current n).2 rfl
    · simpa [expected, matchesTree] using changed_tree previous current n matchesTree

#print axioms feature_map
end FinalAnswer

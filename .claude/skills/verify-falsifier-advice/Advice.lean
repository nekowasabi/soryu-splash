namespace Falsifier

inductive Advice where
  | counterexample | noCounterexample | insufficient | checkerError

inductive Grade where
  | solved | unsolved | noReward
  deriving DecidableEq

/-- Official score after the threshold comparison, or no score. -/
def officialGrade : Option Bool → Grade
  | none => .noReward
  | some true => .solved
  | some false => .unsolved

structure Report where
  grade : Grade
  observations : List Advice

def record (report : Report) (advice : Advice) : Report :=
  { report with observations := advice :: report.observations }

/-- Recording one observation preserves the official grade. -/
theorem record_preserves (r : Report) (a : Advice) :
    (record r a).grade = r.grade := by
  rfl

/-- Any finite sequence of observations preserves the incoming grade. -/
theorem history_preserves (r : Report) (xs : List Advice) :
    (xs.foldl record r).grade = r.grade := by
  induction xs generalizing r with
  | nil => rfl
  | cons a tail ih => exact (ih (record r a)).trans (record_preserves r a)

/-- The reported grade always agrees with the official score. -/
theorem advice_is_only_advice (score : Option Bool) (xs : List Advice) :
    (xs.foldl record ⟨officialGrade score, []⟩).grade = officialGrade score := by
  exact history_preserves _ _

end Falsifier

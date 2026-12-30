import Std

/-! Executable specification of issue #36. Time is monotonic and measured in seconds.
The physical flock, process cleanup and the dispatcher's transaction are refinement
obligations checked separately on each implementation. -/
namespace GpuAllocation

inductive Client where
  | production | resident | job
  deriving DecidableEq, Repr

def waitLimit : Client → Nat
  | .production => 2100
  | .resident => 2400
  | .job => 3600

def idleLimit := 600
def jobLimit := 1800

structure Resident where
  work : Nat
  idleSince : Nat
  history : List Nat
  deriving DecidableEq

inductive Server where
  | online (s : Resident)
  | offline (history : List Nat)
  deriving DecidableEq

def expire (s : Resident) (now : Nat) : Server :=
  if s.work = 0 ∧ s.idleSince + idleLimit ≤ now then .offline s.history else .online s

def restart (now : Nat) : Server → Resident
  | .online s => s
  | .offline h => ⟨0, now, h⟩

-- Starting a turn and committing shutdown serialize on the same state.
def beginTurn : Server → Option Resident
  | .online s => some { s with work := s.work + 1 }
  | .offline _ => none

def finishTurn (s : Resident) (now msg : Nat) : Resident :=
  ⟨s.work - 1, now, s.history ++ [msg]⟩

theorem active_keeps_server (s : Resident) (now : Nat) (h : 0 < s.work) :
    expire s now = .online s := by simp [expire, Nat.ne_of_gt h]

theorem idle_release_iff (s : Resident) (now : Nat) :
    expire s now = .offline s.history ↔ s.work = 0 ∧ s.idleSince + 600 ≤ now := by
  unfold expire
  split <;> simp_all [idleLimit]

theorem admission_before_timer (s accepted : Resident) (now : Nat)
    (h : beginTurn (.online s) = some accepted) :
    expire accepted now = .online accepted := by
  simp [beginTurn] at h
  subst accepted
  apply active_keeps_server
  exact Nat.zero_lt_succ _

theorem timer_before_admission (s : Resident) (now : Nat)
    (h : s.work = 0 ∧ s.idleSince + 600 ≤ now) :
    beginTurn (expire s now) = none := by
  rw [(idle_release_iff s now).mpr h]
  rfl

theorem last_turn_resets_clock (s : Resident) (now msg elapsed : Nat) (h : s.work = 1) :
    expire (finishTurn s now msg) (now + elapsed) = .offline (s.history ++ [msg])
      ↔ 600 ≤ elapsed := by
  change expire (finishTurn s now msg) _ = .offline (finishTurn s now msg).history ↔ _
  rw [idle_release_iff]
  simp [finishTurn, h]

theorem restart_preserves_history (s : Resident) (now : Nat) :
    (restart now (expire s now)).history = s.history := by
  unfold expire
  split <;> rfl

inductive Decision where
  | grant | wait | timeout
  deriving DecidableEq

-- The launcher tries the lock on wakeup, including the final poll at the deadline.
def poll (owner : Option Client) (who : Client) (elapsed : Nat) : Decision :=
  match owner with
  | none => .grant
  | some _ => if elapsed < waitLimit who then .wait else .timeout

def acquire (owner : Option Client) (who : Client) (elapsed : Nat) : Option Client :=
  if poll owner who elapsed = .grant then some who else owner

theorem contention_waits (owner who : Client) (t : Nat) :
    poll (some owner) who t = .wait ↔ t < waitLimit who := by
  simp [poll]

theorem bounded_wait (owner who : Client) (t : Nat) (h : waitLimit who ≤ t) :
    poll (some owner) who t = .timeout := by simp [poll, Nat.not_lt.mpr h]

theorem release_allows_next (who : Client) (t : Nat) :
    acquire none who t = some who := rfl

theorem held_lock_cannot_be_taken (owner who : Client) (t : Nat) :
    acquire (some owner) who t = some owner := by
  by_cases h : t < waitLimit who <;> simp [acquire, poll, h]

example : (waitLimit .production, waitLimit .resident, waitLimit .job) =
    (2100, 2400, 3600) := rfl

-- Followers spend the same wait budget while an earlier launcher owns startup.lock.
theorem follower_cannot_reset_wait (already : Nat) (h : already ≤ waitLimit .resident) :
    already + (waitLimit .resident - already) + 270 = 2670 := by
  simp [waitLimit] at h ⊢
  omega

def releaseProduction (idle : Nat) := decide (idleLimit ≤ idle)
def stopJob (held : Nat) := decide (jobLimit ≤ held)

theorem production_release_iff (idle : Nat) : releaseProduction idle = true ↔
    600 ≤ idle := by exact decide_eq_true_iff

theorem job_cap_iff (held : Nat) : stopJob held = true ↔ 1800 ≤ held := by exact decide_eq_true_iff

structure Queue where
  pending : List Nat
  running : Option Nat
  started : List Nat
  deriving DecidableEq

def enqueue (q : Queue) (id : Nat) : Queue := { q with pending := q.pending ++ [id] }

def dispatch (q : Queue) : Queue :=
  match q.running, q.pending with
  | none, id :: rest =>
    { pending := rest, running := some id, started := q.started ++ [id] }
  | _, _ => q

def finish (q : Queue) : Queue := { q with running := none }

theorem queued_does_not_take_seat (q : Queue) (id : Nat) :
    (enqueue q id).running = q.running := rfl

theorem no_parallel_dispatch (q : Queue) (id : Nat) (h : q.running = some id) :
    dispatch q = q := by simp [dispatch, h]

theorem next_is_oldest (id : Nat) (tail started : List Nat) :
    dispatch ⟨id :: tail, none, started⟩ = ⟨tail, some id, started ++ [id]⟩ := rfl

-- Each available slot followed by completion drains one job. This says nothing
-- about when a real job completes or when a worker becomes available.
def drain (slots : Nat) (q : Queue) : Queue :=
  match slots with
  | 0 => q
  | n + 1 => drain n (finish (dispatch q))

theorem fifo_for_all_jobs (ids prior : List Nat) :
    drain ids.length ⟨ids, none, prior⟩ = ⟨[], none, prior ++ ids⟩ := by
  induction ids generalizing prior with
  | nil => simp [drain]
  | cons id rest ih =>
    simp [drain, dispatch, finish, ih, List.append_assoc]

-- An arbitrary interleaving of arrival, dispatch and completion preserves the
-- complete arrival order, including jobs still waiting when observation stops.
inductive Event where
  | arrive (id : Nat) | tryDispatch | complete

def applyEvent (q : Queue) : Event → Queue
  | .arrive id => enqueue q id
  | .tryDispatch => dispatch q
  | .complete => finish q

def arrivals : Event → List Nat
  | .arrive id => [id]
  | _ => []

theorem dispatch_conserves_order (q : Queue) :
    (dispatch q).started ++ (dispatch q).pending = q.started ++ q.pending := by
  obtain ⟨p, r, h⟩ := q
  cases r <;> cases p <;> simp [dispatch, List.append_assoc]

theorem trace_conserves_order (events : List Event) (q : Queue) :
    let next := events.foldl applyEvent q
    next.started ++ next.pending = q.started ++ q.pending ++ events.flatMap arrivals := by
  induction events generalizing q with
  | nil => simp
  | cons e rest ih =>
    simp only [List.foldl_cons, List.flatMap_cons, ih]
    cases e <;> simp [applyEvent, enqueue, finish, arrivals, dispatch_conserves_order,
      List.append_assoc]

end GpuAllocation

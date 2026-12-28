----------------------------- MODULE Continuation -----------------------------
EXTENDS Integers
CONSTANT MaxContinuations, MaxAttempts, IgnoreAttemptCheck
VARIABLES continuations, attempt_id, attached, phase
vars == <<continuations, attempt_id, attached, phase>>
Init == /\ continuations = 0
        /\ attempt_id = 0
        /\ attached = FALSE
        /\ phase = "running"
Complete == /\ phase = "running"
            /\ phase' = "returned"
            /\ UNCHANGED <<continuations, attempt_id, attached>>
LengthWithContinuation == /\ phase = "running"
                          /\ continuations < MaxContinuations
                          /\ (IgnoreAttemptCheck \/ attempt_id = 0)
                          /\ continuations' = continuations + 1
                          /\ attached' = TRUE
                          /\ UNCHANGED <<attempt_id, phase>>
LengthNoContinuation == /\ phase = "running"
                        /\ phase' = "returned"
                        /\ UNCHANGED <<continuations, attempt_id, attached>>
LengthWindowOverflow == /\ phase = "running"
                        /\ phase' = "returned"
                        /\ UNCHANGED <<continuations, attempt_id, attached>>
GuardRetry == /\ phase = "running"
              /\ attempt_id < MaxAttempts
              /\ attempt_id' = attempt_id + 1
              /\ attached' = FALSE
              /\ UNCHANGED <<continuations, phase>>
GuardFail == /\ phase = "running"
             /\ attempt_id >= MaxAttempts
             /\ phase' = "failed"
             /\ UNCHANGED <<continuations, attempt_id, attached>>
ContinuationRejected == /\ phase = "running"
                         /\ attached = TRUE
                         /\ phase' = "returned"
                         /\ UNCHANGED <<continuations, attempt_id, attached>>
Stay == /\ phase \in {"returned", "failed"}
        /\ UNCHANGED vars
Next == Complete \/ LengthWithContinuation \/ LengthNoContinuation
        \/ LengthWindowOverflow \/ GuardRetry \/ GuardFail \/ ContinuationRejected \/ Stay
ContinuationRule == continuations <= MaxContinuations
                    /\ (attempt_id = 0 \/ attached = FALSE)
TerminalCheck == phase \in {"running", "returned", "failed"}
                 /\ (phase = "running" => continuations <= MaxContinuations
                                     /\ attempt_id <= MaxAttempts)
===============================================================================

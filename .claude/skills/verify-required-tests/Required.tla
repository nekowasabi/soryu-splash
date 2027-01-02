------------------------------ MODULE Required ------------------------------
CONSTANT KeepMissing
\* One automatic handoff: test_a.py and test_b.py were explicitly mandatory.
\* Start after YieldSearch, with an incomplete primary. The candidate under
\* review is locally verified. Other candidates' observations cannot be used.
Required == {"test_a.py", "test_b.py"}
VARIABLES phase, todo, loaded, skipped, passed
vars == <<phase, todo, loaded, skipped, passed>>

Init == /\ phase = "read"
        /\ todo = Required
        /\ loaded = {} /\ skipped = {} /\ passed = {}

\* BlindInput::existing_tests reads the BTreeSet in path order.
reading == phase = "read" /\ todo # {}
path == IF "test_a.py" \in todo THEN "test_a.py" ELSE "test_b.py"
consume == /\ reading
           /\ todo' = todo \ {path}
           /\ UNCHANGED <<phase, passed>>

Load == /\ consume
        /\ loaded' = loaded \cup {path}
        /\ UNCHANGED skipped

\* Nonzero ToolOutput.code or empty stdout, not an error returned by execute.
Unreadable == /\ consume
              /\ skipped' = IF KeepMissing THEN skipped \cup {path} ELSE skipped
              /\ UNCHANGED loaded

Oversize == /\ consume
            /\ skipped' = skipped \cup {path}
            /\ UNCHANGED loaded

\* Search::falsify keeps the original suite if any check or skip survives.
\* A successful alternative is checked against the same frozen suite.
finished == phase = "read" /\ todo = {}
Existing == /\ finished /\ loaded \cup skipped # {}
            /\ phase' = "verify" /\ todo' = loaded
            /\ UNCHANGED <<loaded, skipped, passed>>

Fallback == /\ finished /\ loaded \cup skipped = {}
            /\ phase' = "fallback"
            /\ UNCHANGED <<todo, loaded, skipped, passed>>

\* gate::verify joins each job once, in either order. Only conclusive
\* successes on the selected candidate's original tests count towards passed.
result(test) == /\ phase = "verify" /\ test \in todo
                /\ todo' = todo \ {test}
                /\ UNCHANGED <<phase, loaded, skipped>>
Pass == \E test \in todo : result(test) /\ passed' = passed \cup {test}
FailOrUnknown == \E test \in todo : result(test) /\ UNCHANGED passed

\* All original checks are hard. GateVerdict::satisfies_requirements
\* reduces to these conditions for this suite with no missing output.
Assess == /\ phase = "verify" /\ todo = {}
          /\ phase' = IF loaded # {} /\ skipped = {} /\ loaded = passed
                      THEN "ready" ELSE "held"
          /\ UNCHANGED <<todo, loaded, skipped, passed>>

\* A replacement suite (built-in or generated) can satisfy its own gate.
\* It cannot supply receipts for the two absent mandatory tests.
AlternativeGate == /\ phase = "fallback"
                   /\ phase' = "ready"
                   /\ UNCHANGED <<todo, loaded, skipped, passed>>

\* Only the final returned status is observed, not an atomic file commit.
ReturnComplete == /\ phase = "ready" /\ phase' = "complete"
                  /\ UNCHANGED <<todo, loaded, skipped, passed>>

\* A read Err, no eligible branch, unsuccessful fallback, interruption,
\* conflict or failed post-publication recheck cannot contribute a Complete.
Stop == /\ phase \in {"read", "verify", "fallback", "ready"}
        /\ phase' = "held" /\ UNCHANGED <<todo, loaded, skipped, passed>>
Done == /\ phase \in {"complete", "held"} /\ UNCHANGED vars
Next == Load \/ Unreadable \/ Oversize \/ Existing \/ Fallback
        \/ Pass \/ FailOrUnknown \/ Assess \/ AlternativeGate
        \/ ReturnComplete \/ Stop \/ Done

NoFalseComplete == phase = "complete" => Required \subseteq passed
=============================================================================

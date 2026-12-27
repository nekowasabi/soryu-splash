----------------------------- MODULE Admission -----------------------------
EXTENDS Integers
CONSTANT FirstRootOnly
VARIABLES starter, pending, rejected
vars == <<starter, pending, rejected>>
Jobs == 1..7
Project(j) == IF j <= 3 THEN "A" ELSE "B"
Init == /\ starter = "none"
        /\ pending = Jobs
        /\ rejected = {}
Start == /\ starter = "none"
         /\ starter' \in {"A", "B"}
         /\ UNCHANGED <<pending, rejected>>
Create(j) == /\ starter # "none"
             /\ j \in pending
             /\ pending' = pending \ {j}
             /\ rejected' = IF FirstRootOnly /\ Project(j) # starter
                            THEN rejected \cup {j} ELSE rejected
             /\ UNCHANGED starter
Done == /\ pending = {}
        /\ UNCHANGED vars
Next == Start \/ (\E j \in Jobs: Create(j)) \/ Done
RegisteredJobsAccepted == rejected = {}
=============================================================================

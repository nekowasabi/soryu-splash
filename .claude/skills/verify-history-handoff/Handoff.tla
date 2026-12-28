----------------------------- MODULE Handoff -----------------------------
EXTENDS Integers
CONSTANT KeepNote
VARIABLES phase, note, saved, lane, round
vars == <<phase, note, saved, lane, round>>
Init == /\ phase = "idle"
        /\ note = 0 (* 0 means no note *)
        /\ saved = FALSE
        /\ lane = "free"
        /\ round = 0
(* Trigger: high (HIGH_WATER), early (64000 and recent ratio), repetition. *)
TriggerHigh == /\ phase = "idle" /\ round < 3
               /\ phase' = "high" /\ UNCHANGED <<note, saved, lane, round>>
TriggerEarly == /\ phase = "idle" /\ round < 3
                /\ phase' = "early" /\ UNCHANGED <<note, saved, lane, round>>
TriggerRepetition == /\ phase = "idle" /\ round < 3
                     /\ phase' = "repetition" /\ UNCHANGED <<note, saved, lane, round>>
(* Summary only for high/early when tokens + 4096 <= WINDOW; otherwise no summary. *)
SummaryStart == /\ phase \in {"high", "early"} /\ lane = "free"
                /\ phase' = "summary" /\ lane' = "summary"
                /\ UNCHANGED <<note, saved, round>>
NoSummary == /\ (phase \in {"high", "early"} \/ phase = "repetition") /\ lane = "free"
             /\ phase' = "reconstruct" /\ UNCHANGED <<note, saved, lane, round>>
(* Success replaces the note; failure keeps it only when KeepNote. *)
SummarySuccess == /\ phase = "summary" /\ lane = "summary"
                  /\ phase' = "reconstruct" /\ lane' = "free"
                  /\ note' = IF note = 0 THEN 1 ELSE note + 1
                  /\ saved' = TRUE /\ UNCHANGED round
SummaryFailure == /\ phase = "summary" /\ lane = "summary"
                  /\ phase' = "reconstruct" /\ lane' = "free"
                  /\ note' = IF KeepNote THEN note ELSE 0
                  /\ UNCHANGED <<saved, round>>
(* Cancel during summary ends without reconstruction. *)
SummaryCancel == /\ phase = "summary" /\ lane = "summary"
                 /\ phase' = "done" /\ lane' = "free"
                 /\ UNCHANGED <<note, saved, round>>
Reconstruct == /\ phase = "reconstruct" /\ lane = "free"
               /\ phase' = "main" /\ UNCHANGED <<note, saved, lane, round>>
MainStart == /\ phase = "main" /\ lane = "free"
             /\ phase' = "inferring" /\ lane' = "main"
             /\ UNCHANGED <<note, saved, round>>
MainFinish == /\ phase = "inferring" /\ lane = "main"
              /\ lane' = "free" /\ round' = round + 1
              /\ phase' = IF round + 1 >= 3 THEN "done" ELSE "idle"
              /\ UNCHANGED <<note, saved>>
(* Terminal self-loop so deadlock is checked only outside done. *)
Done == /\ phase = "done" /\ UNCHANGED vars
Next == TriggerHigh \/ TriggerEarly \/ TriggerRepetition \/ SummaryStart \/
        NoSummary \/ SummarySuccess \/ SummaryFailure \/ SummaryCancel \/
        Reconstruct \/ MainStart \/ MainFinish \/ Done
NotePreserved == saved => note # 0
LaneOK == (phase = "summary" => lane = "summary") /\
          (phase = "inferring" => lane = "main") /\
          (phase \in {"idle", "high", "early", "repetition", "reconstruct", "main", "done"} => lane = "free")
RoundOK == round \in 0..3
Invariant == NotePreserved /\ LaneOK /\ RoundOK
=============================================================================

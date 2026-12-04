------------------------------ MODULE RustCache ------------------------------
EXTENDS Naturals, Sequences

CONSTANT Fault

\* A Cargo plan with a library, an application and an independent package.
\* The integration test reads its harness and the published application
\* binary (CARGO_BIN_EXE_*). A feature adds a dependency on the other package.
Order == <<"lib", "other", "bin", "harness", "integration", "doctest", "other-test">>
Nodes == {Order[i] : i \in 1..Len(Order)}
Compilers == {"lib", "other", "bin", "harness"}
Packages == {"lib", "app", "other"}

Package(n) ==
    CASE n \in {"lib", "doctest"} -> "lib"
      [] n \in {"other", "other-test"} -> "other"
      [] OTHER -> "app"

\* The reads required by Cargo and the expected selection, independent of
\* the edges recorded by the planner or the inputs used by the cache key.
CargoReads(n, s) ==
    CASE n = "bin" -> IF s.feature THEN {"lib", "other"} ELSE {"lib"}
      [] n = "harness" -> {"lib"}
      [] n = "integration" -> {"harness", "bin"}
      [] n = "doctest" -> {"lib"}
      [] n = "other-test" -> {"other"}
      [] OTHER -> {}

CargoUnits(s) ==
    (IF "app" \in s.selected
     THEN {"lib", "bin", "harness", "integration"} \cup (IF s.feature THEN {"other"} ELSE {})
     ELSE {})
    \cup (IF "lib" \in s.selected THEN {"lib", "doctest"} ELSE {})
    \cup (IF "other" \in s.selected THEN {"other", "other-test"} ELSE {})

\* Inputs supplied to a step by Cargo and the module. The model includes a
\* Rust source edit that leaves output unchanged (comment) and an immutable
\* incremental baseline whose bytes are allowed to affect a dev artifact.
Local(n, s) ==
    [ command   |-> <<n, IF n = "bin" THEN s.feature ELSE FALSE,
                         n \in Compilers /\ s.optimize, n = "bin" /\ s.metadataOnly>>,
      toolchain |-> s.toolchain,
      source    |-> IF n \in Compilers THEN s.source[Package(n)] ELSE 0,
      comment   |-> IF n = "lib" THEN s.comment ELSE 0,
      primary   |-> n \in Compilers /\ Package(n) \in s.selected,
      generated |-> IF n = "lib" THEN s.generated ELSE 0,
      registry  |-> IF n = "lib" THEN s.registry ELSE 0,
      seed      |-> IF n = "bin" THEN s.head ELSE 0,
      body      |-> IF n = "lib" THEN s.body ELSE 0,
      fixture   |-> IF n = "integration" THEN s.fixture ELSE 0,
      runtime   |-> IF n = "integration" THEN s.runtime ELSE 0 ]

ArtifactRole(n, s) ==
    CASE n = "integration" -> 3
      [] n = "bin" /\ s.metadataOnly -> 1
      [] OTHER -> 2

Read(n, s, output) == output[ArtifactRole(n, s)]

\* Symbolic bytes and diagnostics. A missing read is distinguishable from
\* every real artifact, and a source comment has no effect on this fixture.
Execute(n, s, inputs) ==
    LET local == Local(n, s)
        read == [d \in CargoReads(n, s) |-> IF d \in DOMAIN inputs THEN Read(n, s, inputs[d]) ELSE <<"absent">>]
        effective == [local EXCEPT !.comment = 0, !.primary = IF n = "lib" THEN FALSE ELSE @]
        output == <<"artifact", effective, read>>
    IN IF n \in Compilers
       THEN <<<<"metadata", [effective EXCEPT !.body = 0, !.seed = 0], read>>,
              output, <<"executable", effective, read>>>>
       ELSE <<"test result", effective, read>>

Pending == <<"pending">>
Blank == [n \in Nodes |-> Pending]
RECURSIVE CleanUpTo(_, _)
CleanUpTo(i, s) ==
    IF i = 0 THEN Blank
    ELSE LET n == Order[i]
             built == CleanUpTo(i - 1, s)
         IN [built EXCEPT ![n] = Execute(n, s, built)]
Clean(s) == CleanUpTo(Len(Order), s)

\* compiler/main.dang: requiredUnits walks the recorded plan backwards,
\* adding each selected unit's dependencies before it reaches them.
RecordedReads(n, s) ==
    IF Fault = "missing-binary-edge" /\ n = "integration"
    THEN CargoReads(n, s) \ {"bin"}
    ELSE CargoReads(n, s)

RECURSIVE SelectUnits(_, _, _)
SelectUnits(i, s, selected) ==
    IF i = 0 THEN selected
    ELSE LET n == Order[i]
         IN IF ~(Fault = "missing-doctest" /\ n = "doctest")
               /\ (Package(n) \in s.selected \/ n \in selected)
            THEN SelectUnits(i - 1, s, selected \cup {n} \cup RecordedReads(n, s))
            ELSE SelectUnits(i - 1, s, selected)

\* Candidate key contract. Mutations exercise the safety and reuse gates
\* independently. The current broad selection container resembles
\* scope-in-key. recipe-in-key models a dependency ID that hashes the
\* producer's recipe even when its output bytes are equal.
Projected(n, s) ==
    LET local == Local(n, s)
    IN CASE Fault = "missing-primary" -> [local EXCEPT !.primary = FALSE]
         [] Fault = "missing-toolchain" -> [local EXCEPT !.toolchain = 0]
         [] Fault = "missing-command" -> [local EXCEPT !.command[3] = FALSE]
         [] Fault = "missing-source" -> [local EXCEPT !.source = 0]
         [] Fault = "missing-generated" -> [local EXCEPT !.generated = 0]
         [] Fault = "missing-registry" -> [local EXCEPT !.registry = 0]
         [] Fault = "missing-seed" -> [local EXCEPT !.seed = 0]
         [] Fault = "missing-fixture" -> [local EXCEPT !.fixture = 0]
         [] Fault = "missing-runtime" -> [local EXCEPT !.runtime = 0]
         [] OTHER -> local

Key(n, s, inputs) ==
    << Projected(n, s),
       [d \in RecordedReads(n, s) |->
           CASE Fault = "recipe-in-key" -> <<Read(n, s, inputs[d]), Local(d, s)>>
             [] Fault = "link-in-metadata-key" /\ ArtifactRole(n, s) = 1 -> inputs[d][2]
             [] Fault = "metadata-in-link-key" /\ ArtifactRole(n, s) = 2 -> inputs[d][1]
             [] OTHER -> Read(n, s, inputs[d])],
       IF Fault = "scope-in-key" THEN s.selected ELSE {} >>

\* Start with a clean answer for a previous request. Explore every pair
\* drawn from the initial snapshot, one prior change and one further change.
\* This includes a cold cache, selection changes, edit/repair/revert and
\* committing already-built source without changing its bytes.
Base ==
    [selected |-> Packages, source |-> [p \in Packages |-> 0], head |-> 0,
     toolchain |-> 0, feature |-> FALSE, optimize |-> FALSE, comment |-> 0, generated |-> 0,
     registry |-> 0, fixture |-> 0, body |-> 0, metadataOnly |-> TRUE, runtime |-> 0]

Edits(s) ==
    {s, [s EXCEPT !.head = s.source["app"]],
        [s EXCEPT !.toolchain = 1 - @], [s EXCEPT !.feature = ~@], [s EXCEPT !.optimize = ~@],
        [s EXCEPT !.comment = 1 - @], [s EXCEPT !.generated = 1 - @],
        [s EXCEPT !.registry = 1 - @], [s EXCEPT !.fixture = 1 - @],
        [s EXCEPT !.body = 1 - @], [s EXCEPT !.metadataOnly = ~@],
        [s EXCEPT !.runtime = 1 - @]}
    \cup {[s EXCEPT !.source[p] = 1 - @] : p \in Packages}
    \cup {[s EXCEPT !.selected = p] : p \in SUBSET Packages}

VARIABLES before, request, position, actual, rebuilt
vars == <<before, request, position, actual, rebuilt>>

Init ==
    /\ before \in Edits(Base)
    /\ request \in {s \in Edits(before) : s.selected # {}}
    /\ position = 1
    /\ actual = Blank
    /\ rebuilt = {}

Advance ==
    /\ position <= Len(Order)
    /\ LET n == Order[position]
           needed == SelectUnits(Len(Order), request, {})
           previous == Clean(before)
           hit == n \in CargoUnits(before) /\ Key(n, before, previous) = Key(n, request, actual)
           supplied == [d \in RecordedReads(n, request) |-> actual[d]]
       IN /\ actual' = IF n \notin needed THEN actual
                        ELSE [actual EXCEPT ![n] = IF hit THEN previous[n] ELSE Execute(n, request, supplied)]
          /\ rebuilt' = IF n \in needed /\ ~hit THEN rebuilt \cup {n} ELSE rebuilt
    /\ position' = position + 1
    /\ UNCHANGED <<before, request>>

Next == Advance \/ (position > Len(Order) /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars

PlanComplete ==
    SelectUnits(Len(Order), request, {}) = CargoUnits(request)

CacheSound ==
    LET expected == Clean(request)
    IN \A n \in Nodes : actual[n] # Pending => actual[n] = expected[n]

\* The reuse oracle uses the independently specified Cargo reads and
\* clean artifact bytes. It catches an unnecessarily wide cache key.
SameInputs(n) ==
    /\ Local(n, before) = Local(n, request)
    /\ CargoReads(n, before) = CargoReads(n, request)
    /\ LET previous == Clean(before)
           expected == Clean(request)
       IN \A d \in CargoReads(n, request) : Read(n, before, previous[d]) = Read(n, request, expected[d])

ReuseUnchanged ==
    \A n \in rebuilt \cap CargoUnits(before) : ~SameInputs(n)

EmitsEveryUnit ==
    position > Len(Order) => {n \in Nodes : actual[n] # Pending} = CargoUnits(request)

=============================================================================

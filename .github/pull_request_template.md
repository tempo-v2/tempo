## Why

Describe the concrete problem and the resulting behavior.

## Changes

Identify the changed owners and the old paths removed.

## Verification

Name the executed checks, their results and evidence. Distinguish source review,
runtime testing and installation. For changed boundaries, include the failing
negative probe and the passing result after restoring the corrected source.

## Architecture evidence

Follow the [required evidence contract](https://github.com/tempo-v2/.planning/blob/main/agent-guidance/pr-architecture-evidence.md).
Every PR must account for the complete changed-file inventory and exact current
base/head revisions and the tested proposed merge tree. Include the before/after data-flow and dependency graphs,
their computed edge delta, source/owner mappings for dependency and data-flow edges, and authority for
every changed dependency. Identify workflow, checker, policy, template, capability/allowed-edge and
boundary-test changes in `guard_changes`, including tests embedded in source.

Put the structured JSON record between `tempo-architecture-evidence` HTML-comment
markers using the format in the contract. Generate the diagram block with
`python3 .planning/scripts/check_pr_architecture.py --render RECORD.json` from an
assembled workspace; inside Planning, omit the `.planning/` prefix. Paste the
complete generated block below the record. Do not redraw a different graph.

An unchanged-boundary claim still needs diagrams, an empty dependency delta and
a file-by-file explanation. Documentation that changes authority or a guard is
not automatically architecture-neutral. Missing, stale or contradictory evidence
blocks acceptance; “no circular dependencies” alone is insufficient.

<!-- Insert the complete structured record and generated diagram block here. -->

## Independent source review

Identify the reviewer and the reviewed base/head. Explain how the review checked
the graph against actual imports, calls, state ownership, SQL, callbacks and
recovery paths. A validator pass proves the declared graph; it does not establish
that the declaration includes every dependency in the code. Record material
unknowns as blockers.

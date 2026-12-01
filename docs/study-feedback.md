# Shared exercise feedback

Study has one answer-feedback presentation for single-answer cards, contextual
opening exercises and published tactical solutions. Tactics pack play uses the
same presentation. Sharing only the chessboard or page layout is insufficient.

## Visible behavior

- A missed or revealed answer is visible immediately on the existing board,
  marked in green and named in chess notation. A finished single-answer or
  tactical exercise demonstrates the answer. A continuing opening exercise
  guides its correction with `Play <move>` and the existing correction action.
- `ExerciseFeedback` owns result status and answer notation; `moveShapes` owns
  the answer arrow and destination ring. `answerPresentation` demonstrates a
  validated issued answer without submitting another move.
- All exercise prompts use **Reveal answer**. Completed Study cards use
  **Next card**. Opening continuation and Tactics pack navigation retain their
  activity-specific purpose. Correct scheduled results show **Good**; ungraded
  context and automatic replay must never acquire a Good label or assessment.
- Repeat-placement hints and a solution-browser toggle are absent. Correct
  results retain their existing automatic continuation and visibility, overlay,
  pending-command and failure holds.
- New replies and resumed accepted results use the same rendering path.

## Removed production path

`PuzzleBoard` no longer imports or mounts `Replay`. Its solution cursor,
solution-controls portal, Show solution / Back to result toggle, repeat-result
annotations and solution-visibility callbacks are deleted. Study's associated
review state and the unused Tactics restoration flag are deleted as well.
There is no preference, feature flag, retained-session branch or error fallback
that can reopen this interaction.

The generic `Replay` component remains for explicit browsing in Games and
Library. Automatic playback of already-covered opening context is also a
supported activity. Neither is an alternative answer-feedback path.

## Ownership and recovery contract

The UI consumes the validated immutable activity reply. It can read that
exercise's position, answer moves and accepted result; it does no catalog,
provider, engine or database work. Presentation writes only local rendering
state. Showing or restoring a correction sends zero grading or progression
commands. Existing decoders, durable command journals and server receipts
remain the authority for acceptance and retry.

For a missed tactical decision, the source is the failed position and
`solution.moves[step]`. For a solved tactic, the answer is the final learner
move; an optional final opponent reply remains on the authoritative final
board. Single-answer feedback requires an explicit `display_move` belonging
to the issued answers. An incomplete reply stays retryable; the UI does not
guess another answer or switch to a retired controller.

Opening position grades, whole-tactic grades, exact command replay and queue
repeat placement keep their existing owners. This change introduces no schema,
new API, scheduler, answer source or live Learning migration.

## Verification

`node tools/qualify_study_feedback.cjs` mounts the production client with
controlled HTTP responses. It checks correction visibility and absence of the
removed controls through the actual consumer, including fresh and restored
results, later-step misses, malformed-response recovery and command counts.
It is a UI contract test, not a substitute for real SQLite grading tests.

Existing server-backed qualification continues to exercise the unchanged
durable progression and recovery protocols. No test should retain an obsolete
production path solely to preserve historical controls or assertions.

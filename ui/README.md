# Study and pasted-game review

Start with the operation you need. Paths below are relative to `ui/`. Run one test file with `node --test <file>`.

| Operation | Source | Mounted test |
| --- | --- | --- |
| Study totals, stale counts and Add cards | `src/study_counts.jsx` | `study-counts.test.js` |
| Current and Context visibility, timeouts and retries | `src/study_reads.js` | `study-availability.test.js` |
| Validate an issued activity or settle an Answer | `src/study_reply.js` | `study-journal-recovery-boundary.test.js`, `study-counts.test.js` |
| Resume the displayed attempt or retry Next | `resumeStudy`, `requestNext` in `src/study.jsx` | `study-card-actions.test.js`, `study-counts.test.js` |
| Reopen a review or reconcile an uncertain command | `src/paste_checkpoint.js` | `paste-review.test.js` |
| Import browser-only progress | `src/paste_legacy.js` | `tests/paste-legacy.js` |
| Compare with the repertoire or follow job progress | `Lookup`, `useScan` in `src/paste_review.jsx` | `tests/paste-lookup.js`, `tests/paste-progress.js` |
| Practise a move on the review board | `src/paste_board.jsx` | `tests/paste-board.js` |

After a confirmed Answer, retry only Next. An uncertain Answer keeps its original journal entry. In pasted-game review, the server owns ongoing progress. A hidden tab can stop polling while a journaled command settles.

`node --test paste-review.test.js paste-save.test.js` includes all pasted-game groups. See [verification](../docs/verification.md) for the full checks.

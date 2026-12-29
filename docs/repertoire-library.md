# Repertoire library

Openings → Library lists repertoires by their saved names and practice colors.
**Browse moves** opens one repertoire’s saved lines. Selecting a line shows
the starting board and move controls. The position is local to the view.
Narrow screens place a return to the saved lines above the replay. A draft
  parked while browsing retains its original destination and can be resumed.

**Rename** changes the display name of one existing repertoire. The catalog
owns this name, stored in the existing `repertoire_choices.example_line`
column, prefilled from the repertoire’s first line on creation. An upgrade
preserves the stored name and initializes its separate name revision to zero.
Authored line names, repertoire identities, routes, opening reply revisions,
and Learning facts have their own lifetimes. Repertoire selectors use the
saved display name on their next read.
Browse always shows that name in the selector, matches and edit buttons,
even during a blind exercise. A name may itself mention a move. Protected
replies and their continuation lines remain hidden.

## Interactive operations

- Browse reads the existing repertoire page (up to 50 choices) and one page
  of active saved lines (up to 100) for the selected repertoire ID and color.
  The indexed line cursor is the last line ID. The line page reads saved
  routes, labels and edit revisions plus dataset identity. It performs no PGN
  interpretation, provider or engine calls, or writes. The optional reader
  allows one physical query per lane, 250 ms including admission and
  serialization, two million SQL VM steps and a 2 MiB reply.
- Rename POSTs the profile dataset, addressed repertoire and color, a
  128-bit request ID, the expected name revision and a trimmed name of
  1–160 Unicode scalar values after trimming. The HTTP body limit is 4 KiB. The sole writer checks the
  dataset, exact prior command receipt and one indexed repertoire row. A new
  acceptance updates that row's name and revision and inserts one receipt in
  the same transaction. Replay returns the receipt with zero writes. Stale
  names return the current name and revision for explicit resubmission.
  Writer admission allows eight queued proposals, at most seven foreground
  proposals and up to two seconds to claim. A claimed rename is allowed to
  settle. Invalid inputs and a missing or different profile produce typed
  rejections.
- The mounted library takes its dataset from application context, reads the
  repertoire page on entry, and reads one addressed line page only when a
  repertoire is selected. The selected repertoire and page cursor identify the
  read. New authoring and accepted edits invalidate affected lists; rename
  acceptance updates the displayed name from the result and a recovered
  receipt triggers an addressed name refresh. An older page response preserves
  a newer name revision for the same repertoire and color. Disposable reads
  cancel on hide, query change or unmount. Repertoire choices and names do
  not poll. While visible, the selected saved-line list and personal puzzle
  list recheck every five seconds and on Study notifications or return.
  Invalidation conceals stale rows immediately. Combine notifications and
  wait for the previous fetch and decoding to settle before refreshing the
  same list. Keep later pages only while their disclosure basis matches.
  Pending name
  saves retain the exact request in the current browser profile until a
  conclusive response. Unreadable journal data is retained, and the affected
  rename or line edit reports unavailable with an explicit recheck. A known
  accepted server result is acknowledged independently of browser cleanup.
  Cleanup compares the exact retained bytes. Its local retry sends no server
  command. Reload can still replay the original command through its durable
  receipt. A pending rename leaves repertoire browsing and replay usable.
  Later rename responses update the addressed name and scope their feedback
  to the originating view.
- The browser's all-lines list and its unscoped production GET are removed.
  The existing addressed line editor and Replay are the mounted consumers.
  The Games miss command verifies repertoire identity and color without
  consulting repertoire names or name revisions.

# Daily Queue settings

Queue owns the daily targets, independent pause flags and opening order in
`new_opening_settings`. A read returns the current values, dataset identity
and monotone revision. The Settings client
submits that observed identity and revision with its complete draft. The single
writer validates limits and compares both before updating the addressed row;
each settings update advances its revision in the same transaction. The write
uses the ordinary bounded foreground admission and transaction path and does no
history scan. A stale revision or dataset returns a typed conflict with current
values and causes no write. The browser retains the draft; adopting a newer
revision for a deliberate retry requires a user action. A lost response may be
retried with the same revision, but the accepted write's advanced revision causes
a conflict instead of silently restoring old values after a later save.

Daily targets accept non-negative whole numbers within the exact integer range
of the Settings JSON client. The first preparation of a Study day freezes its
targets and opening order. Saving a pause change only updates the settings row
and invalidates the prepared order. The background planner then excludes
uncommitted introductions of the paused kind and declines Add New for that kind.
Existing attempts, commitments, retries and due reviews remain eligible. Resume
uses the same frozen allowance, including any already charged slots. Capture and
game work retain their existing independent admission policies. Large new lanes
use staged rows and a short publication transaction. Tactic introductions and
tactic Add New read one indexed page per preparation turn and continue from
the last staged address under the same Queue basis. The next page can resume
after an admission timeout. A changed day, eligible pool, commitments or lane
head invalidates the unfinished generation. Publication verifies the staged
count and the live pause flag before switching the lane head.

Provider usernames use their existing installation-owned path. A delayed read
cannot replace an edited field or a newer confirmed save. The opening move pause
remains an installation preference and is not scoped to a dataset.

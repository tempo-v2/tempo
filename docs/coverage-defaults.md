# Priority gap destinations

Settings owns one list per dataset, initially empty on creation or upgrade to
schema 121. In Settings, choose **Coverage defaults → Manage defaults**, enter
a single legal line such as `1.e4`, choose the repertoire and add the default.
The repertoire determines the learner's color. From Priority gaps, select a
destination and choose **Make default for this line**. Shorten the recorded
line to the desired prefix and confirm. Replacing a default changes future
suggestions. A manual selection applies only to that gap visit.

Priority gaps considers eligible targets from its published row. A unique
existing recommendation wins, then the longest exact prefix of the recorded
standard-start moves for that color with an eligible target, then the sole
eligible target. Otherwise ask. An eligible variant must match both its own
identity and base. Never infer from a title, guess an opening, or match a
different move order by final position. The selector runs on opening each
gap, including automatic advance. An initial late result can fill an empty
picker. No settings response replaces a populated picker or an unresolved
command. Scoped scans, disclosure, ranking, eligibility, preview, signed save,
and journal recovery continue to use their existing contracts.

## Settings operation

GET and POST `/api/settings/coverage-defaults` use the existing interactive
Settings read lane and foreground writer respectively. GET reads metadata
and the singleton. POST compares observed dataset and revision in one
transaction, validates an addressed repertoire and optional variant through
their owners, and updates only that singleton. A null index appends. An
existing index edits, or removes with an explicit null rule. Stale changes
require a reload. An uncertain response can be checked by reloading and the
old revision cannot apply twice. The server checks canonical UCI with Chess.
The UI renders SAN and accepts numbered moves. Limit 4 KiB per change, 32
rules of up to 32 plies, 64 KiB stored JSON. Each edit requires at most two
dataset reads, one settings read, two destination lookups and one update.
No preview, opening content, Learning or Coverage writes.

Use application context for dataset identity. Read once when Priority gaps
mounts or Manage defaults opens, retire the Settings editor on hide, refresh on
visibility return or explicit retry, cancel on hide/unmount and use the
confirmed response after a change. No polling. Only the Settings editor
pages repertoire choices and reads variants for its selected book. A failed
initial read leaves ordinary gap selection available. A dataset change cannot
reuse another dataset's settings. No installation-specific defaults are seeded.

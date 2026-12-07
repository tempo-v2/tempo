# Daily Queue settings

Queue owns the four preferences in `new_opening_settings`. A read returns the
current values, dataset identity and monotone revision. The Settings client
submits that observed identity and revision with its complete draft. The single
writer validates limits and compares both before updating the addressed row;
each settings update advances its revision in the same transaction. The write
uses the ordinary bounded foreground admission and transaction path and does no
history scan. A stale revision or dataset returns a typed conflict with current
values and causes no write. The browser retains the draft; adopting a newer
revision for a deliberate retry requires a user action. A lost response may be
retried with the same revision, but the accepted write's advanced revision causes
a conflict instead of silently restoring old values after a later save.

Provider usernames use their existing installation-owned path. A delayed read
cannot replace an edited field or a newer confirmed save. The opening move pause
remains an installation preference and is not scoped to a dataset.

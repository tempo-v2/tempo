-- Queue-owned due snapshot basis; the new-card high-water is untouched.
CREATE TABLE IF NOT EXISTS review_schedule_rebase (
    day TEXT PRIMARY KEY,
    sequence INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

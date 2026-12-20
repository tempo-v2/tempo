-- Finite intake cursor and durable deferred addresses. No Learning history is
-- altered by installation of this owner-side staging state.
CREATE INDEX capture_recall_backfill_cards ON cards(id)
    WHERE kind='tactic' AND tactic_captured=1;
CREATE TABLE capture_recall_backfill_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    cursor TEXT NOT NULL,
    scan_done INTEGER NOT NULL CHECK(scan_done IN (0,1)),
    next_retry INTEGER NOT NULL CHECK(next_retry>=0),
    next_lane INTEGER NOT NULL CHECK(next_lane BETWEEN 0 AND 2)
) STRICT;
INSERT INTO capture_recall_backfill_state VALUES(1,'',0,0,0);
CREATE TABLE capture_recall_backfill_pending (
    -- The worker resolves and validates this address when it drains the
    -- marker. An FK would make unrelated Catalog card writes read optional
    -- backfill state during SQLite statement preparation.
    card TEXT PRIMARY KEY,
    retry INTEGER NOT NULL UNIQUE CHECK(retry>=0),
    reason TEXT NOT NULL CHECK(reason IN ('inactive','active_unresolved'))
) STRICT, WITHOUT ROWID;
CREATE INDEX capture_recall_backfill_retry ON capture_recall_backfill_pending(retry,card);
CREATE INDEX capture_recall_backfill_unresolved ON capture_recall_backfill_pending(reason,card);

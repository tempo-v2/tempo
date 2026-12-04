-- Study classifies new receipts when it accepts a legal graded play. Existing
-- receipts stay unchanged and are verified individually during backfill.
ALTER TABLE opening_session_receipt ADD COLUMN play_repertoire TEXT;
ALTER TABLE opening_session_receipt ADD COLUMN play_color TEXT;
CREATE INDEX opening_session_play_scope ON opening_session_receipt(play_repertoire,play_color)
    WHERE play_repertoire IS NOT NULL;

CREATE TABLE opening_study_play_boundary (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    legacy_through INTEGER NOT NULL
) STRICT;
INSERT INTO opening_study_play_boundary
SELECT 1,coalesce(max(rowid),0) FROM opening_session_receipt;

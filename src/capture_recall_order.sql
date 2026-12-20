-- Queue projection coverage is addressed by card and publication version.
-- Absence is an uncovered captured card, never evidence of completion.
CREATE TABLE queue_capture_recall_coverage (
    card TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    generation INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Persist the exact obligation selected by the prepared order and lease.
ALTER TABLE study_order_entry ADD COLUMN recall_generation INTEGER;
ALTER TABLE queue_issued ADD COLUMN recall_generation INTEGER;
-- Queue-core recovery generation stays writable when the disposable source is unavailable.
ALTER TABLE queue_state ADD COLUMN capture_refresh_generation INTEGER NOT NULL DEFAULT 0 CHECK(capture_refresh_generation>=0);
ALTER TABLE study_completion_clock ADD COLUMN capture_pending INTEGER NOT NULL DEFAULT 0 CHECK(capture_pending>=0);
-- Opaque accepted attempt identities bridge Learning intake without reading it.
ALTER TABLE study_completion_clock ADD COLUMN capture_intake_pending INTEGER NOT NULL DEFAULT 0 CHECK(capture_intake_pending>=0);
CREATE TABLE queue_capture_intake_tracking (
    attempt INTEGER PRIMARY KEY CHECK(attempt>0)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER queue_capture_intake_tracking_insert AFTER INSERT ON queue_capture_intake_tracking BEGIN
    UPDATE study_completion_clock SET capture_intake_pending=capture_intake_pending+1 WHERE singleton=1;
END;
CREATE TRIGGER queue_capture_intake_tracking_delete AFTER DELETE ON queue_capture_intake_tracking BEGIN
    UPDATE study_completion_clock SET capture_intake_pending=capture_intake_pending-1 WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_count_insert AFTER INSERT ON queue_capture_recall BEGIN
    UPDATE study_completion_clock SET capture_pending=capture_pending+1 WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_count_delete AFTER DELETE ON queue_capture_recall BEGIN
    UPDATE study_completion_clock SET capture_pending=capture_pending-1 WHERE singleton=1;
END;

-- A source-specific view is staged under the same generation as the mixed
-- Study order. It is never authoritative until the common head is published.
-- Captured practice advances independently of the mixed Study cursor.
CREATE TABLE queue_capture_recall_window (
    generation INTEGER NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
    card TEXT NOT NULL,
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    recall_generation INTEGER,
    pending_after INTEGER,
    pending_accepted_at INTEGER,
    obligation INTEGER,
    affects_kind_order INTEGER NOT NULL CHECK(affects_kind_order IN (0,1)),
    PRIMARY KEY(generation,ordinal),
    UNIQUE(generation,card)
) STRICT, WITHOUT ROWID;
CREATE TABLE queue_capture_recall_window_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    head INTEGER,
    cursor INTEGER NOT NULL CHECK(cursor >= 0),
    size INTEGER NOT NULL CHECK(size >= 0),
    basis INTEGER,
    day TEXT,
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1)),
    change_generation INTEGER NOT NULL DEFAULT 0 CHECK(change_generation>=0),
    published_generation INTEGER NOT NULL DEFAULT 0 CHECK(published_generation>=0),
    next_generation INTEGER NOT NULL DEFAULT 0 CHECK(next_generation<=0),
    stage_generation INTEGER,
    next_due INTEGER,
    recovery_generation INTEGER NOT NULL DEFAULT 0 CHECK(recovery_generation>=0)
) STRICT;
INSERT INTO queue_capture_recall_window_state VALUES(1,NULL,0,0,NULL,NULL,0,0,0,0,NULL,NULL,0);
CREATE TABLE queue_capture_recall_window_stage (
    generation INTEGER PRIMARY KEY,
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1)),
    source_generation INTEGER NOT NULL CHECK(source_generation>=0),
    next_due INTEGER
) STRICT;

-- The same background order capture publishes an independent Games source
-- head. It does not consume the mixed Study cursor.
CREATE TABLE queue_games_window (
    generation INTEGER NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal>=0),
    card TEXT NOT NULL,
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    due INTEGER NOT NULL CHECK(due IN (0,1)),
    PRIMARY KEY(generation,ordinal)
) STRICT, WITHOUT ROWID;
CREATE TABLE queue_games_window_stage (
    generation INTEGER PRIMARY KEY,
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1)),
    next_due INTEGER
) STRICT;
CREATE TABLE queue_games_window_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    head INTEGER, cursor INTEGER NOT NULL CHECK(cursor>=0),
    size INTEGER NOT NULL CHECK(size>=0), basis INTEGER, day TEXT,
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1)),
    retry_at INTEGER NOT NULL DEFAULT 0,
    next_due INTEGER,
    source_generation INTEGER,
    next_generation INTEGER NOT NULL DEFAULT 0 CHECK(next_generation<=0),
    stage_generation INTEGER
) STRICT;
INSERT INTO queue_games_window_state VALUES(1,NULL,0,0,NULL,NULL,0,0,NULL,NULL,0,NULL);

-- Any addressed admission, restart, withdrawal or coverage change fences the
-- prepared order. The published head stays present until normal rebuild.
CREATE TRIGGER queue_recall_insert_fence AFTER INSERT ON queue_capture_recall BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_update_fence AFTER UPDATE ON queue_capture_recall BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_delete_fence AFTER DELETE ON queue_capture_recall BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_coverage_insert_fence AFTER INSERT ON queue_capture_recall_coverage BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_coverage_update_fence AFTER UPDATE ON queue_capture_recall_coverage BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;
CREATE TRIGGER queue_recall_coverage_delete_fence AFTER DELETE ON queue_capture_recall_coverage BEGIN
    UPDATE queue_capture_recall_window_state SET change_generation=change_generation+1
      WHERE singleton=1;
END;

-- Queue-owned eligibility facts; ordinary availability updates maintain the
-- partial indexes directly and do not invoke a capture-specific trigger.
ALTER TABLE prepared_queue ADD COLUMN capture_base_enabled INTEGER NOT NULL DEFAULT 0 CHECK(capture_base_enabled IN (0,1));
ALTER TABLE prepared_queue ADD COLUMN capture_pending_after INTEGER;
ALTER TABLE prepared_queue ADD COLUMN capture_pending_accepted_at INTEGER;
ALTER TABLE prepared_queue ADD COLUMN capture_pending_obligation INTEGER;
CREATE INDEX queue_capture_base_priority ON prepared_queue(capture_pending_after,capture_pending_accepted_at,card_id)
 WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND capture_pending_after < -1;
CREATE INDEX queue_capture_base_due ON prepared_queue(due_at,card_id)
 WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND reserved=0;
CREATE INDEX queue_capture_base_unseen ON prepared_queue(availability_version,card_id)
 WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND reserved=0 AND due_at IS NULL;

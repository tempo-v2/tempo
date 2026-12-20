-- Queue projection coverage is addressed by card and publication version.
-- Absence is an uncovered captured card, never evidence of completion.
CREATE TABLE queue_capture_recall_coverage (
    card TEXT PRIMARY KEY REFERENCES cards(id),
    version TEXT NOT NULL,
    generation INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Persist the exact obligation selected by the prepared order and lease.
ALTER TABLE study_order_entry ADD COLUMN recall_generation INTEGER;
ALTER TABLE queue_issued ADD COLUMN recall_generation INTEGER;

-- A source-specific view is staged under the same generation as the mixed
-- Study order. It is never authoritative until the common head is published.
-- Captured practice advances independently of the mixed Study cursor.
CREATE TABLE queue_capture_recall_window (
    generation INTEGER NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
    card TEXT NOT NULL REFERENCES cards(id),
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    recall_generation INTEGER NOT NULL,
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
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1))
) STRICT;
INSERT INTO queue_capture_recall_window_state VALUES(1,NULL,0,0,NULL,NULL,0);
CREATE TABLE queue_capture_recall_window_stage (
    generation INTEGER PRIMARY KEY,
    scan_pending INTEGER NOT NULL CHECK(scan_pending IN (0,1))
) STRICT;

-- Any addressed admission, restart, withdrawal or coverage change fences the
-- prepared order. The published head stays present until normal rebuild.
CREATE TRIGGER queue_recall_insert_fence AFTER INSERT ON queue_capture_recall BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
CREATE TRIGGER queue_recall_update_fence AFTER UPDATE ON queue_capture_recall BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
CREATE TRIGGER queue_recall_delete_fence AFTER DELETE ON queue_capture_recall BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
CREATE TRIGGER queue_recall_coverage_insert_fence AFTER INSERT ON queue_capture_recall_coverage BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
CREATE TRIGGER queue_recall_coverage_update_fence AFTER UPDATE ON queue_capture_recall_coverage BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;
CREATE TRIGGER queue_recall_coverage_delete_fence AFTER DELETE ON queue_capture_recall_coverage BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
END;

-- Only currently covered captured cards without a pending confirmation enter
-- the ordinary capture lane. All maintenance is one addressed card.
CREATE TABLE queue_capture_base_offer (
    card TEXT PRIMARY KEY REFERENCES cards(id),
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    due_at INTEGER,
    reserved INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX queue_capture_base_due ON queue_capture_base_offer(due_at,card) WHERE reserved=0;
CREATE INDEX queue_capture_base_unseen ON queue_capture_base_offer(availability,card) WHERE due_at IS NULL AND reserved=0;

CREATE TRIGGER queue_capture_base_prepared_queue_insert AFTER INSERT ON prepared_queue BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=new.card_id;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card_id AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_prepared_queue_update AFTER UPDATE ON prepared_queue BEGIN
    UPDATE queue_capture_recall SET availability=new.availability_version,schedule=new.schedule_version
      WHERE card=new.card_id AND (availability<>new.availability_version OR schedule<>new.schedule_version);
    DELETE FROM queue_capture_base_offer WHERE card=new.card_id;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card_id AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_prepared_queue_delete AFTER DELETE ON prepared_queue BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=old.card_id;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=old.card_id AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_insert AFTER INSERT ON queue_capture_recall BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=new.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_update AFTER UPDATE ON queue_capture_recall BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=new.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_delete AFTER DELETE ON queue_capture_recall BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=old.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=old.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_coverage_insert AFTER INSERT ON queue_capture_recall_coverage BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=new.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_coverage_update AFTER UPDATE ON queue_capture_recall_coverage BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=new.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=new.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

CREATE TRIGGER queue_capture_base_queue_capture_recall_coverage_delete AFTER DELETE ON queue_capture_recall_coverage BEGIN
    DELETE FROM queue_capture_base_offer WHERE card=old.card;
    INSERT INTO queue_capture_base_offer(card,availability,schedule,due_at,reserved)
      SELECT p.card_id,p.availability_version,p.schedule_version,p.due_at,p.reserved
      FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
      WHERE p.card_id=old.card AND p.active=1 AND p.tactic_source='captured'
        AND p.tactic_hold_until IS NULL
        AND NOT EXISTS(SELECT 1 FROM queue_capture_recall r WHERE r.card=p.card_id);
END;

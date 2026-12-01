-- Queue owns selection, reservations and retry spacing. Study receives only an
-- opaque lease and a target; none of these rows describe an exercise controller.
CREATE TABLE queue_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    selected INTEGER NOT NULL DEFAULT 0 CHECK(selected>=0),
    last_kind TEXT CHECK(last_kind IN ('opening','tactic'))
) STRICT;
INSERT INTO queue_state(singleton) VALUES(1);

CREATE TABLE queue_pending (
    card_id TEXT PRIMARY KEY REFERENCES cards(id),
    kind TEXT NOT NULL CHECK(kind IN ('opening','tactic')),
    availability INTEGER NOT NULL,
    available_after INTEGER NOT NULL,
    accepted_at INTEGER NOT NULL,
    obligation INTEGER
) STRICT;
CREATE INDEX queue_pending_order ON queue_pending(available_after,accepted_at,card_id);

-- Reservations are maintained exclusively by the Queue triggers below. Keep
-- unseen carryover independent of any learned-retry backlog.
CREATE INDEX prepared_reserved_new ON prepared_queue(kind,card_id)
    WHERE active=1 AND reserved=1 AND due_at IS NULL;

CREATE TABLE queue_issued (
    work INTEGER PRIMARY KEY AUTOINCREMENT,
    card_id TEXT NOT NULL UNIQUE REFERENCES cards(id),
    kind TEXT NOT NULL CHECK(kind IN ('opening','tactic')),
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    issued_at INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX queue_one_lease ON queue_issued((1));

-- Finite conversion retains every reserved target and every saved retry. The
-- old tables are inert after this conversion and are retired by schema 37.
-- A database upgraded during its old projection seed may not have reached a
-- retained target yet. Materialize only those addressed legacy targets first.
INSERT OR IGNORE INTO prepared_queue(card_id,kind,active,due_at,rank,reserved,capture_order)
SELECT c.id,c.kind,a.id IS NOT NULL,l.due_at,o.rank,0,c.capture_order
FROM (SELECT card_id FROM deck UNION SELECT card_id FROM repeat_obligation) q
JOIN cards c ON c.id=q.card_id LEFT JOIN active_cards a ON a.id=c.id
LEFT JOIN learning l ON l.card_id=c.id LEFT JOIN opening_order o ON o.card_id=c.id;

INSERT INTO queue_pending
SELECT d.card_id,p.kind,p.availability_version,0,d.slot,NULL
FROM deck d JOIN prepared_queue p ON p.card_id=d.card_id WHERE p.active=1;
INSERT INTO queue_pending
SELECT r.card_id,p.kind,p.availability_version,r.draw,r.accepted_at,r.attempt_id
FROM repeat_obligation r JOIN prepared_queue p ON p.card_id=r.card_id WHERE p.active=1
ON CONFLICT(card_id) DO UPDATE SET available_after=excluded.available_after,
    accepted_at=excluded.accepted_at,obligation=excluded.obligation;

DROP TRIGGER IF EXISTS prepare_reserve;
DROP TRIGGER IF EXISTS prepare_release;
DROP TRIGGER IF EXISTS reserve_pending_repeat;
DROP TRIGGER IF EXISTS release_pending_repeat;
DROP TRIGGER IF EXISTS repeat_requires_unqueued_card;
DROP TRIGGER IF EXISTS opening_due_deck_release;

CREATE TRIGGER queue_pending_reserve AFTER INSERT ON queue_pending BEGIN
    UPDATE prepared_queue SET reserved=1 WHERE card_id=new.card_id;
END;
CREATE TRIGGER queue_pending_release AFTER DELETE ON queue_pending BEGIN
    UPDATE prepared_queue SET reserved=EXISTS(SELECT 1 FROM queue_issued WHERE card_id=old.card_id)
    WHERE card_id=old.card_id;
END;
CREATE TRIGGER queue_issued_reserve AFTER INSERT ON queue_issued BEGIN
    UPDATE prepared_queue SET reserved=1 WHERE card_id=new.card_id;
END;
CREATE TRIGGER queue_issued_release AFTER DELETE ON queue_issued BEGIN
    UPDATE prepared_queue SET reserved=EXISTS(SELECT 1 FROM queue_pending WHERE card_id=old.card_id)
    WHERE card_id=old.card_id;
END;
CREATE TRIGGER queue_work_invalidate AFTER UPDATE OF availability_version,active ON prepared_queue
WHEN new.active=0 OR new.availability_version<>old.availability_version BEGIN
    DELETE FROM queue_pending WHERE card_id=new.card_id;
    DELETE FROM queue_issued WHERE card_id=new.card_id;
END;

UPDATE prepared_queue SET reserved=
    EXISTS(SELECT 1 FROM queue_pending WHERE card_id=prepared_queue.card_id)
    OR EXISTS(SELECT 1 FROM queue_issued WHERE card_id=prepared_queue.card_id);

-- The Games runner reserves a complete output slot before accepting work.
-- A retained predecessor job has one independently bounded grandfathered slot.
CREATE TABLE game_output_lease (
    job INTEGER PRIMARY KEY REFERENCES jobs(id),
    kind TEXT NOT NULL CHECK(kind IN ('provider','detector','comparison','feeder')),
    grandfathered INTEGER NOT NULL DEFAULT 0 CHECK(grandfathered IN (0,1))
) STRICT;
CREATE INDEX game_output_fresh_slot ON game_output_lease(kind) WHERE grandfathered=0;
CREATE TRIGGER game_output_admission BEFORE INSERT ON game_output_lease
WHEN NEW.grandfathered=0 AND EXISTS(
    SELECT 1 FROM game_output_lease INDEXED BY game_output_fresh_slot
    WHERE grandfathered=0 AND kind=NEW.kind
    LIMIT 1 OFFSET CASE NEW.kind WHEN 'comparison' THEN 3 ELSE 0 END
)
BEGIN
    SELECT RAISE(ABORT, 'Games output capacity exhausted');
END;

ALTER TABLE jobs ADD COLUMN deferred_intake TEXT CHECK(deferred_intake IN ('detector','feeder'));
ALTER TABLE jobs ADD COLUMN intake_visible INTEGER NOT NULL DEFAULT 1 CHECK(intake_visible IN (0,1));
DROP INDEX jobs_ready_order;
CREATE INDEX jobs_ready_order ON jobs(ready_order,id) WHERE status='queued' AND deferred_intake IS NULL;
CREATE INDEX jobs_deferred_order ON jobs(deferred_intake,ready_order,id)
    WHERE status='queued' AND deferred_intake IS NOT NULL;

DROP INDEX jobs_visible_latest;
CREATE INDEX jobs_visible_latest ON jobs(id)
    WHERE intake_visible=1 AND operation NOT IN ('compare_all','capture_all','fork_all','compare_game') AND operation!='mate_all';
DROP INDEX jobs_visible_failed;
CREATE INDEX jobs_visible_failed ON jobs(id)
    WHERE intake_visible=1 AND status='failed' AND operation NOT IN ('compare_all','capture_all','fork_all','compare_game') AND operation!='mate_all';

CREATE TABLE game_payload (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('pgn', 'provider', 'detector', 'comparison')),
    size INTEGER NOT NULL CHECK(size BETWEEN 0 AND CASE kind WHEN 'pgn' THEN 67108864
                       WHEN 'comparison' THEN 262144 ELSE 33554432 END),
    written INTEGER NOT NULL DEFAULT 0 CHECK(written BETWEEN 0 AND size),
    state INTEGER NOT NULL DEFAULT 0 CHECK(state IN (0, 1, 2)),
    reap_after INTEGER NOT NULL DEFAULT 0,
    output_job INTEGER UNIQUE REFERENCES game_output_lease(job),
    output_basis TEXT CHECK(length(output_basis) BETWEEN 1 AND 128),
    grandfathered INTEGER NOT NULL DEFAULT 0 CHECK(grandfathered IN (0, 1)),
    CHECK((output_basis IS NULL) = (output_job IS NULL))
) STRICT;

CREATE TRIGGER game_payload_output_owner BEFORE INSERT ON game_payload
WHEN (NEW.output_job IS NULL AND NEW.kind<>'pgn' AND NEW.grandfathered=0)
  OR (NEW.output_job IS NOT NULL AND NOT EXISTS(
    SELECT 1 FROM game_output_lease
    WHERE job=NEW.output_job AND kind=NEW.kind AND grandfathered=NEW.grandfathered
))
BEGIN
    SELECT RAISE(ABORT, 'invalid Games output lease');
END;

CREATE INDEX game_payload_reclaim ON game_payload(state) WHERE state <> 1;
CREATE INDEX game_payload_expiry ON game_payload(reap_after, id) WHERE state = 0 AND output_job IS NULL;

-- All headers remain charged until their last chunk is reclaimed.
-- Manual intake has three slots and 191 MiB including predecessor debt.
-- One provider, one detector and four comparison slots reserve the rest of 256 MiB.
CREATE TABLE game_payload_quota (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    files INTEGER NOT NULL CHECK(files >= 0),
    bytes INTEGER NOT NULL CHECK(bytes >= 0),
    worker_files INTEGER NOT NULL CHECK(worker_files BETWEEN 0 AND 6),
    worker_bytes INTEGER NOT NULL CHECK(worker_bytes BETWEEN 0 AND 68157440),
    provider_files INTEGER NOT NULL CHECK(provider_files BETWEEN 0 AND 1),
    detector_files INTEGER NOT NULL CHECK(detector_files BETWEEN 0 AND 1),
    comparison_files INTEGER NOT NULL CHECK(comparison_files BETWEEN 0 AND 4),
    CHECK(worker_files = provider_files + detector_files + comparison_files)
) STRICT;
INSERT INTO game_payload_quota VALUES (1, 0, 0, 0, 0, 0, 0, 0);

CREATE TRIGGER game_payload_admission BEFORE INSERT ON game_payload
WHEN NEW.grandfathered = 0
BEGIN
    SELECT CASE WHEN EXISTS(
        SELECT 1 FROM game_payload_quota
        WHERE singleton = 1 AND (
            (NEW.kind = 'pgn' AND (files - worker_files >= 3
               OR bytes - worker_bytes + NEW.size > 200278016))
            OR (NEW.kind = 'provider' AND provider_files >= 1)
            OR (NEW.kind = 'detector' AND detector_files >= 1)
            OR (NEW.kind = 'comparison' AND comparison_files >= 4)
        )
    ) THEN RAISE(ABORT, 'Games payload capacity exhausted') END;
END;

CREATE TRIGGER game_payload_charge AFTER INSERT ON game_payload
BEGIN
    UPDATE game_payload_quota SET files = files + 1, bytes = bytes + NEW.size,
        worker_files = worker_files + (NEW.grandfathered = 0 AND NEW.kind <> 'pgn'),
        worker_bytes = worker_bytes + NEW.size * (NEW.grandfathered = 0 AND NEW.kind <> 'pgn'),
        provider_files = provider_files + (NEW.grandfathered = 0 AND NEW.kind = 'provider'),
        detector_files = detector_files + (NEW.grandfathered = 0 AND NEW.kind = 'detector'),
        comparison_files = comparison_files + (NEW.grandfathered = 0 AND NEW.kind = 'comparison')
    WHERE singleton = 1;
END;

CREATE TRIGGER game_payload_reservation_identity BEFORE UPDATE OF kind,grandfathered,size,output_job,output_basis ON game_payload
WHEN NEW.kind <> OLD.kind OR NEW.grandfathered <> OLD.grandfathered
    OR NEW.output_job IS NOT OLD.output_job OR NEW.output_basis IS NOT OLD.output_basis
    OR (NEW.size <> OLD.size AND (
        OLD.state <> 0 OR OLD.written <> 0 OR OLD.kind = 'pgn' OR NEW.size > OLD.size
    ))
BEGIN
    SELECT RAISE(ABORT, 'invalid Games payload reservation change');
END;

CREATE TRIGGER game_payload_resize AFTER UPDATE OF size ON game_payload
WHEN NEW.size <> OLD.size
BEGIN
    UPDATE game_payload_quota SET bytes = bytes - OLD.size + NEW.size,
        worker_bytes = worker_bytes + (NEW.size - OLD.size) * (OLD.grandfathered = 0)
    WHERE singleton = 1;
END;

CREATE TRIGGER game_payload_uncharge AFTER DELETE ON game_payload
BEGIN
    UPDATE game_payload_quota SET files = files - 1, bytes = bytes - OLD.size,
        worker_files = worker_files - (OLD.grandfathered = 0 AND OLD.kind <> 'pgn'),
        worker_bytes = worker_bytes - OLD.size * (OLD.grandfathered = 0 AND OLD.kind <> 'pgn'),
        provider_files = provider_files - (OLD.grandfathered = 0 AND OLD.kind = 'provider'),
        detector_files = detector_files - (OLD.grandfathered = 0 AND OLD.kind = 'detector'),
        comparison_files = comparison_files - (OLD.grandfathered = 0 AND OLD.kind = 'comparison')
    WHERE singleton = 1;
END;

CREATE TABLE game_payload_chunk (
    payload TEXT NOT NULL REFERENCES game_payload(id),
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 255),
    bytes BLOB NOT NULL CHECK(length(bytes) BETWEEN 1 AND 262144),
    sha256 BLOB NOT NULL CHECK(length(sha256) = 32),
    PRIMARY KEY(payload, ordinal)
) STRICT, WITHOUT ROWID;

ALTER TABLE jobs ADD COLUMN game_payload_id TEXT REFERENCES game_payload(id);
CREATE INDEX jobs_game_payload ON jobs(game_payload_id) WHERE game_payload_id IS NOT NULL;

CREATE TABLE game_payload_migration (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    ready INTEGER NOT NULL CHECK(ready IN (0, 1)),
    last_job INTEGER
) STRICT;
INSERT INTO game_payload_migration(singleton,ready) VALUES (1, 0);

CREATE TABLE game_payload_legacy_archive (
    job INTEGER PRIMARY KEY REFERENCES jobs(id),
    source TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    digest TEXT NOT NULL
) STRICT;

CREATE TRIGGER game_payload_attach_insert AFTER INSERT ON jobs
WHEN NEW.game_payload_id IS NOT NULL
BEGIN
    UPDATE game_payload SET state = 1
    WHERE id = NEW.game_payload_id AND state = 0 AND size = written
      AND (output_job IS NULL OR output_job=NEW.id)
      AND kind = CASE WHEN NEW.provider = 'pgn' AND NEW.operation = 'upload' THEN 'pgn'
                      WHEN NEW.operation IN ('all', 'new') THEN 'provider'
                      WHEN NEW.operation = 'compare_game' THEN 'comparison'
                      ELSE 'detector' END;
    SELECT CASE WHEN changes() <> 1 THEN RAISE(ABORT, 'incomplete Games payload') END;
END;

CREATE TRIGGER game_payload_attachment_update AFTER UPDATE OF game_payload_id ON jobs
WHEN OLD.game_payload_id IS NOT NEW.game_payload_id
BEGIN
    UPDATE game_payload SET state = 1
    WHERE id = NEW.game_payload_id AND state = 0 AND size = written
      AND (output_job IS NULL OR output_job=NEW.id)
      AND kind = CASE WHEN NEW.provider = 'pgn' AND NEW.operation = 'upload' THEN 'pgn'
                      WHEN NEW.operation IN ('all', 'new') THEN 'provider'
                      WHEN NEW.operation = 'compare_game' THEN 'comparison'
                      ELSE 'detector' END;
    SELECT CASE WHEN NEW.game_payload_id IS NOT NULL AND changes() <> 1
                THEN RAISE(ABORT, 'incomplete Games payload') END;
    UPDATE game_payload SET state = 2 WHERE id = OLD.game_payload_id AND state = 1;
END;

-- Release a terminal lease only when no payload bytes remain charged.
CREATE TRIGGER game_output_finish AFTER UPDATE OF status ON jobs
WHEN NEW.status IN ('done','failed')
BEGIN
    UPDATE game_payload SET state=2
    WHERE NEW.status='failed' AND output_job=NEW.id AND state=0 AND written<size;
    DELETE FROM game_output_lease WHERE job=NEW.id AND NOT EXISTS(
        SELECT 1 FROM game_payload WHERE output_job=NEW.id
    ) AND (NEW.status='done' OR (grandfathered=0 AND kind IN ('provider','comparison')));
END;

CREATE TRIGGER game_output_reclaimed AFTER DELETE ON game_payload
WHEN OLD.output_job IS NOT NULL
BEGIN
    DELETE FROM game_output_lease WHERE job=OLD.output_job AND EXISTS(
        SELECT 1 FROM jobs WHERE id=OLD.output_job AND (
            status='done' OR deferred_intake IS NOT NULL
            OR (status='failed' AND game_output_lease.grandfathered=0
                 AND game_output_lease.kind IN ('provider','comparison'))
        )
    );
END;

-- A failed comparison resumes the exact accepted generation and offset.
ALTER TABLE repertoire_feedback ADD COLUMN checkpoint_damaged INTEGER NOT NULL DEFAULT 0
    CHECK(checkpoint_damaged IN (0,1));

CREATE TRIGGER game_comparison_generation_fence BEFORE UPDATE OF generation ON repertoire_feedback
WHEN NEW.generation <> OLD.generation AND EXISTS(
    SELECT 1 FROM jobs WHERE id=OLD.job_id
        AND (game_payload_id IS NOT NULL OR window_offset<>0)
)
BEGIN
    SELECT RAISE(ABORT, 'comparison generation still owns a checkpoint');
END;

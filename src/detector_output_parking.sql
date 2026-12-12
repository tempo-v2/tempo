-- A completed failed seal occupies bounded recovery storage and retains its
-- exact output lease, payload address, and chunks. Only production leases
-- occupy the single detector staging slot.
ALTER TABLE game_output_lease ADD COLUMN parked_detector TEXT
    CHECK(parked_detector IS NULL OR
        (kind='detector' AND grandfathered=0 AND length(parked_detector) BETWEEN 1 AND 32));
CREATE UNIQUE INDEX game_output_parked_detector ON game_output_lease(parked_detector)
    WHERE parked_detector IS NOT NULL;
ALTER TABLE game_payload_quota ADD COLUMN parked_files INTEGER NOT NULL DEFAULT 0
    CHECK(parked_files BETWEEN 0 AND 6);
ALTER TABLE game_payload_quota ADD COLUMN parked_bytes INTEGER NOT NULL DEFAULT 0
    CHECK(parked_bytes BETWEEN 0 AND 201326592);

DROP TRIGGER game_output_admission;
DROP INDEX game_output_fresh_slot;
CREATE INDEX game_output_fresh_slot ON game_output_lease(kind)
    WHERE grandfathered=0 AND parked_detector IS NULL;
CREATE TRIGGER game_output_admission BEFORE INSERT ON game_output_lease
WHEN NEW.grandfathered=0 AND EXISTS(
    SELECT 1 FROM game_output_lease INDEXED BY game_output_fresh_slot
    WHERE grandfathered=0 AND parked_detector IS NULL AND kind=NEW.kind
    LIMIT 1 OFFSET CASE NEW.kind WHEN 'comparison' THEN 3 ELSE 0 END
)
BEGIN
    SELECT RAISE(ABORT, 'Games output capacity exhausted');
END;

CREATE TRIGGER game_output_park_complete BEFORE UPDATE OF parked_detector ON game_output_lease
WHEN OLD.parked_detector IS NOT NEW.parked_detector
BEGIN
    SELECT CASE WHEN OLD.parked_detector IS NOT NULL OR NOT EXISTS(
        SELECT 1 FROM game_payload WHERE output_job=OLD.job AND kind='detector'
          AND state IN (0,1) AND size=written AND size>0
    ) THEN RAISE(ABORT, 'Only complete detector output can be parked') END;
    UPDATE game_payload_quota SET worker_files=worker_files-1, detector_files=detector_files-1,
        worker_bytes=worker_bytes-(SELECT size FROM game_payload WHERE output_job=OLD.job),
        parked_files=parked_files+1,
        parked_bytes=parked_bytes+(SELECT size FROM game_payload WHERE output_job=OLD.job)
    WHERE singleton=1;
END;

DROP TRIGGER game_payload_output_owner;
CREATE TRIGGER game_payload_output_owner BEFORE INSERT ON game_payload
WHEN (NEW.output_job IS NULL AND NEW.kind<>'pgn' AND NEW.grandfathered=0)
  OR (NEW.output_job IS NOT NULL AND NOT EXISTS(
    SELECT 1 FROM game_output_lease WHERE job=NEW.output_job AND kind=NEW.kind
      AND grandfathered=NEW.grandfathered AND parked_detector IS NULL
))
BEGIN
    SELECT RAISE(ABORT, 'invalid Games output lease');
END;

DROP TRIGGER game_payload_admission;
CREATE TRIGGER game_payload_admission BEFORE INSERT ON game_payload
WHEN NEW.grandfathered=0
BEGIN
    SELECT CASE WHEN EXISTS(
        SELECT 1 FROM game_payload_quota WHERE singleton=1 AND (
            (NEW.kind='pgn' AND (files-worker_files-parked_files>=3
               OR bytes-worker_bytes-parked_bytes+NEW.size>200278016))
            OR (NEW.kind='provider' AND provider_files>=1)
            OR (NEW.kind='detector' AND detector_files>=1)
            OR (NEW.kind='comparison' AND comparison_files>=4)
        )
    ) THEN RAISE(ABORT, 'Games payload capacity exhausted') END;
END;

DROP TRIGGER game_payload_uncharge;
CREATE TRIGGER game_payload_uncharge AFTER DELETE ON game_payload
BEGIN
    UPDATE game_payload_quota SET files=files-1, bytes=bytes-OLD.size,
        worker_files=worker_files-(OLD.grandfathered=0 AND OLD.kind<>'pgn'),
        worker_bytes=worker_bytes-OLD.size*(OLD.grandfathered=0 AND OLD.kind<>'pgn'),
        provider_files=provider_files-(OLD.grandfathered=0 AND OLD.kind='provider'),
        detector_files=detector_files-(OLD.grandfathered=0 AND OLD.kind='detector'),
        comparison_files=comparison_files-(OLD.grandfathered=0 AND OLD.kind='comparison')
    WHERE singleton=1 AND NOT EXISTS(
        SELECT 1 FROM game_output_lease WHERE job=OLD.output_job AND parked_detector IS NOT NULL
    );
    UPDATE game_payload_quota SET files=files-1, bytes=bytes-OLD.size,
        parked_files=parked_files-1, parked_bytes=parked_bytes-OLD.size
    WHERE singleton=1 AND EXISTS(
        SELECT 1 FROM game_output_lease WHERE job=OLD.output_job AND parked_detector IS NOT NULL
    );
END;

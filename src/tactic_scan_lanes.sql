ALTER TABLE jobs ADD COLUMN archive_scan_child INTEGER NOT NULL DEFAULT 0
    CHECK(archive_scan_child IN (0,1));
ALTER TABLE jobs ADD COLUMN tactic_detector TEXT
    CHECK(tactic_detector IS NULL OR length(tactic_detector) BETWEEN 1 AND 32);

-- Preserve the scope of existing archive scans, including unfinished scans.
UPDATE jobs SET archive_scan_child=1
WHERE provider='archive' AND operation IN ('compare_all','capture_all','fork_all','mate_all');

UPDATE jobs SET tactic_detector=CASE
    WHEN operation IN ('capture_all','capture_new') THEN 'capture'
    WHEN operation IN ('fork_all','fork_new') THEN 'fork'
    ELSE 'mate'
END
WHERE provider='archive'
  AND operation IN ('capture_all','capture_new','fork_all','fork_new','mate_all','mate_new','mate_audit','mate_backfill');

CREATE INDEX archive_scan_children ON jobs(parent_id,id) WHERE archive_scan_child=1;
CREATE INDEX jobs_deferred_detector_order ON jobs(tactic_detector,ready_order,id)
    WHERE status='queued' AND deferred_intake='detector';

DROP INDEX jobs_visible_latest;
CREATE INDEX jobs_visible_latest ON jobs(id)
    WHERE intake_visible=1 AND archive_scan_child=0 AND operation<>'compare_game';
DROP INDEX jobs_visible_failed;
CREATE INDEX jobs_visible_failed ON jobs(id)
    WHERE intake_visible=1 AND status='failed' AND archive_scan_child=0 AND operation<>'compare_game';

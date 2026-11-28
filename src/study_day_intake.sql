ALTER TABLE daily_day ADD COLUMN intake_state TEXT NOT NULL DEFAULT 'regular'
  CHECK(intake_state IN ('regular','cutover_hold','legacy_hold'));

-- The old data cannot distinguish a hold at day opening from a day opened
-- with zero allowances. Preserve the old decision for that one legacy day.
UPDATE daily_day SET intake_state='legacy_hold'
 WHERE day=(SELECT cutover_day FROM daily_clock)
   AND opening_limit=0 AND tactic_limit=0;

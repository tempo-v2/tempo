-- Keep the singleton preference, its revision and all previously frozen days.
DROP TRIGGER new_opening_settings_revision;
DROP TRIGGER study_order_pause;

ALTER TABLE new_opening_settings ADD COLUMN saved_opening_limit INTEGER NOT NULL DEFAULT 20 CHECK(saved_opening_limit >= 0);
ALTER TABLE new_opening_settings ADD COLUMN saved_tactic_limit INTEGER NOT NULL DEFAULT 20 CHECK(saved_tactic_limit >= 0);
UPDATE new_opening_settings SET saved_opening_limit=opening_limit,saved_tactic_limit=tactic_limit;
ALTER TABLE new_opening_settings DROP COLUMN opening_limit;
ALTER TABLE new_opening_settings DROP COLUMN tactic_limit;
ALTER TABLE new_opening_settings RENAME COLUMN saved_opening_limit TO opening_limit;
ALTER TABLE new_opening_settings RENAME COLUMN saved_tactic_limit TO tactic_limit;
ALTER TABLE new_opening_settings ADD COLUMN tactics_paused INTEGER NOT NULL DEFAULT 0 CHECK(tactics_paused IN (0,1));

ALTER TABLE daily_day ADD COLUMN saved_opening_limit INTEGER NOT NULL DEFAULT 0 CHECK(saved_opening_limit >= 0);
ALTER TABLE daily_day ADD COLUMN saved_tactic_limit INTEGER NOT NULL DEFAULT 0 CHECK(saved_tactic_limit >= 0);
UPDATE daily_day SET saved_opening_limit=opening_limit,saved_tactic_limit=tactic_limit;
ALTER TABLE daily_day DROP COLUMN opening_limit;
ALTER TABLE daily_day DROP COLUMN tactic_limit;
ALTER TABLE daily_day RENAME COLUMN saved_opening_limit TO opening_limit;
ALTER TABLE daily_day RENAME COLUMN saved_tactic_limit TO tactic_limit;

CREATE TRIGGER new_opening_settings_revision AFTER UPDATE OF paused, tactics_paused, ordering, opening_limit, tactic_limit ON new_opening_settings
BEGIN
    UPDATE new_opening_settings SET revision=revision+1 WHERE singleton=new.singleton;
END;

CREATE TRIGGER study_order_pause AFTER UPDATE OF paused, tactics_paused ON new_opening_settings
WHEN new.paused<>old.paused OR new.tactics_paused<>old.tactics_paused
BEGIN UPDATE study_order_state SET revision=revision+1
  WHERE singleton=1 AND (basis=revision OR captured_revision=revision); END;

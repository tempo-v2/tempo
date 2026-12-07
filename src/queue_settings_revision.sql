ALTER TABLE new_opening_settings ADD COLUMN revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0);
CREATE TRIGGER new_opening_settings_revision AFTER UPDATE OF paused, ordering, opening_limit, tactic_limit ON new_opening_settings
BEGIN
    UPDATE new_opening_settings SET revision = revision + 1 WHERE singleton = NEW.singleton;
END;

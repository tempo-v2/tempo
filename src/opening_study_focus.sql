CREATE TABLE opening_study_focus (
    request TEXT PRIMARY KEY,
    day TEXT NOT NULL,
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL CHECK(color IN ('white','black')),
    line TEXT,
    active INTEGER NOT NULL CHECK(active IN (0,1))
) STRICT;
CREATE UNIQUE INDEX active_opening_study_focus ON opening_study_focus(active) WHERE active=1;
ALTER TABLE study_add_new ADD COLUMN opening_focus TEXT;
-- Queue retains the focus of an issued introduction through its own lease and
-- pending identities. Existing ordinary work has no focus.
ALTER TABLE queue_issued ADD COLUMN opening_focus TEXT;
ALTER TABLE queue_pending ADD COLUMN opening_focus TEXT;
CREATE INDEX queue_opening_focus_pending ON queue_pending(opening_focus,available_after,accepted_at,card_id)
WHERE opening_focus IS NOT NULL;
-- Replacing a pending obligation retires its old scope. The exact source
-- opening lease can then attach its scope to the newly accepted obligation.
CREATE TRIGGER queue_pending_replaced_focus
AFTER UPDATE OF availability,available_after,accepted_at,obligation ON queue_pending
WHEN old.opening_focus IS NOT NULL AND (
    new.availability<>old.availability OR new.available_after<>old.available_after
    OR new.accepted_at<>old.accepted_at OR new.obligation IS NOT old.obligation
)
BEGIN
    UPDATE queue_pending SET opening_focus=NULL WHERE card_id=new.card_id;
END;

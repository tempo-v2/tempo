-- Opening Learning revisions survive resets and disposable Queue rebuilds.
CREATE TABLE opening_learning_revision (
  card TEXT PRIMARY KEY REFERENCES cards(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL CHECK(revision>=0)
) STRICT;

-- Retain the last pre-cutover Learning token for pending authored-book work.
INSERT INTO opening_learning_revision(card,revision)
SELECT p.card_id,p.schedule_version
FROM prepared_queue p WHERE p.kind='opening' AND p.schedule_version<>0;

CREATE TRIGGER opening_learning_revision_insert AFTER INSERT ON learning
WHEN EXISTS(SELECT 1 FROM cards WHERE id=new.card_id AND kind='opening') BEGIN
  INSERT INTO opening_learning_revision VALUES(new.card_id,1)
  ON CONFLICT(card) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_learning_revision_update AFTER UPDATE ON learning
WHEN EXISTS(SELECT 1 FROM cards WHERE id=new.card_id AND kind='opening') BEGIN
  INSERT INTO opening_learning_revision VALUES(new.card_id,1)
  ON CONFLICT(card) DO UPDATE SET revision=revision+1;
END;
CREATE TRIGGER opening_learning_revision_delete AFTER DELETE ON learning
WHEN EXISTS(SELECT 1 FROM cards WHERE id=old.card_id AND kind='opening') BEGIN
  INSERT INTO opening_learning_revision VALUES(old.card_id,1)
  ON CONFLICT(card) DO UPDATE SET revision=revision+1;
END;

-- Freeze old tokens once so an already prepared command can be checked
-- against its mapped Catalog epoch without consulting a live Queue projection.
CREATE TABLE opening_miss_legacy_basis (
  card TEXT PRIMARY KEY REFERENCES cards(id) ON DELETE CASCADE,
  availability INTEGER NOT NULL,
  authoring INTEGER NOT NULL,
  epoch INTEGER NOT NULL
) STRICT;
INSERT INTO opening_miss_legacy_basis
SELECT r.card,p.availability_version,d.authoring,r.epoch
FROM current_opening_catalog_reply r
JOIN prepared_queue p ON p.card_id=r.card AND p.active=1 AND p.kind='opening'
CROSS JOIN daily_clock d;

-- Preserve durable goal identities and their old display fields. Only the exact
-- current old lease epoch maps to the current Catalog reply incarnation.
DROP INDEX opening_priority_active;
ALTER TABLE opening_priority RENAME COLUMN availability TO reply_epoch;
ALTER TABLE opening_priority ADD COLUMN legacy_availability INTEGER;
UPDATE opening_priority
SET legacy_availability=reply_epoch,
    reply_epoch=coalesce((SELECT b.epoch FROM opening_miss_legacy_basis b
                 WHERE b.card=target AND b.availability=opening_priority.reply_epoch),-1);
CREATE UNIQUE INDEX opening_priority_active ON opening_priority(target,reply_epoch)
WHERE reply_epoch>=0 AND state IN ('preparing','pending','blocked');
UPDATE daily_clock SET priority=priority+1,openings=openings+1
WHERE EXISTS(SELECT 1 FROM opening_priority
             WHERE reply_epoch<0 AND state IN ('preparing','pending','blocked'));

-- Catalog enrollment, Tactics daily acceptance and Queue urgency are separate facts.
CREATE TABLE game_puzzle_study (
    puzzle TEXT PRIMARY KEY,
    card TEXT NOT NULL UNIQUE REFERENCES cards(id),
    publication_version TEXT NOT NULL,
    bound_puzzle TEXT NOT NULL,
    bound_version TEXT NOT NULL,
    alias_puzzle TEXT,
    alias_version TEXT,
    owned INTEGER NOT NULL CHECK(owned IN (0,1)),
    withdrawn INTEGER NOT NULL DEFAULT 0 CHECK(withdrawn IN (0,1) AND withdrawn<=owned),
    publication_current INTEGER NOT NULL DEFAULT 1 CHECK(publication_current IN (0,1)),
    needs_rebind INTEGER NOT NULL DEFAULT 0 CHECK(needs_rebind IN (0,1) AND needs_rebind+publication_current<=1),
    CHECK((alias_puzzle IS NULL)=(alias_version IS NULL) AND (alias_puzzle IS NULL OR alias_puzzle<>puzzle))
) STRICT, WITHOUT ROWID;
CREATE INDEX game_puzzle_study_rebind ON game_puzzle_study(puzzle) WHERE needs_rebind=1;
CREATE UNIQUE INDEX game_puzzle_study_alias ON game_puzzle_study(alias_puzzle,alias_version) WHERE alias_puzzle IS NOT NULL;

-- Catalog projects only the facts needed to schedule a shared exercise. The
-- stopped migration initializes retained rows. Later writes update one address.
CREATE TABLE game_puzzle_study_occurrences (
    game TEXT NOT NULL,
    ply INTEGER NOT NULL,
    puzzle TEXT NOT NULL,
    version TEXT NOT NULL,
    played_day TEXT NOT NULL,
    PRIMARY KEY(game,ply)
) STRICT, WITHOUT ROWID;
INSERT INTO game_puzzle_study_occurrences
    SELECT game,ply,puzzle,version,played_day FROM game_puzzle_collection;
CREATE INDEX game_puzzle_study_occurrence_version
    ON game_puzzle_study_occurrences(puzzle,version,played_day DESC,game,ply);
CREATE INDEX game_puzzle_study_occurrence_day
    ON game_puzzle_study_occurrences(played_day,game,ply);

CREATE TRIGGER game_puzzle_study_occurrence_insert AFTER INSERT ON game_puzzle_collection BEGIN
    INSERT INTO game_puzzle_study_occurrences VALUES(new.game,new.ply,new.puzzle,new.version,new.played_day);
END;
CREATE TRIGGER game_puzzle_study_occurrence_update
AFTER UPDATE OF puzzle,version,played_day ON game_puzzle_collection
WHEN (old.puzzle,old.version,old.played_day) IS NOT (new.puzzle,new.version,new.played_day) BEGIN
    UPDATE game_puzzle_study_occurrences SET puzzle=new.puzzle,version=new.version,played_day=new.played_day
        WHERE (game,ply)=(old.game,old.ply);
END;
CREATE TRIGGER game_puzzle_study_occurrence_delete AFTER DELETE ON game_puzzle_collection BEGIN
    DELETE FROM game_puzzle_study_occurrences WHERE (game,ply)=(old.game,old.ply);
END;

-- Several saved occurrences can teach the same published exercise. Catalog
-- reconciles this coalesced marker when addressed occurrences change.
CREATE TABLE game_puzzle_study_intake (
    puzzle TEXT PRIMARY KEY,
    played_day TEXT NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX game_puzzle_study_intake_recent
    ON game_puzzle_study_intake(played_day DESC,puzzle);

CREATE TABLE game_puzzle_study_seed (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    played_day TEXT NOT NULL,
    game TEXT NOT NULL,
    ply INTEGER NOT NULL
) STRICT;
INSERT INTO game_puzzle_study_seed VALUES(1,'','',-1);

-- Terminal Tactics acceptance records its retained play in the same transaction.
CREATE TABLE game_puzzle_tactics_grade (
    card TEXT NOT NULL,
    study_day TEXT NOT NULL,
    play INTEGER NOT NULL UNIQUE CHECK(play>0),
    PRIMARY KEY(card,study_day)
) STRICT, WITHOUT ROWID;

ALTER TABLE lichess_plays ADD COLUMN game_study INTEGER NOT NULL DEFAULT 0
    CHECK(game_study IN (0,1) AND (game_study=0 OR (mode='practice' AND review IS NULL)));
-- Carry the purpose of unfinished launches through the stopped migration.
UPDATE lichess_plays SET game_study=1 WHERE result IS NULL AND id IN (
    SELECT s.play FROM game_puzzle_launches g JOIN lichess_starts s ON s.request=g.request
);
ALTER TABLE queue_pending ADD COLUMN immediate INTEGER NOT NULL DEFAULT 0
    CHECK(immediate IN (0,1) AND (immediate=0 OR kind='tactic'));
ALTER TABLE queue_issued ADD COLUMN immediate INTEGER NOT NULL DEFAULT 0
    CHECK(immediate IN (0,1) AND (immediate=0 OR kind='tactic'));

-- Queue's due projection uses current collection authority. An expired
-- legacy card loses only this exemption when the publication is withdrawn.
ALTER TABLE prepared_queue ADD COLUMN game_recency_exempt INTEGER NOT NULL DEFAULT 0
    CHECK(game_recency_exempt IN (0,1));
CREATE TRIGGER project_game_study_membership AFTER INSERT ON game_puzzle_study BEGIN
    UPDATE prepared_queue SET game_recency_exempt=new.publication_current WHERE card_id=new.card;
END;
CREATE TRIGGER project_game_study_rebinding
AFTER UPDATE OF card,publication_current ON game_puzzle_study
WHEN old.card<>new.card OR old.publication_current<>new.publication_current BEGIN
    UPDATE prepared_queue SET game_recency_exempt=(card_id=new.card AND new.publication_current=1)
        WHERE card_id IN(old.card,new.card);
END;
CREATE TRIGGER invalidate_game_study_due AFTER UPDATE OF game_recency_exempt ON prepared_queue
WHEN new.game_recency_exempt<>old.game_recency_exempt AND new.active=1 AND new.due_at IS NOT NULL
 AND (new.tactic_hold_until IS NULL OR new.tactic_hold_until<=(SELECT current_day FROM daily_clock)) BEGIN
    UPDATE daily_clock SET coverage=coverage+1 WHERE singleton=1;
    UPDATE daily_day SET due_head=NULL,due_coverage=NULL
      WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL;
END;

-- A corrected date affects the current prepared order only while the card can issue.
DROP TRIGGER study_order_game_puzzle_day;
CREATE TRIGGER study_order_game_puzzle_day
AFTER UPDATE OF game_played_day,tactic_source ON prepared_queue
WHEN new.active=1 AND (old.tactic_source='games' OR new.tactic_source='games')
 AND (old.game_played_day IS NOT new.game_played_day OR old.tactic_source IS NOT new.tactic_source)
 AND (new.tactic_hold_until IS NULL OR new.tactic_hold_until<=(SELECT current_day FROM daily_clock))
BEGIN
    UPDATE study_order_state SET revision=revision+1
      WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
    UPDATE daily_clock SET coverage=coverage+1 WHERE singleton=1 AND new.due_at IS NOT NULL;
    UPDATE daily_day SET due_head=NULL,due_coverage=NULL
      WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL AND new.due_at IS NOT NULL;
END;

-- A superseded collection attempt cannot become a pending review of a
-- replacement publication, even when both share a legacy Study card.
CREATE TRIGGER invalidate_superseded_game_study_miss
AFTER UPDATE OF card,bound_puzzle,bound_version,publication_current ON game_puzzle_study
WHEN old.publication_current=1 AND (old.card<>new.card
    OR (old.bound_puzzle,old.bound_version) IS NOT (new.bound_puzzle,new.bound_version)
    OR new.publication_current=0) BEGIN
    DELETE FROM queue_pending WHERE card_id=old.card AND immediate=1;
    DELETE FROM queue_issued WHERE card_id=old.card AND immediate=1;
END;

-- Full-line binding changes fence the addressed Store projection before the
-- transaction commits. The optional Catalog turn owns revalidating membership.
CREATE TRIGGER fence_revised_full_line_game_study
AFTER UPDATE OF card,puzzle,version ON lichess_cards
WHEN (old.card,old.puzzle,old.version) IS NOT (new.card,new.puzzle,new.version) BEGIN
    UPDATE game_puzzle_study SET publication_current=0,needs_rebind=1
        WHERE (card,bound_puzzle,bound_version)=(old.card,old.puzzle,old.version) AND publication_current=1;
END;
CREATE TRIGGER fence_deleted_full_line_game_study AFTER DELETE ON lichess_cards BEGIN
    UPDATE game_puzzle_study SET publication_current=0,needs_rebind=1
        WHERE (card,bound_puzzle,bound_version)=(old.card,old.puzzle,old.version) AND publication_current=1;
END;

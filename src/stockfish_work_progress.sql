-- Qualification-owned progress. Legacy rows are counted in short writer
-- turns while new queue changes update their contribution atomically.
CREATE TABLE stockfish_work_progress (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    through INTEGER NOT NULL,
    target INTEGER NOT NULL,
    remaining INTEGER NOT NULL,
    enqueued INTEGER NOT NULL
) STRICT;
INSERT INTO stockfish_work_progress
VALUES (1,0,coalesce((SELECT max(id) FROM simple_game_tactic_work),0),0,0);

CREATE TRIGGER stockfish_work_enqueue AFTER INSERT ON simple_game_tactic_work
WHEN new.outcome IS NULL BEGIN
    UPDATE stockfish_work_progress
    SET remaining=remaining+(CASE WHEN new.id<=through OR new.id>target THEN (CASE WHEN new.outcome IS NULL THEN
        CASE WHEN json_valid(new.legal) THEN max(coalesce(json_array_length(new.legal),0)-new.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(new.exchange_progress) THEN
            coalesce(json_type(new.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END) ELSE 0 END),
        enqueued=enqueued+(CASE WHEN new.outcome IS NULL THEN
        CASE WHEN json_valid(new.legal) THEN max(coalesce(json_array_length(new.legal),0)-new.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(new.exchange_progress) THEN
            coalesce(json_type(new.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END)
    WHERE singleton=1;
END;
CREATE TRIGGER stockfish_work_remove AFTER DELETE ON simple_game_tactic_work
WHEN old.outcome IS NULL BEGIN
    UPDATE stockfish_work_progress
    SET remaining=remaining-(CASE WHEN old.id<=through OR old.id>target THEN (CASE WHEN old.outcome IS NULL THEN
        CASE WHEN json_valid(old.legal) THEN max(coalesce(json_array_length(old.legal),0)-old.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(old.exchange_progress) THEN
            coalesce(json_type(old.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END) ELSE 0 END)
    WHERE singleton=1 AND (old.id<=through OR old.id>target);
END;
CREATE TRIGGER stockfish_work_update AFTER UPDATE OF legal,cursor,outcome,exchange_progress
ON simple_game_tactic_work
WHEN old.outcome IS NULL OR new.outcome IS NULL BEGIN
    UPDATE stockfish_work_progress
    SET remaining=remaining-(CASE WHEN old.id<=through OR old.id>target THEN (CASE WHEN old.outcome IS NULL THEN
        CASE WHEN json_valid(old.legal) THEN max(coalesce(json_array_length(old.legal),0)-old.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(old.exchange_progress) THEN
            coalesce(json_type(old.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END) ELSE 0 END)+(CASE WHEN new.id<=through OR new.id>target THEN (CASE WHEN new.outcome IS NULL THEN
        CASE WHEN json_valid(new.legal) THEN max(coalesce(json_array_length(new.legal),0)-new.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(new.exchange_progress) THEN
            coalesce(json_type(new.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END) ELSE 0 END),
        enqueued=enqueued+max((CASE WHEN new.outcome IS NULL THEN
        CASE WHEN json_valid(new.legal) THEN max(coalesce(json_array_length(new.legal),0)-new.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(new.exchange_progress) THEN
            coalesce(json_type(new.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END)-(CASE WHEN old.outcome IS NULL THEN
        CASE WHEN json_valid(old.legal) THEN max(coalesce(json_array_length(old.legal),0)-old.cursor,0) ELSE 0 END
        + CASE WHEN json_valid(old.exchange_progress) THEN
            coalesce(json_type(old.exchange_progress,'$.pending')='object',0) ELSE 0 END
        ELSE 0 END),0)
    WHERE singleton=1;
END;

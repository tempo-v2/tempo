ALTER TABLE repertoire_choices ADD COLUMN name_revision INTEGER NOT NULL DEFAULT 0 CHECK(name_revision>=0);

DROP TRIGGER opening_repertoire_choice;
CREATE TRIGGER opening_repertoire_choice AFTER INSERT ON openings BEGIN
    INSERT OR IGNORE INTO repertoire_choices(repertoire_id,color,example_line)
    VALUES(new.repertoire_id,new.color,new.name);
END;

CREATE TABLE repertoire_name_receipts (
    request TEXT NOT NULL PRIMARY KEY,
    repertoire_id TEXT NOT NULL,
    color TEXT NOT NULL,
    name TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision>0),
    FOREIGN KEY(repertoire_id,color) REFERENCES repertoire_choices(repertoire_id,color)
) WITHOUT ROWID, STRICT;

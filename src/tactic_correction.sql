CREATE TABLE tactic_correction (
    kind TEXT NOT NULL CHECK(kind IN ('answer','puzzle')),
    activity INTEGER NOT NULL,
    fen TEXT NOT NULL,
    moves TEXT NOT NULL,
    first_play INTEGER NOT NULL DEFAULT 0 CHECK(first_play IN (0,1)),
    receipt_visible INTEGER NOT NULL DEFAULT 1 CHECK(receipt_visible IN (0,1)),
    total INTEGER NOT NULL CHECK(total BETWEEN 1 AND 1024),
    step INTEGER NOT NULL DEFAULT 0 CHECK(step BETWEEN 0 AND total),
    PRIMARY KEY(kind,activity)
) STRICT, WITHOUT ROWID;
CREATE TABLE tactic_correction_receipt (
    kind TEXT NOT NULL,
    activity INTEGER NOT NULL,
    step INTEGER NOT NULL,
    played TEXT NOT NULL,
    reply TEXT NOT NULL,
    PRIMARY KEY(kind,activity,step),
    FOREIGN KEY(kind,activity) REFERENCES tactic_correction(kind,activity)
) STRICT, WITHOUT ROWID;
CREATE INDEX pending_first_correction ON tactic_correction(activity) WHERE kind='puzzle' AND first_play=1 AND step<total;

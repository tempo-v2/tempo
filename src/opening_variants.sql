CREATE TABLE opening_variant (
    id TEXT PRIMARY KEY,
    base TEXT NOT NULL,
    color TEXT NOT NULL CHECK(color IN ('white','black')),
    name TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    UNIQUE(base,color,name)
) STRICT;

CREATE TABLE opening_variant_line (
    variant TEXT NOT NULL REFERENCES opening_variant(id),
    id TEXT NOT NULL,
    route TEXT NOT NULL,
    start_at INTEGER NOT NULL,
    replaces INTEGER NOT NULL CHECK(replaces IN (0,1)),
    archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
    PRIMARY KEY(variant,id)
) WITHOUT ROWID, STRICT;

CREATE INDEX opening_variant_live_line ON opening_variant_line(variant,id) WHERE archived=0;

CREATE TABLE coverage_variant_report (
    report TEXT PRIMARY KEY REFERENCES coverage_report(id),
    variant TEXT NOT NULL REFERENCES opening_variant(id),
    base_lines INTEGER NOT NULL,
    variant_revision INTEGER NOT NULL
) STRICT;

CREATE TABLE opening_pattern_progress (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    source TEXT NOT NULL CHECK(source IN ('games','study')),
    basis TEXT NOT NULL,
    cursor INTEGER NOT NULL,
    through_id INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('preparing','ready','unavailable')),
    PRIMARY KEY(repertoire,color,source)
) STRICT;

CREATE TABLE opening_pattern_evidence (
    repertoire TEXT NOT NULL,
    color TEXT NOT NULL,
    source TEXT NOT NULL,
    occurrence INTEGER NOT NULL,
    basis TEXT NOT NULL,
    day TEXT NOT NULL,
    provider TEXT NOT NULL,
    kind TEXT NOT NULL,
    pattern TEXT NOT NULL,
    position TEXT NOT NULL,
    fen TEXT NOT NULL,
    expected TEXT NOT NULL,
    played TEXT NOT NULL,
    reference TEXT NOT NULL,
    label TEXT NOT NULL,
    ply INTEGER,
    PRIMARY KEY(repertoire,color,source,occurrence)
) STRICT;

CREATE INDEX opening_pattern_window
ON opening_pattern_evidence(repertoire,color,source,basis,day);
CREATE INDEX opening_pattern_examples
ON opening_pattern_evidence(repertoire,color,source,basis,pattern,day DESC,occurrence) WHERE kind!='none';
CREATE INDEX opening_pattern_provider_window
ON opening_pattern_evidence(repertoire,color,basis,provider,day) WHERE source='games';
CREATE INDEX opening_pattern_provider_examples
ON opening_pattern_evidence(repertoire,color,basis,provider,pattern,day DESC,occurrence) WHERE source='games' AND kind!='none';
CREATE INDEX opening_pattern_rank_window
ON opening_pattern_evidence(repertoire,color,source,basis,day) WHERE kind!='none';
CREATE INDEX opening_pattern_provider_rank_window
ON opening_pattern_evidence(repertoire,color,basis,provider,day) WHERE source='games' AND kind!='none';

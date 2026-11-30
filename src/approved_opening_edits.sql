CREATE TABLE approved_opening_edit (
    dataset TEXT NOT NULL,
    command TEXT NOT NULL,
    payload TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','applying','saved','failed')),
    error TEXT,
    PRIMARY KEY(dataset, command)
) WITHOUT ROWID;

CREATE UNIQUE INDEX approved_opening_edit_pending
ON approved_opening_edit(dataset) WHERE state IN ('queued','applying');

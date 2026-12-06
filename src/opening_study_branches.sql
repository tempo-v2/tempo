-- Catalog-owned disposable evidence for exact authored repertoire branches.
CREATE TABLE opening_study_branch_basis (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    source INTEGER NOT NULL,
    ready INTEGER
) STRICT;
INSERT INTO opening_study_branch_basis VALUES(1,0,NULL);

CREATE TABLE opening_study_branch (
    generation INTEGER NOT NULL,
    color TEXT NOT NULL,
    prefix TEXT NOT NULL,
    repertoire TEXT NOT NULL,
    movement TEXT NOT NULL,
    PRIMARY KEY(generation,color,prefix,repertoire,movement)
) WITHOUT ROWID, STRICT;

CREATE TRIGGER opening_study_branches_new_routes AFTER INSERT ON opening_line_revision BEGIN
    UPDATE opening_study_branch_basis SET source=source+1;
END;
CREATE TRIGGER opening_study_branches_changed_routes AFTER UPDATE OF revision ON opening_line_revision
WHEN new.revision<>old.revision BEGIN
    UPDATE opening_study_branch_basis SET source=source+1;
END;
CREATE TRIGGER opening_study_branches_new_replies AFTER INSERT ON coverage_revision BEGIN
    UPDATE opening_study_branch_basis SET source=source+1;
END;
CREATE TRIGGER opening_study_branches_changed_replies AFTER UPDATE OF revision ON coverage_revision
WHEN new.revision<>old.revision BEGIN
    UPDATE opening_study_branch_basis SET source=source+1;
END;
CREATE TRIGGER opening_study_branches_variant_revision AFTER UPDATE OF revision ON opening_variant
WHEN new.revision<>old.revision BEGIN
    UPDATE opening_study_branch_basis SET source=source+1;
END;

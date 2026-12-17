-- Learning's addressed missed route and Queue's bounded completion clock.
CREATE TABLE opening_route_miss (
    line TEXT NOT NULL REFERENCES openings(id),
    version TEXT NOT NULL,
    route_epoch INTEGER NOT NULL CHECK(route_epoch>=0),
    ply INTEGER NOT NULL CHECK(ply>=0),
    card TEXT NOT NULL REFERENCES cards(id),
    answer_version TEXT NOT NULL,
    reply_epoch INTEGER NOT NULL CHECK(reply_epoch>=0),
    assessment INTEGER NOT NULL UNIQUE REFERENCES attempts(id),
    after_completion INTEGER NOT NULL CHECK(after_completion>=0),
    PRIMARY KEY(line)
) STRICT, WITHOUT ROWID;
CREATE INDEX opening_route_miss_completion ON opening_route_miss(after_completion,assessment);
CREATE INDEX opening_route_miss_card ON opening_route_miss(card,after_completion,assessment);

CREATE TABLE study_completion_clock (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    value INTEGER NOT NULL CHECK(value>=0)
) STRICT;
INSERT INTO study_completion_clock VALUES(1,0);

-- Only the four latest distinct completed cards can affect three-card spacing.
CREATE TABLE study_recent_completion (
    card TEXT PRIMARY KEY,
    completed INTEGER NOT NULL UNIQUE
) STRICT, WITHOUT ROWID;

-- At most one current schema-99 exercise receives this finite address repair.
CREATE TABLE retained_opening_first_ply (
    run INTEGER PRIMARY KEY REFERENCES opening_session_run(id) ON DELETE CASCADE,
    ply INTEGER NOT NULL CHECK(ply IN(0,1)),
    route_epoch INTEGER NOT NULL CHECK(route_epoch>=0)
) STRICT;

-- Order may skip an address after proving every available authored route is
-- paused. A later gate change expires those suppression facts.
CREATE TABLE study_order_retry_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    epoch INTEGER NOT NULL CHECK(epoch>=0)
) STRICT;
INSERT INTO study_order_retry_state VALUES(1,0);

CREATE TABLE study_order_retry_defer (
    day TEXT NOT NULL,
    card TEXT NOT NULL,
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL,
    authoring INTEGER NOT NULL,
    epoch INTEGER NOT NULL,
    PRIMARY KEY(day,card)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS learning_settings (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    retention_percent INTEGER NOT NULL CHECK(retention_percent BETWEEN 70 AND 99),
    revision INTEGER NOT NULL CHECK(revision>=0)
) STRICT;
INSERT OR IGNORE INTO learning_settings VALUES(1,97,0);

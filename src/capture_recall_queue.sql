-- Disposable Queue projection of Learning's versioned recall obligations.
CREATE TABLE queue_capture_recall (
    card TEXT PRIMARY KEY REFERENCES cards(id),
    generation INTEGER NOT NULL UNIQUE,
    version TEXT NOT NULL,
    after_completion INTEGER NOT NULL CHECK(after_completion>=0),
    required INTEGER NOT NULL CHECK(required BETWEEN 3 AND 15),
    availability INTEGER NOT NULL,
    schedule INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX queue_capture_recall_spacing ON queue_capture_recall(required,after_completion,generation);
CREATE INDEX queue_capture_recall_card_spacing ON queue_capture_recall(required,card,after_completion,generation);

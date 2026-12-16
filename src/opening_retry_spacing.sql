-- Retained obligations retain the spacing accepted before this migration.
ALTER TABLE opening_route_miss ADD COLUMN required_completions INTEGER NOT NULL
    DEFAULT 3 CHECK(required_completions BETWEEN 3 AND 15);
CREATE INDEX opening_route_miss_spacing ON opening_route_miss(required_completions,after_completion,assessment);

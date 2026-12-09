-- A route rejected while issuing an addressed opening is unavailable for
-- this content version and day. Learning, slots, leases and receipts survive.
CREATE TABLE IF NOT EXISTS study_order_route_defer (
  day TEXT NOT NULL,
  card TEXT NOT NULL,
  availability INTEGER NOT NULL,
  schedule INTEGER NOT NULL,
  authoring INTEGER NOT NULL,
  PRIMARY KEY(day,card,availability,schedule,authoring)
) STRICT, WITHOUT ROWID;

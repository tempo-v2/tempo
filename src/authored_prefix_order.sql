-- Prepared but unissued rows must be rebuilt with the authored-prefix rule.
-- Issued passes and receipts do not depend on the publication marker.
ALTER TABLE study_order_state ADD COLUMN authored_prefix_ready INTEGER NOT NULL DEFAULT 0
  CHECK(authored_prefix_ready IN (0,1));

ALTER TABLE study_order_entry ADD COLUMN opening_prepared TEXT
  CHECK(opening_prepared IS NULL OR (json_valid(opening_prepared) AND octet_length(opening_prepared)<=1048576));
ALTER TABLE study_order_entry ADD COLUMN opening_singleton TEXT
  CHECK(opening_singleton IS NULL OR (json_valid(opening_singleton) AND octet_length(opening_singleton)<=1310720));
ALTER TABLE queue_opening_pass ADD COLUMN opening_prepared TEXT
  CHECK(opening_prepared IS NULL OR (json_valid(opening_prepared) AND octet_length(opening_prepared)<=1048576));

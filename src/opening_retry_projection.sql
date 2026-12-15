ALTER TABLE queue_issued ADD COLUMN opening_retry INTEGER
    CHECK(opening_retry IS NULL OR kind='opening');

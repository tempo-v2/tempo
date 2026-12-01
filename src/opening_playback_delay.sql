CREATE TABLE opening_playback_delay (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  delay_ms INTEGER NOT NULL CHECK(delay_ms BETWEEN 100 AND 750 AND delay_ms % 25 = 0)
) STRICT;
INSERT INTO opening_playback_delay
  SELECT singleton, CASE speed WHEN 'normal' THEN 100 WHEN 'slow' THEN 500 WHEN 'very_slow' THEN 750 END
  FROM opening_playback;
DROP TABLE opening_playback;
ALTER TABLE opening_playback_delay RENAME TO opening_playback;

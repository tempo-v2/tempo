CREATE TABLE opening_playback (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  speed TEXT NOT NULL CHECK(speed IN ('normal','slow','very_slow'))
) STRICT;
INSERT INTO opening_playback VALUES (1,'normal');

-- Games owns provider chronology. The optional coverage reader seeks this
-- source-day range, then interprets precise timestamps in the Study time zone.
CREATE INDEX IF NOT EXISTS games_coverage_day ON games(
    CASE WHEN json_valid(occurrence) THEN
        coalesce(json_extract(occurrence,'$[0]'),json_extract(occurrence,'$[2]'),
                 replace(substr(played_on,1,64),'.','-'))
    END,
    ordinal
);

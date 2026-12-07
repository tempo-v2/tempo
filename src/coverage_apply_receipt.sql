-- Preserve the accepted Apply response independently of its rank projection.
CREATE TABLE applied_forecast_with_receipt(
    command TEXT PRIMARY KEY,
    report TEXT NOT NULL REFERENCES coverage_report(id),
    cards INTEGER NOT NULL CHECK(cards >= 0)
) STRICT;

WITH retained AS (
    SELECT a.command,a.report,i.card_count AS projected_cards,
           CASE WHEN json_valid(c.report) THEN
               CASE WHEN json_type(c.report,'$.reach')='object' THEN
                   (SELECT CASE WHEN count(*)=count(DISTINCT key) THEN count(*) END
                    FROM json_each(c.report,'$.reach'))
               END
           END AS original_cards
    FROM applied_forecast a
    LEFT JOIN coverage_report c ON c.id=a.report
    LEFT JOIN coverage_rank_input i ON i.report_id=a.report
)
INSERT INTO applied_forecast_with_receipt(command,report,cards)
SELECT command,report,
       CASE WHEN projected_cards IS NULL OR projected_cards=original_cards THEN original_cards END
FROM retained;

DROP TABLE applied_forecast;
ALTER TABLE applied_forecast_with_receipt RENAME TO applied_forecast;

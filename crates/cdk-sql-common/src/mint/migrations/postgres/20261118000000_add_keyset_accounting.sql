CREATE TABLE keyset_accounting (
    event_id TEXT PRIMARY KEY NOT NULL,
    keyset_id TEXT NOT NULL,
    total_issued BIGINT NOT NULL DEFAULT 0 CHECK (total_issued >= 0),
    total_redeemed BIGINT NOT NULL DEFAULT 0 CHECK (total_redeemed >= 0),
    fee_collected BIGINT NOT NULL DEFAULT 0 CHECK (fee_collected >= 0)
);

CREATE VIEW keyset_accounting_totals AS
SELECT keyset_id,
    CASE
        WHEN SUM(total_issued) <= 9223372036854775807
            THEN CAST(SUM(total_issued) AS BIGINT)
        ELSE NULL
    END AS total_issued,
    CASE
        WHEN SUM(total_redeemed) <= 9223372036854775807
            THEN CAST(SUM(total_redeemed) AS BIGINT)
        ELSE NULL
    END AS total_redeemed,
    CASE
        WHEN SUM(fee_collected) <= 9223372036854775807
            THEN CAST(SUM(fee_collected) AS BIGINT)
        ELSE NULL
    END AS fee_collected
FROM (
    SELECT keyset_id, total_issued, total_redeemed, fee_collected FROM keyset_amounts
    UNION ALL
    SELECT keyset_id, total_issued, total_redeemed, fee_collected FROM keyset_accounting
) AS amounts
GROUP BY keyset_id;

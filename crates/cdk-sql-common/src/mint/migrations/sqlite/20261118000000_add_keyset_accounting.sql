CREATE TABLE keyset_accounting (
    event_id TEXT PRIMARY KEY NOT NULL,
    keyset_id TEXT NOT NULL,
    total_issued BIGINT NOT NULL DEFAULT 0 CHECK (total_issued >= 0),
    total_redeemed BIGINT NOT NULL DEFAULT 0 CHECK (total_redeemed >= 0),
    fee_collected BIGINT NOT NULL DEFAULT 0 CHECK (fee_collected >= 0)
);

CREATE VIEW keyset_accounting_totals AS
SELECT
    keyset_id,
    CASE
        WHEN issued_hi + (issued_lo / 4294967296) <= 2147483647
            THEN ((issued_hi + (issued_lo / 4294967296)) * 4294967296) + (issued_lo % 4294967296)
        ELSE NULL
    END AS total_issued,
    CASE
        WHEN redeemed_hi + (redeemed_lo / 4294967296) <= 2147483647
            THEN ((redeemed_hi + (redeemed_lo / 4294967296)) * 4294967296) + (redeemed_lo % 4294967296)
        ELSE NULL
    END AS total_redeemed,
    CASE
        WHEN fee_hi + (fee_lo / 4294967296) <= 2147483647
            THEN ((fee_hi + (fee_lo / 4294967296)) * 4294967296) + (fee_lo % 4294967296)
        ELSE NULL
    END AS fee_collected
FROM (
    SELECT
        keyset_id,
        SUM(total_issued / 4294967296) AS issued_hi,
        SUM(total_issued % 4294967296) AS issued_lo,
        SUM(total_redeemed / 4294967296) AS redeemed_hi,
        SUM(total_redeemed % 4294967296) AS redeemed_lo,
        SUM(fee_collected / 4294967296) AS fee_hi,
        SUM(fee_collected % 4294967296) AS fee_lo
    FROM (
        SELECT keyset_id, total_issued, total_redeemed, fee_collected FROM keyset_amounts
        UNION ALL
        SELECT keyset_id, total_issued, total_redeemed, fee_collected FROM keyset_accounting
    ) AS amounts
    GROUP BY keyset_id
) AS totals;

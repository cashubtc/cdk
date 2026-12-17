-- Widen amounts and unix timestamps, one rewrite per table.
ALTER TABLE keyset
    ALTER COLUMN valid_from TYPE BIGINT,
    ALTER COLUMN valid_to TYPE BIGINT;

ALTER TABLE blind_signature
    ALTER COLUMN amount TYPE BIGINT;

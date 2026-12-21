-- Widen amounts, unix timestamps and mint-assigned fee values, one rewrite per table.
ALTER TABLE mint
    ALTER COLUMN mint_time TYPE BIGINT;

ALTER TABLE keyset
    ALTER COLUMN input_fee_ppk TYPE BIGINT,
    ALTER COLUMN final_expiry TYPE BIGINT;

ALTER TABLE mint_quote
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN amount_paid TYPE BIGINT,
    ALTER COLUMN amount_issued TYPE BIGINT,
    ALTER COLUMN expiry TYPE BIGINT,
    ALTER COLUMN estimated_blocks TYPE BIGINT;

ALTER TABLE melt_quote
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN fee_reserve TYPE BIGINT,
    ALTER COLUMN expiry TYPE BIGINT,
    ALTER COLUMN estimated_blocks TYPE BIGINT,
    ALTER COLUMN fee_index TYPE BIGINT;

ALTER TABLE proof
    ALTER COLUMN amount TYPE BIGINT;

ALTER TABLE transactions
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN fee TYPE BIGINT,
    ALTER COLUMN timestamp TYPE BIGINT;

-- Widen amounts, unix timestamps and backend-assigned fee values, one rewrite per table.
ALTER TABLE keyset
    ALTER COLUMN valid_from TYPE BIGINT,
    ALTER COLUMN valid_to TYPE BIGINT,
    ALTER COLUMN input_fee_ppk TYPE BIGINT;

ALTER TABLE mint_quote
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN amount_paid TYPE BIGINT,
    ALTER COLUMN amount_issued TYPE BIGINT,
    ALTER COLUMN expiry TYPE BIGINT,
    ALTER COLUMN created_time TYPE BIGINT;

ALTER TABLE mint_quote_payments
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN timestamp TYPE BIGINT;

ALTER TABLE mint_quote_issued
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN timestamp TYPE BIGINT;

ALTER TABLE melt_quote
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN fee_reserve TYPE BIGINT,
    ALTER COLUMN expiry TYPE BIGINT,
    ALTER COLUMN created_time TYPE BIGINT,
    ALTER COLUMN paid_time TYPE BIGINT,
    ALTER COLUMN estimated_blocks TYPE BIGINT,
    ALTER COLUMN selected_fee_index TYPE BIGINT;

ALTER TABLE melt_request
    ALTER COLUMN inputs_amount TYPE BIGINT,
    ALTER COLUMN inputs_fee TYPE BIGINT;

ALTER TABLE proof
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN created_time TYPE BIGINT;

ALTER TABLE blind_signature
    ALTER COLUMN amount TYPE BIGINT,
    ALTER COLUMN created_time TYPE BIGINT,
    ALTER COLUMN signed_time TYPE BIGINT;

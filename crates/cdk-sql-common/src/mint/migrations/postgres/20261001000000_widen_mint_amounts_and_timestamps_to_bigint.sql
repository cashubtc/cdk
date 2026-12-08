-- Widen 32-bit INTEGER amount, fee, and Unix timestamp columns to 64-bit BIGINT
-- so PostgreSQL mints and federation members never overflow on amounts >= 2^31
-- (e.g. >= 2,147,483,648 msat) or post-2038 timestamps.
ALTER TABLE federation_signature_shares ALTER COLUMN amount TYPE BIGINT;

ALTER TABLE proof ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE proof ALTER COLUMN created_time TYPE BIGINT;

ALTER TABLE blind_signature ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE blind_signature ALTER COLUMN created_time TYPE BIGINT;
ALTER TABLE blind_signature ALTER COLUMN signed_time TYPE BIGINT;

ALTER TABLE mint_quote ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE mint_quote ALTER COLUMN amount_paid TYPE BIGINT;
ALTER TABLE mint_quote ALTER COLUMN amount_issued TYPE BIGINT;
ALTER TABLE mint_quote ALTER COLUMN expiry TYPE BIGINT;
ALTER TABLE mint_quote ALTER COLUMN created_time TYPE BIGINT;

ALTER TABLE mint_quote_payments ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE mint_quote_payments ALTER COLUMN timestamp TYPE BIGINT;

ALTER TABLE mint_quote_issued ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE mint_quote_issued ALTER COLUMN timestamp TYPE BIGINT;

ALTER TABLE melt_quote ALTER COLUMN amount TYPE BIGINT;
ALTER TABLE melt_quote ALTER COLUMN fee_reserve TYPE BIGINT;
ALTER TABLE melt_quote ALTER COLUMN expiry TYPE BIGINT;
ALTER TABLE melt_quote ALTER COLUMN created_time TYPE BIGINT;
ALTER TABLE melt_quote ALTER COLUMN paid_time TYPE BIGINT;

ALTER TABLE melt_request ALTER COLUMN inputs_amount TYPE BIGINT;
ALTER TABLE melt_request ALTER COLUMN inputs_fee TYPE BIGINT;

ALTER TABLE keyset ALTER COLUMN valid_from TYPE BIGINT;
ALTER TABLE keyset ALTER COLUMN valid_to TYPE BIGINT;
ALTER TABLE keyset ALTER COLUMN input_fee_ppk TYPE BIGINT;

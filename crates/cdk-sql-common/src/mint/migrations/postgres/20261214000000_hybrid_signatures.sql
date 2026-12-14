ALTER TABLE blind_signature ADD COLUMN b_pq BYTEA;
ALTER TABLE blind_signature ADD COLUMN c_pq BYTEA;
CREATE UNIQUE INDEX blind_signature_b_pq_unique ON blind_signature (b_pq) WHERE b_pq IS NOT NULL;
ALTER TABLE proof ADD COLUMN c_pq BYTEA;

CREATE TABLE delegation_budget (
    asset TEXT PRIMARY KEY,
    issuer TEXT NOT NULL UNIQUE REFERENCES delegation_source (issuer),
    allocated_msat BIGINT NOT NULL CHECK (allocated_msat >= 0)
);

CREATE TABLE delegation_redemption (
    issuer TEXT NOT NULL REFERENCES delegation_source (issuer),
    proof_hash TEXT NOT NULL,
    asset TEXT NOT NULL REFERENCES delegation_budget (asset),
    operation_id TEXT NOT NULL,
    keyset_id TEXT NOT NULL REFERENCES delegation_keyset (id),
    amount_msat BIGINT NOT NULL CHECK (amount_msat > 0),
    input_fee_ppk BIGINT NOT NULL CHECK (input_fee_ppk >= 0),
    state TEXT NOT NULL CHECK (state IN ('PENDING', 'SPENT')),
    PRIMARY KEY (issuer, proof_hash)
);

CREATE INDEX delegation_redemption_operation ON delegation_redemption (operation_id, issuer);

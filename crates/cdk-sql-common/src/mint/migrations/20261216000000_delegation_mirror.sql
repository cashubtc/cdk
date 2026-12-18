CREATE TABLE delegation_source (
    issuer TEXT PRIMARY KEY,
    registration TEXT NOT NULL,
    cursor BIGINT NOT NULL DEFAULT -1,
    suspended INTEGER NOT NULL DEFAULT 0,
    bootstrapped INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE delegation_keyset (
    id TEXT PRIMARY KEY,
    issuer TEXT NOT NULL REFERENCES delegation_source (issuer),
    keyset TEXT NOT NULL
);

CREATE INDEX delegation_keyset_issuer ON delegation_keyset (issuer);

CREATE TABLE delegation_event (
    issuer TEXT NOT NULL REFERENCES delegation_source (issuer),
    seq BIGINT NOT NULL,
    proof_hash TEXT NOT NULL,
    state TEXT NOT NULL,
    PRIMARY KEY (issuer, seq)
);

CREATE TABLE delegation_mirror (
    issuer TEXT NOT NULL REFERENCES delegation_source (issuer),
    proof_hash TEXT NOT NULL,
    state TEXT NOT NULL,
    PRIMARY KEY (issuer, proof_hash)
);

CREATE TABLE staged_keyset (
    id TEXT PRIMARY KEY REFERENCES keyset (id)
);

CREATE TABLE proof_firehose (
    id INTEGER PRIMARY KEY CHECK (id = 0),
    next_seq BIGINT NOT NULL,
    registration TEXT NOT NULL
);

CREATE TABLE proof_event (
    seq BIGINT PRIMARY KEY,
    y BYTEA NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('PENDING', 'SPENT', 'UNSPENT'))
);

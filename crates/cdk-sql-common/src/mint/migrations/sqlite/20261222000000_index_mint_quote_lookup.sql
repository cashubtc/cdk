CREATE INDEX idx_mint_quote_lookup
    ON mint_quote (lower(payment_method COLLATE "BINARY"), lower(pubkey), id COLLATE "BINARY")
    WHERE pubkey IS NOT NULL;

CREATE INDEX idx_mint_quote_lookup_mintable
    ON mint_quote (lower(payment_method COLLATE "BINARY"), lower(pubkey), id COLLATE "BINARY")
    WHERE pubkey IS NOT NULL AND amount_paid > amount_issued;

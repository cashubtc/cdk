ALTER TABLE public.keyset_counter
    ALTER COLUMN counter TYPE BIGINT,
    ADD CONSTRAINT keyset_counter_counter_range CHECK (counter BETWEEN 0 AND 4294967295);

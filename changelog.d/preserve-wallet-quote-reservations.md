Fixed

- cdk-sql-common/cdk-redb/cdk-supabase: Preserve a mint or melt quote's stored `used_by_operation` reservation when updating an existing quote via `add_mint_quote` or `add_melt_quote`.
- cdk-supabase: Check the PostgREST affected row count in `reserve_mint_quote` and `reserve_melt_quote` so same-operation double reservations return `QuoteAlreadyInUse` and concurrent releases do not trigger false failures.
- cdk-common/cdk-ffi: Custom `WalletDatabase` implementations must keep the stored `used_by_operation` when `add_mint_quote` or `add_melt_quote` updates an existing quote.

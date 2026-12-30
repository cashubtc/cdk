Removed

- cdk-common/cdk-sql-common: **BREAKING** - Remove `get_keyset_info`,
  `get_keyset_infos`, and `get_blind_signatures` from
  `cdk_common::database::MintAuthDatabase` (re-exported as
  `cdk::cdk_database::MintAuthDatabase`) and `SQLMintAuthDatabase`. Update
  custom `MintAuthDatabase` implementations by removing those three methods;
  auth keysets are stored and queried through `MintKeysDatabase` / `Mint`, and
  blind auth signatures are not persisted in the auth database.

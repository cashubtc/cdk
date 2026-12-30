Changed

- cdk-signatory: **BREAKING** - `SignatoryKeySet.version` is now `Option<u32>`, and is `None` when the keyset has no stored derivation path index.
  Wrap the value in `Some` when setting it, and handle `None` when reading it.

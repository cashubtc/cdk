Changed

- cdk/cdk-ffi: **BREAKING** - `RecoveryReport` now has `operations`, with the outcome of each operation that `recover_incomplete_sagas` handled, and is no longer `Copy`.
  Code that builds a `RecoveryReport` has to set the new field.

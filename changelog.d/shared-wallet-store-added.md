Added

- cdk-common/cdk-ffi: **BREAKING** - Add the required method
  `WalletDatabase::transition_proofs_state`. The included backends implement it
  without a schema change. Custom wallet databases, including those behind the
  FFI bindings, have to add it: move the listed proofs from one state to another
  only if they are still in that state and owned by the given operation, and
  return how many were changed. The check and the change must be one atomic
  write, such as a single `UPDATE ... WHERE`.

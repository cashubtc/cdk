Added

- cdk-common/cdk-ffi: **BREAKING** - Add the required method
  `WalletDatabase::transition_proofs_state`. The included backends implement it
  without a schema change. Custom wallet databases, including those behind the
  FFI bindings, have to add it: move the listed proofs from one state to another
  only if they are still in that state and owned by the given operation, and
  return how many were changed. The check and the change must be one atomic
  write, such as a single `UPDATE ... WHERE`.
- cdk-common/cdk-ffi: **BREAKING** - Add the required methods
  `WalletDatabase::add_proofs_if_absent` and
  `WalletDatabase::add_transaction_if_absent`. The included backends implement
  them without a schema change. Custom wallet databases have to add both, each as
  one atomic write. The first adds all of the proofs and returns `true`, or adds
  none and returns `false` if at least one is stored already. The second does the
  same for a single transaction. What is stored stays exactly as it is.

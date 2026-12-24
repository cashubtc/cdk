Changed

- cdk: `recover_incomplete_sagas` also releases proofs that are reserved by an
  operation without a saga, unless its transaction or its other proofs show that
  it went ahead. If several processes share a wallet store, stop every process
  that runs an older version first: releases up to 0.18.9 reserve proofs before
  they store the saga, so recovery could release a reservation in use.
  Applications that call `reserve_proofs` themselves have to store a saga for the
  operation first, and keep it for as long as the proofs are needed.
- cdk: Receiving a token, `check_proofs_spent` and `check_all_pending_proofs` keep
  spent proofs that have a stored derivation index, marked as `Spent`, instead of
  removing them. `get_all_proofs_with(None, None)` returns them.
- cdk: `recover_incomplete_sagas` marks a pending incoming transaction as failed if
  it has a saga ID, but neither a quote nor a stored saga. Such a receive stopped
  before its request.

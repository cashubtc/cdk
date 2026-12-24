Changed

- cdk: `recover_incomplete_sagas` also releases proofs that are reserved by an
  operation without a saga, unless its transaction or its other proofs show that
  it went ahead. If several processes share a wallet store, stop every process
  that runs an older version first: releases up to 0.18.9 reserve proofs before
  they store the saga, so recovery could release a reservation in use.
  Applications that call `reserve_proofs` themselves have to store a saga for the
  operation first, and keep it for as long as the proofs are needed.

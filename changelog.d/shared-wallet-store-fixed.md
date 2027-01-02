Fixed

- cdk: Direct sends from wallet instances that share a store no longer return the
  same proof, as long as all of them run this version.
- cdk: Wallet recovery releases proofs left reserved by an abandoned operation.
- cdk-supabase: `list_transactions`, `get_reserved_proofs` and `get_proofs_by_ys`
  return all rows instead of the first page.
- cdk: A swap that finishes late in another wallet instance keeps those of its new
  proofs that are already stored, with their state and owner.
- cdk: Receiving the wallet's own token no longer replaces its stored proofs.

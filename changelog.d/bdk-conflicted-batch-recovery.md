Fixed

- cdk-bdk: Detect `Broadcast` batches whose inputs are spent by a confirmed conflicting transaction, fail their pending intents, emit `PaymentFailed`, and evict the invalidated transaction from the wallet.
- cdk-bdk: Wait five minutes before retrying a transaction rejected by the backend. Transient broadcast errors remain eligible for retry on the next sync.

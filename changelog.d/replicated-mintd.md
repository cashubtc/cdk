Added

- cdk-mintd: Run several mintd replicas against one PostgreSQL database and a shared Redis HTTP cache with `[replication].enabled` or `CDK_MINTD_REPLICATION_ENABLED`.
- cdk-payment-processor: Add a BDK backend, so replicas can share one on-chain wallet.

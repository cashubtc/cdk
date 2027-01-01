Changed

- cdk-sqlite: Serialize pooled SQLite write transactions with a bounded FIFO async lock before `BEGIN IMMEDIATE`, avoiding SQLite busy-wait polling under concurrent writes.

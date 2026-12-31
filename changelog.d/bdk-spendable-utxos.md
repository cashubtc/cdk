Fixed

- cdk-bdk: On-chain quotes, payouts and spendable balances now exclude unconfirmed deposits and ineligible change. Payouts can still use verified wallet change within the 20-ancestor limit.
- cdk-bdk: Fee quotes now inspect at most four times `quote_max_input_count` unspent outputs (minimum 32), including skipped outputs. A quote can fail if eligible funds lie beyond that window.

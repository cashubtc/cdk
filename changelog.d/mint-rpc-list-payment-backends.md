Added

- cdk-mint-rpc: `PaymentMethodService.ListPaymentBackends` and the `list-payment-backends` CLI command list each payment backend, what it reports about itself, and the units and methods it serves.
- cdk-common: `MintPayment::get_backend_info()` lets a payment backend report its kind, implementation, version, ID, label and network. It defaults to reporting nothing.
- cdk: `Mint::get_payment_processors()` returns each payment processor once, with the units and methods it serves.
- cdk-lnd: The LND backend reports its node key, alias, version and network.

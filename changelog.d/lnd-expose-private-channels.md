Added

- cdk-lnd/cdk-mintd: Add an opt-in `expose_private_channels` setting for the LND backend, so BOLT11 invoices can include route hints for private channels. It is off by default because the hints disclose those channels and peers to anyone who sees the invoice.

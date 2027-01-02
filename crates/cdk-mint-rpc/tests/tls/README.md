# Test certificates

Throwaway certificates for `tests/grpc_server.rs`. The private keys are public,
so never use these files outside the tests.

- `ca.pem`: the authority the test server trusts
- `server.pem`, `server.key`: the test server, valid for `localhost` and `127.0.0.1`
- `client.pem`, `client.key`: a client signed by `ca.pem`
- `untrusted-client.pem`, `untrusted-client.key`: a client signed by a different authority

They expire in 2126. The authorities' private keys were not kept, so replace the
whole set at once: run `generate_certs.sh` twice with a longer `-days`, and use
the second run's client as `untrusted-client`.

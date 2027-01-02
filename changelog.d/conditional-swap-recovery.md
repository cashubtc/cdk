Fixed

- cdk: Persist non-deterministic (P2PK, P2BK, HTLC) swap output secrets and parent send preparation context before submission so interrupted conditional sends and swaps recover after crashes without losing funds or resurrecting spent outputs.

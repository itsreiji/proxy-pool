# Synthetic TLS fixtures

Generated once for the Vercel egress connector tests, never used outside them:

- `ca.pem` is a self-signed test CA.
- `api.example.pem` / `api.example-key.pem` is a server certificate for
  `api.example` signed by that CA.
- `other.example.pem` / `other.example-key.pem` is a certificate for a
  different host, used to prove hostname verification.

All private keys are synthetic and exist only for loopback test servers. They
must never be used for anything else.

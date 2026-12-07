---
title: Gateway Authentication & Token Specification
version: 1.0
date: 2024-06-01
author: Platform Security Team
status: deprecated
tags: [auth, security, rfc, tokens]
---

# Gateway Authentication & Token Specification (v1.0)

> Deprecated — superseded by `rfc_002_auth_v2.md`. Retained for audit provenance.

## Security Handling Notice

All signing keys MUST be stored inside a hardware security module (HSM) or KMS envelope with automatic 90-day rotation. Plaintext private keys MUST NEVER be committed to version control, written to container layers, or logged in crash dumps. Any breach suspicion triggers immediate key revocation across all edge gateways.

## Access Token Lifetime

Under v1.0, stateless JWT access tokens use **HS256** symmetric signing with a fixed TTL of **24 hours** (`86400` seconds).
When an expired token is presented, the gateway returns HTTP `401` with error code `ERR_TOKEN_EXPIRED_4012`.

## Refresh Flow

v1.0 does **not** rotate refresh tokens on reuse. Legacy mobile clients cache a single long-lived token for 30 days.
See `config/prod.toml` for runtime gateway flags.

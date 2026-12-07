---
title: Gateway Authentication & Token Specification
version: 2.0
date: 2026-09-15
author: Platform Security Team
status: active
supersedes: rfc_001_auth_v1.md
tags: [auth, security, rfc, tokens, ed25519]
---

# Gateway Authentication & Token Specification (v2.0)

This specification replaces the legacy [v1.0 auth spec](rfc_001_auth_v1.md) and aligns with [[architecture_cn]].

## Security Handling Notice

All signing keys MUST be stored inside a hardware security module (HSM) or KMS envelope with automatic 90-day rotation. Plaintext private keys MUST NEVER be committed to version control, written to container layers, or logged in crash dumps. Any breach suspicion triggers immediate key revocation across all edge gateways.

## Access Token Lifetime

Under v2.0, access tokens switch from HS256 to asymmetric **Ed25519 (EdDSA)** with a strict TTL of **15 minutes** (`900` seconds).
Expired tokens still return HTTP `401` with error code `ERR_TOKEN_EXPIRED_4012`, while revoked refresh chains return `ERR_REFRESH_REUSE_4019`.

## Refresh Token Rotation

Every refresh exchange invalidates the previous refresh token immediately and issues a new child token inside the same `family_id`.
If a previously rotated token is replayed, the entire token family is revoked within 500ms across all regional gateways.

## Rate Limiting Interaction

Token issuance endpoints share the per-tenant bucket implemented in [rate_limiter.rs](src/rate_limiter.rs) (`ERR_RATE_LIMIT_4291`).

# Temporary support diagnostics

The household owner explicitly approves support access in the Genesis panel. `POST /v1/support/access` returns a random token once, together with an access ID and expiry. The owner may give that token to support through a channel they choose. Genesis stores only its SHA-256 digest. The grant lasts at most 60 minutes and can be revoked early with `DELETE /v1/support/access/{access_id}`.

The token works only for `GET /v1/support/diagnostics`. It is not a household credential and cannot authenticate inventory, commands, voice, privacy, Behavior, or owner routes. The response is limited to the unit version, Home Assistant connection state, a bounded error category, and last inventory time and count. It contains no household ID, token, endpoint address, raw audio, transcript, or device names. Issuance logs only the access ID.

An owner token is required to issue or revoke this access. A missing, expired, wrong-household, or revoked support token receives 401. Expiry is enforced on every request, so no background cleanup is needed for authorization. The current bootstrap service token is separate and retains its existing behavior; it must not be shared as a support token.

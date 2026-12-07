# Genesis household privacy data

## Categories and access

| Category | Scope | Export | Erasure | Retention |
| --- | --- | --- | --- | --- |
| Voice transcripts | Individual household member | Owner or member, own records only: `GET /v1/privacy/transcripts` | Own content: `DELETE /v1/privacy/transcripts` | Content is cleared after 30 days |
| Approved voice memory | Shared household | Owner: `GET /v1/voice/memory/export` | Owner: `DELETE /v1/voice/memory` | Until owner deletes it |
| Operational command and voice audit | Household | Not available through the personal privacy API | Preserved for command outcome and incident evidence | Until a separate audit retention policy is approved |
| Behavior access and grants | Household | Not available through the personal privacy API | Active grants are preserved for authorization and relock | Grant lifecycle; deletion requires a separate safe revocation flow |
| Energy samples (ELYSIUM-497) | Household | Owner: `GET /v1/energy` (consumption, not raw samples) | Not available separately | Deleted after 35 days; consumption reveals when someone is home |
| Energy plan and its transitions (ELYSIUM-497) | Household | Owner: `GET /v1/energy/plan` | Not available separately | Transitions deleted after 35 days; approved plans kept as the approval record. The commands themselves stay in the command ledger |

`GET /v1/privacy/categories` returns the available categories and the caller's permissions. Guests and service identities cannot use the personal privacy API. The owner cannot export another member's personal transcripts.

Transcript erasure clears text in executed voice commands and pending confirmations, while preserving command IDs, outcomes and confirmation state needed for idempotency and recovery. Export does not include confirmation tokens or secrets. The retention sweep runs on startup and hourly; export and deletion also apply retention before responding.

Each personal erasure writes an audit event with category, actor, time and affected row count. The audit contains no transcript text. A member can retrieve only their own events with `GET /v1/privacy/erasure-audit`.

This API does not claim to erase all household data. Shared voice memory deletion and operational audit retention remain separate owner and governance decisions. Production deployment and physical device validation are separate from these code-level checks.

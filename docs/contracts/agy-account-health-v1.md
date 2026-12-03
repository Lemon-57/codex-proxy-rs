# Contract v1: Antigravity data-plane account health

Status: frozen for implementation. Base: branch `release/v3.61.0-merged-20261203` at the merge commit (base_sha is recorded in the task brief).

## Problem

Google rejects generation on some Antigravity (AGY) OAuth accounts while token refresh and quota polling still succeed. Today `providers/antigravity/src/provider/feedback.rs` returns early for 403 and 404, so nothing is written to `provider_accounts`. The admin list keeps showing `normal`, and the scheduler keeps routing to these accounts. An upstream 404 also reaches clients as 400 "Invalid upstream request." with no failover.

## Classes

Apply only when all of these hold: the account is an OAuth account (`authentication_kind == "oauth"`; the v3.61.0 API-key upstream accounts are unchanged); `send_state == Sent`; and the response is a complete Google error document from cloudcode-pa.

| Class | Match | Account state written |
|---|---|---|
| H1 banned | HTTP 403 and an ErrorInfo detail with `reason == "TOS_VIOLATION"` (domain `cloudcode-pa.googleapis.com`), or `status == "PERMISSION_DENIED"` with a message containing "violation of Terms of Service" (case-insensitive) | `credential_state = banned`, `last_error_reason = account_banned` |
| H2 unverified | HTTP 403 and an ErrorInfo detail with `reason == "VALIDATION_REQUIRED"` or `metadata.validation_url` (reuse `validation_challenge_from_error`) | `credential_state = invalid`, `last_error_reason = account_unverified` |
| H3 not found | HTTP 404 with `status == "NOT_FOUND"` on a generation call (generateContent / streamGenerateContent, including the forced-SSE path). Not countTokens, catalog, quota, or loadCodeAssist | `credential_state = invalid`, `last_error_reason = upstream_not_found` (new reason) |

All other 403 and 404 shapes keep their current behavior.

`last_error_message` uses one of these formats (whitespace collapsed; total at most 500 chars; never tokens or request content):
- H1: `Google 403 TOS_VIOLATION: <upstream message ≤240>` plus ` Appeal: <appeal_url>` when `metadata.appeal_url` is a safe https URL.
- H2: `Google 403 VALIDATION_REQUIRED: <validation_error_message or message ≤200>` plus ` Verify: <validation_url>` when it is a safe https URL.
- H3: `Google 404 NOT_FOUND (<upstream model id>): Requested entity was not found.`

A safe URL is https and its host is `accounts.google.com`, `support.google.com`, any `*.google.com`, or `forms.gle`. Extend `safe_google_https_url` or add a sibling helper. Never echo other hosts.

## Data-plane effects

1. Failover. H1–H3 errors get `.with_replay_safe().with_pre_delivery_retry()`, the same treatment 401 and 429 get in `feedback.rs`, so the coordinator can retry on another eligible account within its existing budgets. The retry must never reuse the same account. Use the existing per-attempt exclusion; do not rely on the async state write landing first.
2. Client mapping when no attempt succeeds:
   - H1 and H2 keep the existing 502 "The upstream account cannot access the service." path.
   - H3 must stop mapping to 400 "Invalid upstream request." Classify it so it reaches the same 502 account-access message, for example `ProviderErrorKind::PermissionDenied` or an existing account-unavailable kind.
   - Add no new client-visible strings; keep the closed static set.
3. Persistence:
   - Use the existing `apply_state_change` (`AccountStateChange`: expected_revision, credential_state, observed_at, error_reason, message), the same path AGY refresh uses for `CredentialInvalid`.
   - Write only when `records_account_feedback` is true, or from the recheck/verify paths below.
   - Write failures are logged and never change the response.
4. Monotonic guard. Ranks are banned (3) > invalid (2) > expired (1) > ready (0); `upstream_not_found` is rank 2 together with invalid. Never downgrade. Never touch `enabled`.
5. Scheduling exclusion comes from the existing rule `status != Normal` → `AccountSchedulingBlocker::LocalAvailability`. Do not add a parallel blocker.

## Recovery

All automatic clears go through one guarded CAS. It sets `credential_state = ready` and nulls `last_error_reason` and `last_error_message` only when:
- the current pair (credential_state, last_error_reason) is one of (banned, account_banned), (invalid, account_unverified), (invalid, upstream_not_found), and
- the revision matches.

It must never clear `credential_invalid`, `credential_expired`, or any other reason.

- R1 Re-authorization (credential rotation): keep the existing behavior, which already clears.
- R2 Admin verify (`quota.verify` / `verify_authorization` for AGY):
  - Validation challenge returned: write H2 with the challenge URL.
  - Full success (project, catalog, and quota all OK, no challenge): clear only `account_unverified`.
- R3 Generation success clears. A completed 200 generation for an account currently in H1–H3 clears via the guarded CAS. This covers the admin connection test and the recheck probe; normal traffic cannot reach non-normal accounts.
- R4 Automatic recheck worker in gateway-admin, modeled on `freeze_recovery.rs`:
  - Scheduled worker with a lease and a tick of 30–60 s.
  - Probes only enabled AGY OAuth accounts in H1–H3.
  - Schedule after marking: H2/H3 at 5, 10, 20, 40, then every 60 minutes; H1 every 6 hours. In-memory attempt counters are fine; after a restart the schedule starts again at 5 minutes.
  - Probe: `accounts.test_connection(<diagnostic-bypass target>, model)` plus a drain like `drain_probe`.
  - Probe model: the upstream model parsed from the H3 message if present; otherwise the first model from `accounts.models(account, false)`.
  - At most 2 probes per tick; never probe disabled accounts.
  - On success, apply the R3 clear if not already applied. On the same failure, advance the backoff. On a different H-class, write the new class, subject to the monotonic guard.
- R5 Admin "recover": keep the existing behavior.
- Token refresh must keep H1–H3. Verify that the existing rank guard covers `refresh_due` → `compare_and_swap_credential` for AGY, and add a test.

## Admin API and UI

- Backend: `AccountErrorReason::UpstreamNotFound` ↔ `"upstream_not_found"` (enum, `as_str`/parse, rank mapping, every exhaustive match). The SQL `admin_status` in `provider_accounts/admin_queries.rs` must count H1–H3 as `error` so the list filter and the "待处理" summary include them.
- Frontend: add `upstream_not_found` to the `AccountErrorReason` union, `errorReasonLabels`, `errorRecoveryHints`, and the en / zh-Hans / zh-Hant `accounts.json` files.
  - Label: en "Upstream returned 404 (entity not found)"; zh-Hans "上游返回 404（实体不存在）"; zh-Hant "上游返回 404（實體不存在）".
  - Hint (zh-Hans): "Google 返回 Requested entity was not found。系统会自动复测，成功后自动恢复调度；持续出现请重新授权或更换账号。"
  - `account_unverified` and `account_banned` hints must read correctly for AGY without degrading OpenAI. Make them provider-aware if the presenter knows the provider; otherwise use provider-neutral wording.
  - Show `errorMessage` in the status badge detail. Render the safe https URLs it contains (Verify / Appeal) as links with `target=_blank rel="noopener noreferrer"`. No `v-html` of raw text.
- Observability: emit tracing info with static messages on every mark and clear (account id, class). Never log bodies or tokens.

## Non-goals

No DB migration (reuse the existing columns). No change to OpenAI or xAI behavior. No change to `enabled`. No change to the existing account-error-protection freeze feature or its settings.

## File whitelist

- `backend/crates/providers/antigravity/{src,tests}/**`
- `backend/crates/gateway-core/src/account/**`
- `backend/crates/gateway-core/src/error/mod.rs`
- `backend/crates/gateway-store/src/postgres/provider_accounts/**`
- `backend/crates/gateway-store/tests/**`
- `backend/crates/gateway-admin/{src,tests}/**`
- `backend/crates/gateway-api/src/admin/accounts/**`
- `backend/crates/gateway-api/tests/**`
- `frontend/src/api/modules/accounts/types.ts`
- `frontend/src/views/accounts/**`
- `frontend/src/i18n/locales/{en,zh-Hans,zh-Hant}/accounts.json`

Anything else, including migrations, lockfiles, `release/version.yaml`, and other providers, needs a written justification in the delivery report.

## Acceptance tests (must exist and pass)

1. Classification uses these fixtures, built from real production shapes with URLs replaced by examples:
   - H1: `{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION","domain":"cloudcode-pa.googleapis.com","metadata":{"uiMessage":"true","appeal_url":"https://forms.gle/EXAMPLE","appeal_url_link_text":"Submit Appeal"}}]}}`
   - H2: `{"error":{"code":403,"message":"Verify your account to continue.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","domain":"cloudcode-pa.googleapis.com","metadata":{"validation_learn_more_link_text":"Learn more","validation_learn_more_url":"https://support.google.com/accounts/answer/EXAMPLE","validation_error_message":"Verify your account to continue.","validation_url_link_text":"Verify your account","validation_url":"https://accounts.google.com/v3/signin/continue?EXAMPLE"}},{"@type":"type.googleapis.com/google.rpc.Help","links":[{"description":"Verify your account","url":"https://accounts.google.com/v3/signin/continue?EXAMPLE"}]}]}}`
   - H3: `{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}`
   - Negatives: a 403 with another reason; a 404 on countTokens; an API-key account; a URL on a non-Google host in metadata (must be dropped).
2. Feedback: the written triples are exact; the replay-safe and pre-delivery flags are set; nothing is written when `records_account_feedback == false`.
3. Projection and scheduling: (invalid, upstream_not_found) gives status Error with reason `upstream_not_found` and is blocked; the reason string round-trips.
4. Guarded clear and rank: clears only the H pairs; refuses other reasons and stale revisions; `upstream_not_found` is rank 2; token refresh keeps H states. Write PG tests if they can run; otherwise document the SQL and leave a unit-test seam.
5. Verify: a challenge writes H2 with the URL; success clears only `account_unverified`.
6. Recheck worker: due schedule and backoff, skips disabled accounts, success clears, failure advances.
7. Client mapping: an H3 exhaustion returns the 502 static account-access message, not 400.
8. Frontend: `pnpm` typecheck/lint/build pass; keys exist in all three locales.

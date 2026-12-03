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

## Amendment v1.1 (after review round 1)

This amendment replaces any conflicting part of v1. Base: commit 41ea51619640d89c9684a38fcc8a73350e031716.

### A1. Schema
- Migration `0001_initial.sql` defines `provider_accounts_error_reason_ck`, which rejects `upstream_not_found`. Production has the same constraint.
- Add one migration, `backend/migrations/0067_antigravity_upstream_not_found_reason.sql`, and register it in `.frozen-sha256`. It contains:
  - `set local lock_timeout = '5ms';` and `set local statement_timeout = '500ms';`
  - a single `alter table provider_accounts` that drops the constraint and adds it again as `not valid`, with the same five values plus `'upstream_not_found'`;
  - `alter table provider_accounts validate constraint provider_accounts_error_reason_ck;`
- The migration only adds an allowed value, and older gateways never write it.
- The Non-goals line "No DB migration" now reads: no migration other than 0067.

### A2. Rollout gate
Older gateways that share the database fail whole account-list queries when a row holds an unknown `last_error_reason`. Their token-refresh CAS can also overwrite health states. While any older gateway runs, nothing from H1–H3 may be persisted.

`CPR_AGY_HEALTH_MARKS_ENABLE_FILE` controls this:
- Unset or blank: marks are persisted as specified.
- Set: marks are persisted only while the named path exists. Check the path on every mark attempt.

While the gate is closed:
- Classification, the failover flags, the 502 mapping, and in-memory strike tracking still apply.
- Nothing is written to the database.
- Each deferred mark logs one static info message with the account id and class.

The gate covers data-plane marks, recheck-probe marks, and verify (R2) challenge writes. It never blocks clears. Log the gate configuration once at startup.

### A3. H3 confirmation
This replaces "persist H3 on the first 404". Keep a bounded, process-local tracker with a window W of 10 minutes:
- Strike: one classified H3 for an (account, upstream model) pair.
- Model success: any HTTP 200 generation response for the model, on any account.
- Model-level suspicion for model M: at least 2 distinct accounts recorded an H3 for M within W, and M had no model success within W.

Rules:
- Persist H3 for (A, M) only when A has at least 2 strikes for M within W and M is not under model-level suspicion.
- A first strike only fails over (per-attempt exclusion). It maps to 502 when no attempt succeeds.
- H1 and H2 are still persisted on a single observation.

Recheck model:
- Use the model recorded in the H3 message only if it is still in the account's current catalog (`accounts.models(account, false)`).
- Otherwise use the first model in that catalog.

### A4. Credential failures take precedence over H2/H3
- Remove the early `defer_refresh` branch for marked accounts in `credential/service.rs`.
- Remove the SQL guard in `repository.rs` that stops `credential_invalid` from replacing AGY `account_unverified` or `upstream_not_found`.
- A refresh-token rejection on an H2/H3 account then writes (invalid, credential_invalid) under the normal equal-rank rule. H1 (rank 3) stays.

### A5. Writes off the request path
- Data-plane marks and clears run in a spawned task with a 2 s timeout.
- Failures are logged with static messages and never change the response.
- Verify (R2) may await its write with the same 2 s timeout.

### A6. Recheck worker
- `probe` returns Succeeded, Failed, or Skipped. Only Failed advances the backoff.
- Skipped covers a pre-check mismatch, a catalog read error, an empty catalog, and a vanished candidate. A skipped account is evaluated again after one tick, with the attempt count unchanged.
- For every class, the first due time is counted from max(marked_at, the first cycle this worker ran in this process).

### A7. Small fixes
- No `expect` on the request path.
- A safe URL must have no explicit port, or port 443.
- Trait methods added for the recheck must not have silent `Ok` defaults. An `Err` default is acceptable.
- The Verify and Appeal link labels shown in the UI come from i18n. The English tokens may remain as parse markers in the stored message.
- Drop the redundant `coalesce(credential_observed_at, updated_at)`.

### A8. Verification
- Run PostgreSQL checks against a schema built from the repository migrations 0001–0067, not hand-made tables, so constraints and triggers apply.
- The whitelist adds `backend/migrations/0067_antigravity_upstream_not_found_reason.sql` and `backend/migrations/.frozen-sha256`.

### A9. Additional acceptance tests
1. Provider-level failover with two accounts: account A returns H1, H2, or H3 and account B returns 200. The request completes on B and never reuses A. When every attempt fails with H3, the request ends in the 502 path.
2. Generation 404 on an API-key account is not classified.
3. Classification works for the non-forced-SSE `generateContent` 404 and for a streaming 403.
4. An incomplete error body is not classified.
5. A long multibyte message stays at most 500 characters, is valid UTF-8, and keeps a safe link.
6. H3 strikes:
   - The first strike is not persisted and the second is.
   - Two accounts returning 404 for one model with no success is not persisted.
   - A recent model success lets the two-strike rule apply.
7. With the gate closed nothing is written. With the gate open marks are written.
8. Worker:
   - At most 2 probes per tick, in due order.
   - The schedule resets when the class changes or the account is marked again.
   - Success removes the entry.
   - Skipped does not advance the backoff.
   - Disabled accounts are skipped.
9. PostgreSQL:
   - `credential_invalid` replaces H2/H3 when its observation is newer.
   - A rank-1 write is refused over H3.
   - H1 replaces H3.
   - The `$17` refresh path keeps ready accounts working.
   - The relaxed constraint accepts `upstream_not_found`.

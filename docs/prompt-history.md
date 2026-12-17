# Prompt History filter investigation and manual QA

## Status

The account-filter mismatch was reproduced manually and traced to the way prompt
records and route attempts are stored and queried. The chosen behavior is now
implemented: account, provider, and model filters match successful attempts,
consistent with Context Usage. Prompt capture now keeps only the latest user
turn from a conversation transcript, and older multi-text records are marked
and displayed as legacy captures. Regression tests cover failover, repeated
attempts on one route, transcript extraction, and legacy rows. Remaining cases
are a manual QA checklist.

## Observed behavior

An isolated gateway was run against a local mock upstream and exercised from the
dashboard with Playwright. The test data was:

| Request | Route outcome | Input tokens shown in Context Usage |
| --- | --- | ---: |
| Seed prompt A | Account A succeeds | 5 |
| Seed prompt B | Account B succeeds | 7 |
| Retry prompt C | Account A returns 401, then account B succeeds | 11 |

The observed Context Usage totals were 5 tokens for Account A and 18 for Account
B. Prompt History returned Retry prompt C under both the Account A filter and
the Account B filter. In both results its route metadata listed both attempts.

As a control, changing the model filter between `gpt-5.3` and `gpt-5.4` changed
the prompts returned, and the browser sent the changed filter values. This
rules out a stale frontend filter as the cause of the reproduced account
behavior. Different prompts with a single route can still produce different
results; the same prompt appears under multiple filters when its request has
multiple recorded route attempts.

## Root cause

Prompt History is keyed by the incoming client request, while routing and usage
history are recorded per attempt:

1. The gateway extracts user text and creates one `request_id` before routing.
   That ID is kept in request state for the rest of the client request.
2. `append_usage_history` adds a route context to that same prompt ID for every
   usage-history entry. The failure path and success path both call it. The
   context record contains provider, account, and model, but no success/failure
   outcome.
3. Prompt History's SQL uses `EXISTS` against the request's route contexts. A
   prompt therefore matches a route filter when any recorded context matches.
4. After selecting prompt rows, the loader fetches every context for each
   prompt. The dashboard renders all of them, including routes that did not
   match the selected filter.
5. Context Usage aggregates only `usage_history` rows where `success = 1`.

Before the fix, the route filter meant “this request had an attempt on this
route,” while Context Usage meant “this route produced a successful usage
record.” In the reproduced failover, the failed Account A attempt was enough to
make Retry prompt C match Account A, even though A contributed no tokens. The
successful Account B attempt also made the same prompt match B. Since the
selected prompt was then returned with all route contexts, both filtered views
showed the same prompt and both routes.

This behavior followed from the persisted data and query semantics; the browser
did serialize changed filters. The old schema could not distinguish a
successful route from a failed attempt when returning route context.

### Evidence in the original code and current fix

- Prompt extraction and creation of a single request ID happen before routing
  in [`src/main.rs`](../src/main.rs#L22120).
- Failed and successful usage entries both reach `append_usage_history` from
  [`src/main.rs`](../src/main.rs#L32240) and
  [`src/main.rs`](../src/main.rs#L32357). That function now stores the usage
  entry's success value with its route context at
  [`src/main.rs`](../src/main.rs#L31712).
- The old context table had no outcome column. The current schema and migration
  add a nullable outcome in
  [`src/user_prompt_history.rs`](../src/user_prompt_history.rs#L636); old rows
  stay unknown.
- The original `EXISTS` match accepted any route context. The current predicate
  requires `successful_attempt_recorded = 1` in
  [`src/user_prompt_history.rs`](../src/user_prompt_history.rs#L288), then loads
  all route contexts for each selected prompt.
- Context Usage requires `success = 1` in
  [`src/usage_store.rs`](../src/usage_store.rs#L479).
- The UI serializes selected filters in
  [`src/main.rs`](../src/main.rs#L11615) and renders the route outcome in
  [`src/main.rs`](../src/main.rs#L11631).

## Duplicate transcript text

The screenshots show a single timestamped request displaying several numbered
user texts that are separate earlier turns. The cause was in capture, not the
timestamp or filter query: Codex-style Responses requests include the ongoing
conversation in their `input` array, while the extractor walked every user
message and stored all of them on each incoming request. The dashboard then
rendered every stored string. Later requests therefore repeated earlier user
turns inside their own history entries.

Capture now keeps the last user turn for Chat Completions messages, Responses
input arrays, and Google contents. It preserves all recognized text segments
inside that last turn. A transcript ending in an assistant or tool continuation
does not create another prompt record. Each incoming request still has its own
record, so identical prompts submitted twice remain two entries.

Existing database rows do not contain message-boundary metadata, so their exact
current turn cannot be reconstructed reliably. A schema migration marks these
rows as legacy. The dashboard shows their last captured text segment first,
labels the recovery limit, and keeps every stored segment under an expandable
“Show complete saved capture” section. New rows carry a marker stating that
only the latest user turn was captured and render normally.

## Confirmed filter contract

The user chose **successful attempts only** for account, provider, and model
filters, aligning Prompt History membership with Context Usage. A prompt with no
successful route remains visible with no route filters. When a filtered result
includes a prompt, its route metadata still lists all recorded route contexts;
each context says whether a successful attempt was recorded, only failed
attempts were recorded, or the outcome is unknown.

Contexts are unique by request, provider, account, and model, so repeated
attempts on the same tuple remain aggregated. `successful_attempt_recorded` is
true if any recorded attempt for that tuple succeeded. It does not claim that
all attempts succeeded or provide an attempt count. Failed-only routes do not
match route filters. Existing rows upgraded from the old schema receive an
unknown outcome and are not treated as successful; they remain visible in
unfiltered history and are labeled as unknown.

The filter option endpoint also derives provider/account/model options from
successful usage rows (`success = 1`) in [`src/usage_store.rs`](../src/usage_store.rs).
An account used only by failed attempts is absent from the picker even though
the failed attempt is retained as prompt context. Such a request remains
available in unfiltered Prompt History. The manual reproduction used an Account
A that also had an earlier successful seed request, so it was available in the
picker.

## Related time-range discrepancy

Prompt History filters `user_prompt_history.recorded_at`, which is set when the
request arrives. Context Usage filters the usage-history timestamp written when
an attempt completes. For a request that starts before or inside the selected
window and completes on the other side of a boundary, the two views can
disagree even with identical date controls. Prompt History's displayed time is
explicitly request arrival time. This is separate from the account retry root
cause, but should be covered by acceptance criteria.

## Manual QA cases

Use a mock upstream with deterministic routes, response statuses, and token
usage. Unless a row says otherwise, compare the Prompt History request and
result with the Context Usage selection and inspect the actual request query
parameters in the browser network panel. Cases marked **Executed** were run
during the investigation or as implementation regressions; the other cases
remain manual QA checks.

| ID | Scenario and steps | Expected check |
| --- | --- | --- |
| 1 | Change the model filter from a model used by prompt A to a different model used by prompt B. | The request contains the new `model_options`; Prompt History membership changes accordingly. **Executed:** changed model values reached the server and returned different prompts. |
| 2 | Select Account A, then Account B, where each has a distinct successful prompt. | The `account_options` pair changes with the selection, and each single-route prompt appears only for its own account. |
| 3 | Select Provider A, then Provider B, with distinct successful prompts. | The `providers` parameter changes, and results follow the selected provider. |
| 4 | Have one account/provider pair with successful usage and another pair used only for failed attempts; inspect available options. | The failed-only pair is absent from the picker, consistent with Context Usage's success-only options. Its failed prompt remains visible with no route filters. |
| 5 | Select provider, account, and model together, including same-named accounts/models under two providers. | Filters intersect, and account/model selections remain scoped to their provider pair; no accidental cross-provider match. |
| 6 | Select two accounts or models under one provider. | Results match either selected pair (OR within a field) while still respecting other selected filter groups; a prompt appears once even if multiple contexts match. |
| 7 | Remove an account/model pill, remove its provider, and clear all selections. | Removed filters disappear from subsequent requests; removing a provider also removes its dependent account/model selections. An unfiltered view has no hidden stale filters. |
| 8 | Change filters quickly while requests are in flight; close and reopen Prompt History after changing the selection. | An older response does not overwrite the latest result. Reopening uses current filters and resets the old page cursor/list. |
| 9 | Reproduce failover: Account A returns 401, then Account B succeeds for the same client prompt. | **Pre-fix upstream reproduction executed:** the prompt appeared under both filters. **Post-fix endpoint/UI check executed with a deterministic stored record:** only B matched; unfiltered history included it; the modal labeled A “failed attempts only” and B “successful attempt recorded.” A fresh upstream failover was not run after the code change. |
| 10 | Make every upstream attempt fail for a request with user text; check with no route filters and with an account filter. | **Automated regression:** unfiltered history includes the failed-only prompt; its account filter returns no prompt. |
| 11 | Retry multiple times on the same provider/account/model, with both a failure and a success. | **Automated regression:** one prompt and one aggregated context are returned; success remains recorded when a later same-route failure arrives. The route matches because at least one attempt succeeded. |
| 12 | First attempt succeeds on Account A, then a later retry fails on Account B. | **Automated regression:** A matches; B does not. The prompt remains in unfiltered history, and its contexts report success for A and failed-only for B. |
| 13 | Fail over between providers that have the same account label and model name. | Provider/account/model pairs stay distinct; a provider filter cannot match a different provider just because the account/model strings are equal. |
| 14 | Submit the same user text twice as two separate client requests. | Two prompt records appear, ordered by request record ID/time; history does not merge separate requests based only on equal text. |
| 15 | Use the default “Last 24 hours” view and inspect a prompt comfortably inside the window. | Prompt and usage both include it when its request and completion timestamps are inside the range; verify the query includes a 24-hour date range. |
| 16 | Set a custom date window and create requests exactly at its start and end. | The Prompt History SQL uses inclusive `>= start` and `<= end`; boundary inclusion is consistent with the accepted API contract. |
| 17 | Send equivalent start/end instants using different RFC3339 offsets. | Equivalent instants return the same prompt set; local display timezone does not change filtering. |
| 18 | Start a long request just before the selected start time and complete it inside the window. | Expected current behavior: Context Usage can include the completion while Prompt History excludes the prompt arrival. Record whether product acceptance expects this difference or a shared timestamp basis. |
| 19 | Start a long request inside the window and complete it after the selected end time. | Expected current behavior: Prompt History can include the prompt while Context Usage excludes its later usage row. Record the accepted contract. |
| 20 | Submit both date bounds omitted, only one bound, an invalid RFC3339 date, start >= end, exactly 720 hours, and more than 720 hours. | The API accepts both bounds omitted (unbounded query), rejects only-one-bound, malformed, non-positive, and over-720-hour ranges with HTTP 400, and accepts valid ranges up to and including 720 hours. The dashboard normally sends both bounds. |
| 21 | Load histories containing 19, 20, and 21 matching prompts. | The UI's first page contains at most 20; `has_more` is false at 20 or fewer and true when older matches remain. |
| 22 | Load multiple pages with active filters and enough matching prompts. | Pages stay in descending prompt ID order, use `before_id`, and contain no repeated rows or rows outside the active filters. |
| 23 | Load page one, close the modal, change filters, and reopen it. | The new query starts without `before_id`, clears prior rows, and uses the new filter set. |
| 24 | Query immediately after a request, after the persistence flush, and after gateway restart. | Prompt and route contexts become visible after persistence, survive restart, and do not become permanently detached or missing. Check both the prompt and context tables' eventual state. |
| 25 | Prune by retention age and maximum entry count after recording multi-route prompts. | Removed prompt rows are absent, retained prompts remain, and contexts orphaned by pruning are removed. |
| 26 | Submit a multi-turn Chat Completions, Responses, or Google transcript whose final turn is a user message with multiple text segments. | Earlier turns are not repeated; all recognized text segments from the latest user turn remain in order. **Automated:** covered for all three protocols. |
| 27 | Include system/developer text, tool calls/results, schemas, media payload metadata, and a request with no recognized user text. | Non-user fields are not stored as prompt text; a request with no extractable user text does not create an empty prompt-history row. |
| 28 | Submit empty text, text at the 64 KiB storage limit, oversized text, and multibyte UTF-8 at the truncation boundary. | Empty strings are skipped; stored text respects the byte cap without splitting a UTF-8 character; `truncated` is set only when content was cut. |
| 29 | Call the endpoint with malformed filter JSON/pairs, blank or oversized values, more than 100 filter values, invalid `before_id`, disabled/unconfigured admin auth, and a missing/invalid session when auth is configured. | Invalid inputs return HTTP 400 (including `before_id <= 0`); disabled or unconfigured admin auth returns HTTP 403, while a missing/invalid session under configured auth returns HTTP 401. No request should return partial or cross-filtered data. |
| 30 | Send a Responses transcript ending in a function call/output continuation without a new user turn. | No second Prompt History row is recorded for the carried-forward user text. **Automated and local gateway/manual UI executed.** |
| 31 | Submit identical prompt text in two separate requests. | Both requests remain separate entries. **Automated and local gateway/manual UI executed.** |
| 32 | Open an old database containing a multi-text record written before turn boundaries were stored. | Migration marks the row as legacy. The last captured segment is shown first with a recovery note, and the complete original capture remains expandable. **Automated migration and local dashboard UI executed.** |

## Test evidence and limits

- **Executed:** model filter change with network inspection; it produced distinct
  result sets and updated request parameters.
- **Executed:** two-account failover reproduction with 5, 7, and 11 input-token
  seed/outcome values; Context Usage totals were 5 for A and 18 for B, while
  Prompt History showed the retry prompt under both filters with both routes.
- **Executed after fix through the live gateway and browser:** an isolated
  deterministic failover record was added to the scratch database. The
  authenticated Prompt History endpoint excluded it for failed Account A,
  included it for successful Account B, and included it unfiltered. The modal
  displayed both route outcome labels.
- **Executed after turn-capture fix through a local gateway and mock upstream:**
  a transcript with old and current user turns returned HTTP 200 and appeared as
  only the current turn; a tool continuation also returned HTTP 200 but created
  no prompt row; two identical prompt requests appeared as two separate rows.
  The dashboard GET returned 200, displayed three matching records, and showed
  no browser console errors. An unauthenticated history request returned 401.
- **Executed legacy display check:** an isolated pre-fix gateway wrote a
  multi-turn row into the test database. After upgrading, the dashboard showed
  the last segment first and exposed all original segments in the collapsed
  details. The local database query confirmed the legacy marker is false and
  new records are marked true.
- **Automated:** `cargo test --locked --bin io-gateway` passed all 844 tests,
  including the seven new Prompt History regression tests. `cargo fmt --check`
  passed.
- **Not manually rechecked after the fix:** a fresh upstream failover through
  routing and usage persistence. The original Playwright reproduction remains
  pre-fix evidence; the other manual matrix cases remain acceptance QA.

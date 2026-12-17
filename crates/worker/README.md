# Donetick Cloudflare Worker (Rust port)

This directory holds the Cloudflare-native Donetick backend written in Rust.
It runs as a Cloudflare Worker and uses D1 for SQLite storage, R2 for chore
attachments and static assets, KV for short-lived state, Durable Objects for
realtime WebSockets, Queues for delivery retries, and cron triggers for
scheduling.

## Layout

- `src/lib.rs` — HTTP router, CORS, shared error handling, and the cron handler.
- `src/auth.rs` — JWT access tokens, refresh-token sessions, API token lookup,
  password hashing (bcrypt), and scope checks.
- `src/db.rs` — D1 query helpers and JSON row accessors.
- `src/recurrence.rs` — next-due-date engine for all frequency types and schedule bounds.
- `src/todoist.rs` — Todoist-style Quick Add parser and filter query evaluator.
- `src/notify.rs` — notification delivery, digests, outgoing webhook events, and realtime event publishing.
- `src/mfa.rs` — MFA verification and backup codes.
- `src/email.rs` — password-reset email helpers.
- `src/totp.rs` — TOTP generation/verification for MFA.
- `src/bridge.rs` — hosted Bridge relay client.
- `src/httpc.rs` — outbound HTTP helper.
- `src/routes/` — endpoint handlers grouped by area (auth, users, circles, chores,
  things, labels, filters, projects, rewards, storage, devices, sync, calendar, MCP,
  extras, oauth, payments, realtime, bridge, resource, static pages).
- `schema.sql` — full D1 schema ported from the Go GORM models plus Todoist-style tables.
- `migrations/001_todoist_features.sql` — adds the new columns/tables to an existing D1 database.
- `migrations/002_data_backfill.sql` — backfills API token scopes and sync versions for databases ported from Go or created by an earlier Worker build.
- `migrations/003_optional_integrations.sql` — adds Google Calendar integration
  storage, location reminders, and external calendar columns on chores.
- `migrations/004_go_data_migrations.sql` — data migrations ported from the old
  Go server (chat ids, notification templates, week pattern rename, history
  timestamps, private flag).
- `src/routes/integrations.rs` — Google Calendar two-way sync, AI task
  suggestions, and location reminders.
- `src/realtime_do.rs` — Durable Object `RealtimeHub` for WebSocket fan-out.
- `wrangler.toml` — Worker bindings, Durable Object, Queue, and cron trigger.

## Cloudflare bindings

| Binding | Type | Use |
| --- | --- | --- |
| `DB` | D1 database | All persistent state |
| `ASSETS` | R2 bucket | Chore attachments and uploaded assets |
| `CACHE` | KV namespace | Realtime tickets and OAuth state |
| `REALTIME` | Durable Object (`RealtimeHub`) | Circle WebSocket fan-out |
| `NOTIFY_QUEUE` | Queue producer/consumer | Async notification delivery and webhook retries |
| `EMAIL` | Email Workers binding (optional) | Inbound email-to-task |
| `JWT_SECRET` | Secret | HS256 signing key for access tokens |
| `JWT_SESSION_HOURS` | Var | Access token lifetime (default 168) |
| `JWT_MAX_REFRESH_HOURS` | Var | Refresh token lifetime (default 1440) |
| `CORS_ALLOW_ORIGINS` | Var | Comma-separated allowed origins (default `*`) |

## Setup

```bash
cd worker
# 1. Create a D1 database and copy its id into wrangler.toml.
npx wrangler d1 create donetick
# 2. Create the R2 bucket.
npx wrangler r2 bucket create donetick-assets
# 3. Create the schema.
npx wrangler d1 execute donetick --file=schema.sql --remote
# 4. Set the JWT secret.
npx wrangler secret put JWT_SECRET
# 5. Install worker-build and start the dev server.
cargo install worker-build
npx wrangler dev
```

Deploy with `npx wrangler deploy`. The cron trigger (`*/5 * * * *`) cleans up
expired sessions, creates due-date and reminder notifications, delivers pending
notifications and digests, and retries/settles webhook deliveries.

For an existing database, apply the migrations once, in order:

```bash
npx wrangler d1 execute donetick --file=migrations/001_todoist_features.sql --remote
npx wrangler d1 execute donetick --file=migrations/002_data_backfill.sql --remote
npx wrangler d1 execute donetick --file=migrations/003_optional_integrations.sql --remote
npx wrangler d1 execute donetick --file=migrations/004_go_data_migrations.sql --remote
```

Optional secrets: `WEBHOOK_SIGNING_SECRET` (HMAC key for outgoing webhooks),
`INBOUND_EMAIL_SECRET` (shared secret for the email-to-task endpoint), plus the
OAuth, Stripe, RevenueCat, Google Calendar (`GOOGLE_CALENDAR_CLIENT_ID`,
`GOOGLE_CALENDAR_CLIENT_SECRET`, `GOOGLE_CALENDAR_REDIRECT_URI`), AI
(`AI_API_KEY`, `AI_API_URL`, `AI_MODEL`), APNs (`APNS_KEY_ID`,
`APNS_TEAM_ID`, `APNS_PRIVATE_KEY`, `APNS_BUNDLE_ID`, `APNS_USE_SANDBOX`),
and FCM (`FCM_SERVICE_ACCOUNT`, `FCM_PROJECT_ID`) secrets documented below.

Create the queue before deploy:

```bash
npx wrangler queues create donetick-notifications
```

## API compatibility

Response shapes follow the Go handlers: most list endpoints return `{"res": ...}`,
login returns the same `TokenResponse` fields (`access_token`, `refresh_token`,
`access_token_expiry`, `refresh_token_expiry`, `token_type`, plus legacy `token`
and `expire`), and API tokens use the `secretkey` header with the same scope names
and `dt_` prefix/hash format. JWT claims keep the Go `id` (username) claim so an
existing token issued with the same secret still verifies.

## Implemented

- Password auth: signup, login, login/legacy, refresh with rotation and reuse
  detection, logout, revoke-all, reset request, password reset.
- JWT sessions and API tokens with per-route scope checks, expiry, revocation,
  circle binding, and `last_used_at` tracking.
- MFA: TOTP setup, confirm, verify, disable, and MFA-gated login.
- Users: profile, user list, update, webhook, notification targets and prefs,
  storage usage, account deletion, subaccounts.
- Circles: members, requests, accept/decline, role changes, join/leave, remove
  member, points redemption.
- Chores: CRUD, bulk create, complete/skip/undo, approval flow, archive, priority,
  assignee, due date, subtasks, labels, history edit/delete, time tracking
  (start/pause/reset/update/delete), nudges, attachments, and full recurrence
  scheduling (daily, weekly, monthly, yearly, interval, days-of-week with
  week-of-month/quarter, day-of-month, adaptive, once/no-repeat, schedule bounds).
- Things: CRUD, state changes with history, chore triggers, completion actions,
  and the `eapi` read/state endpoints.
- Labels, filters, projects (sections and board moves), rewards and redemptions,
  sync change feed with tombstones, device tokens, calendar tokens and public
  iCalendar feed, R2 asset upload/list/delete/serve.
- MCP JSON-RPC endpoint with `initialize`, `tools/list`, `tools/call`
  (list/get/create/complete/delete chores, list/update things).

## Todoist-style features

- Task model: separate start date and deadline, task duration, inbox flag,
  manual sort order, and completion timestamp.
- Quick Add: `POST /api/v1/chores/quick_add` parses `@label`, `#project`, `p1`–`p4`,
  `today`, `tomorrow`, `next monday`, `in N days`, `at 5pm`, `YYYY-MM-DD`,
  `~30m` reminders, and recurrence (`every day`, `every 3 weeks`, `daily`,
  `weekly`, `monthly`, `yearly`) into a new chore.
- Recurring reminders: `chore_reminders` table plus
  `GET/POST /api/v1/chores/:id/reminders` and `DELETE .../:rid`. The cron turns
  due reminders into notification rows.
- Nested subtasks: `POST /api/v1/chores/:id/subtasks`,
  `PUT/DELETE /api/v1/chores/:id/subtasks/:sid` with `parentId` nesting.
- Comments and mentions: `GET/POST /api/v1/chores/:id/comments`,
  `PUT/DELETE .../:cid`; `@username` mentions create notifications.
- Completed archive and restore: `GET /api/v1/chores/completed`,
  `POST /api/v1/chores/:id/restore`.
- Views: `GET /api/v1/chores/inbox`, `/today`, `/upcoming?days=7`.
- Filter query language: `GET|POST /api/v1/chores/filter?query=today & @bills & p1 & #Work`
  (also `overdue`, `tomorrow`, `no date`, `search:word`, `|` for OR).
  Saved filters accept a `query` field and run via `GET /api/v1/filters/:id/chores`.
- Full-text search: `GET /api/v1/chores/search?q=`.
- Manual ordering: `PATCH /api/v1/chores/reorder` with `orderedIds`.
- Cursor pagination: `GET /api/v1/chores/paged?limit=50&cursor=`.
- Favorites: `GET/POST /api/v1/favorites`, `DELETE /api/v1/favorites/:type/:id`.
- Project members: `GET/POST /api/v1/projects/:id/members`,
  `DELETE .../members/:userId`.
- Project duplicate and templates: `POST /api/v1/projects/:id/duplicate`,
  `GET/POST /api/v1/projects/templates`, `POST /api/v1/projects/from-template/:tid`.
- Recurring exceptions: `GET/POST /api/v1/chores/:id/exceptions`
  (`skip` or `move` one occurrence), applied during completion.
- Bulk actions: `POST /api/v1/chores/bulk/delete`, `/bulk/update`, `/bulk/move`,
  `/bulk/label`.
- Karma and daily goal: `GET /api/v1/users/karma`, `GET/PUT /api/v1/users/goal`.
- Outgoing webhooks: signed with `WEBHOOK_SIGNING_SECRET`
  (`X-Donetick-Signature: sha256=...`), logged in `webhook_deliveries`, with
  `GET /api/v1/webhooks/deliveries`, `POST /api/v1/webhooks/replay/:id`, and
  `POST /api/v1/webhooks/test`.
- Email-to-task: `POST /api/v1/inbound/email` guarded by `X-Inbound-Secret`.
- Third-party login: `POST /api/v1/auth/:provider/callback` (Google, Apple, OAuth2).
- Payments: `GET /api/v1/payments/create-subscription`,
  `POST /api/v1/payments/cancel-subscription`, `POST /webhooks/stripe`,
  `POST /webhooks/revenuecat`.
- Realtime SSE: `GET /api/v1/realtime/sse` and `GET /api/v1/realtime/sse/ticket`.
- Bridge relay settings: `GET /api/v1/bridge/status`, `POST /api/v1/bridge/connect`,
  `POST /api/v1/bridge/disconnect`, `POST /api/v1/bridge/rotate`.
- Sync change feed: `GET /api/v1/sync/changes?since=N` returns
  `{changes:{chores,choreHistories},deletions:{chores,choreHistories},cursor,hasMore}`
  with the same 200-row paging, visibility filter, and tombstone rules as Go.
- Notification delivery to configured targets, digests, and cleanup in the cron.
- Health/resource endpoints, Swagger UI (`/swagger`), and static frontend from R2.

## Optional integrations

- Google Calendar two-way sync:
  `GET /api/v1/calendar/google/connect` (returns `authUrl` and `state`),
  `GET /api/v1/calendar/google/callback`, `GET /api/v1/calendar/google/status`,
  `POST /api/v1/calendar/google/sync`, `POST /api/v1/calendar/google/disconnect`.
  Sync pushes chores with due dates to Google Calendar and imports Google
  events as chores. The cron runs sync for all active integrations.
- AI task suggestions: `POST /api/v1/ai/suggest` with optional `prompt`,
  `mode` (`suggest` or `breakdown`), `choreId`, and `create`. Uses an
  OpenAI-compatible endpoint when `AI_API_KEY` is set, and a deterministic
  heuristic fallback otherwise.
- Location reminders: `GET/POST /api/v1/chores/:id/locations`,
  `DELETE /api/v1/chores/:id/locations/:lid`, and
  `POST /api/v1/locations/evaluate` with `latitude` and `longitude`. Clients
  evaluate their position to get matching chores and trigger types.
- Durable Object realtime: `GET /api/v1/realtime/ws` (ticket or bearer auth)
  upgrades to a WebSocket handled by one `RealtimeHub` object per circle.
  Events are published to the hub and still recorded in `realtime_events`.
- Queue delivery: the cron enqueues pending notifications to `NOTIFY_QUEUE`;
  the consumer delivers them, marks failures for retry, and retries failed
  webhooks.
- Email Workers inbound: the `email` event handler parses the raw message and
  creates an inbox chore for the matching user.
- Push delivery: FCM HTTP v1 (`FCM_SERVICE_ACCOUNT`) and direct APNs token push
  (`APNS_*`) for iOS device tokens, with the Bridge relay tried first when
  configured.

## Checks

```bash
cargo check --target wasm32-unknown-unknown
cargo test -p donetick-worker --lib
cargo build --release --target wasm32-unknown-unknown
```

The schema can be checked with `sqlite3 :memory: < schema.sql`.

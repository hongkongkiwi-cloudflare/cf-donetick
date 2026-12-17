# <img src="assets/icon.png" alt="drawing" width="45"/>Donetick Cloudflare Worker

Donetick is a shared task and chore manager. This repository contains the
Cloudflare Workers backend port in Rust. It replaces the old Go server and
runs entirely on Cloudflare: Workers for HTTP, D1 for SQLite storage, R2 for
attachments and static assets, KV for short-lived state, Durable Objects for
WebSocket fan-out, Queues for delivery retries, and cron triggers for
scheduling.

## Layout

- `crates/worker/` — the Rust Worker crate: routes, auth, recurrence engine,
  Todoist-style features, integrations, schema, and SQL migrations.
- `crates/worker/README.md` — setup, bindings, secrets, API endpoints, and
  check commands.
- `assets/` — project logos and screenshots.
- `Cargo.toml` / `Cargo.lock` — Rust workspace manifest and lockfile.

## Quick start

```bash
cd crates/worker
npx wrangler d1 create donetick
npx wrangler r2 bucket create donetick-assets
npx wrangler d1 execute donetick --file=schema.sql --remote
npx wrangler queues create donetick-notifications
npx wrangler secret put JWT_SECRET
npx wrangler deploy
```

Set the D1 database id, R2 bucket name, and KV namespace id in
`crates/worker/wrangler.toml` first. Full binding, secret, migration, and API
details are in `crates/worker/README.md`.

## Features

- Tasks and chores with full recurrence, rotation, subtasks, labels,
  priorities, time tracking, approvals, and history.
- Circles, members, rewards, points, and permissions.
- Todoist-style Quick Add parsing, filters, views, favorites, and search.
- Sync feed, MCP endpoint, webhooks, calendar feed, and offline-friendly
  change tracking.
- Google Calendar two-way sync, AI task suggestions, location reminders,
  realtime WebSocket/SSE, Email Workers inbound, and FCM/APNs/Bridge push.

## Checks

```bash
cargo check --target wasm32-unknown-unknown
cargo test -p donetick-worker --lib
```

# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Workflow: Linear Issue Tracking

When creating a plan or proposing any major addition/feature to the project, **always create a Linear issue first** using the Linear MCP tool:
- **Team:** SCR (`https://linear.app/meilisearch/team/SCR/`)
- **Project:** "Console — Yet Another Meilisearch UI" (`https://linear.app/meilisearch/project/console-yet-another-meilisearch-ui-8f6681d804f7`)

The issue should contain the plan summary, scope of changes, and affected files. Do this before starting implementation.

## Pre-Commit Checks

Before every commit, **always** run these commands in order and fix any issues:

```bash
cargo fmt
cargo check
cargo clippy
```

All three must pass with no errors before committing.

## Versioning, releases and deployment

One version, kept in sync by `scripts/prepare-release.sh` and enforced by
CI's `Version sync` job: `[workspace.package] version` in `Cargo.toml`, the
workspace crates in `Cargo.lock`, the contract versions (`info.version` in
`contracts/openapi.json` and `contracts/openapi.engine.json`,
`info(version = ...)` in `bins/scrapix-api/src/openapi.rs`), the image tags
of `deploy/kubernetes/overlays/prod`, and the newest `CHANGELOG.md` section. The SDKs in `sdks/` version and tag on their own
(`sdk-*-vX.Y.Z`, `sdk-publish.yml`).

- **Every PR**: add its entries under `## [Unreleased]` in `CHANGELOG.md`, in
  the same PR. Leave every version alone: only the release script writes
  them.
- **Release**: run the "Prepare release" workflow (bump `auto`, or
  `patch`/`minor`/`major`/`X.Y.Z`), then merge the `chore(release): vX.Y.Z`
  PR it opens. The merge tags `vX.Y.Z`, pushes the role images
  `ghcr.io/qdequele/<scrapix-api|scrapix-frontier-service|scrapix-worker-crawler|scrapix-worker-content>:vX.Y.Z`
  (linux/amd64), publishes the GitHub release from the CHANGELOG and sends
  `scrapix-released` to the Lab. Tags come only from that merge: never push
  or move one by hand.
  With `ship` ticked the run also waits for the PR's CI, merges it and
  releases, with no human step: the Lab's Admin > Deploys **Release** button
  starts it that way. Repository setup: Settings > Actions > General > "Allow
  GitHub Actions to create and approve pull requests", and the
  `RELEASE_PR_TOKEN` secret (fine-grained token or GitHub App token, Contents
  and Pull requests read and write on this repo) so the release PR gets its own
  `pull_request` CI run. Without the secret the PR is opened with
  `GITHUB_TOKEN`: GitHub records an empty CI run on it that ends red (ignore
  it) and the workflow dispatches CI on the branch, the run that counts.
- **Contract change** (`contracts/openapi.json`, which the Lab vendors and
  builds its MCP tools from): merge and release it here, then the Lab's
  Contracts sync PR re-vendors it (or re-vendor in the Lab in the same
  cross-repo task, same branch name, linked PRs). The Lab ships code that
  uses it after. Lab-owned contracts (`contracts/vendor/lab/`) go the other
  way: the Lab changes them first, backward compatible, then
  `contracts/check-drift.sh --fix` here.
- **Deploy**: production (the Lab's hosted Scrapix on hackersearch) is not
  the release. qdq-server's `qdq-autodeploy` builds every `main` commit whose
  `Format`, `Clippy` and `Tests` checks are green (`20-build-engine.sh`), so
  merging to `main` deploys. Renaming one of those jobs stalls the
  autodeploy until `ENGINE_REQUIRED_CHECKS` in qdq-server follows. In a tick
  the Lab deploys before the engine, so Rails migrations land first. The
  engine `pg_dump`s `scrapix_engine`, then applies
  `bins/scrapix-api/migrations/postgres` at startup, forward-only; a failed
  verify restores the binary, and the dump when migrations changed.
- **Before merging a change that needs config**: a new env var or secret
  goes on the box first: `/etc/scrapix/scrapix-engine.env` (engine only) or
  `/etc/scrapix/scrapix.env` (shared with Rails), via qdq-server `scrapix/`. Moving a route between the engine and Rails means
  changing the console's `SAAS_PREFIXES` and Caddy's `@saas` list
  (qdq-server `scrapix/scrapix-console.service`,
  `scrapix/scrapix-caddy-site.template`) and the Lab's copies in the same
  rollout. Keep migrations additive: a failed deploy restores the dump and
  loses the writes made meanwhile.
- **PR description**: a "Deploy notes" section listing env and config
  changes, migrations and the rollout order, or "none".

## Project Overview

Scrapix is a high-performance, distributed web crawler and search indexer built in Rust. It's designed for internet-scale crawling with three main use cases: global internet indexing, targeted site crawling, and real-time information retrieval.

This repo is the **engine only**. The hosted platform — the Rails control
plane and the Next.js console, a.k.a. the Meilisearch Lab — lives in
[`meilisearch/lab`](https://github.com/meilisearch/lab).

## Build Commands

```bash
# Build all crates
cargo build

# Build for production (with LTO, single codegen unit)
cargo build --release

# Build specific binary
cargo build --bin scrapix-api
cargo build --bin scrapix-worker-crawler
cargo build --bin scrapix-worker-content
cargo build --bin scrapix-frontier-service
cargo build --bin scrapix-cli

# Check without building
cargo check

# Format code
cargo fmt

# Lint
cargo clippy
```

## Testing

```bash
# Run all tests
cargo test

# Run tests for a specific crate
cargo test -p scrapix-core
cargo test -p scrapix-parser
cargo test -p scrapix-frontier

# Run a specific integration test
cargo test --test parser_extractor
cargo test --test frontier
cargo test --test crawl_pipeline
cargo test --test incremental_crawling
cargo test --test link_graph
cargo test --test dns_cache

# Run benchmarks
cargo bench -p scrapix-benchmarks
cargo bench --bench integrated_benchmarks
cargo bench --bench wikipedia_e2e
```

## Running Locally (Recommended)

**Prerequisites:** `just`, `overmind`, `tmux`, `cargo-watch` (all via Homebrew)

```bash
# Start everything — infrastructure + engine + workers (standalone mode)
just dev

# Or step by step:
just infra        # Start Docker infra (Redpanda, Meilisearch, DragonflyDB, ClickHouse)
just services     # Start the engine + workers via overmind

# Manage individual services
just logs api     # Attach to API service logs (overmind connect)
just restart api  # Restart just the API service
just stop         # Stop everything (services + infra)
```

**How it works:**
- Infrastructure runs in Docker (via `docker-compose.dev.yml` overlay which disables app services)
- Rust services run natively with `cargo-watch` — shared `target/` dir means one incremental build (~3-5s)
- All managed by overmind (tmux-based process manager)
- Environment loaded from `.env` via `set dotenv-load` in the justfile
- `just dev` runs the engine **standalone** (`.env.example`: `SCRAPIX_MODE=standalone`,
  `SCRAPIX_ADMIN_KEY=dev-admin-key-change-me`, job history in SQLite under
  `./data/`). Send the key as `Authorization: Bearer <key>`.
- To run **hosted** against a local Lab, start the Lab from a
  `meilisearch/lab` checkout (Rails on :8081, Postgres on :5433 with a
  `scrapix_engine` database) and use the commented "Hosted against a local
  Lab" block in `.env.example` (`SCRAPIX_MODE=hosted`, `LAB_URL`,
  `LAB_SERVICE_TOKEN` (pick it first), `LAB_INSTANCE_ID`, `LAB_INSTANCE_SECRET`
  (minted on the Lab with `bin/rails lab:hosted_engine:create PRODUCT=scrapix
  REGION=dev URL=http://localhost:8080 CREDENTIAL=<LAB_SERVICE_TOKEN>`),
  `DATABASE_URL=…/scrapix_engine`).

**Individual service commands** (when you only need one):
```bash
just api       # cargo watch for scrapix-api only
just frontier  # cargo watch for frontier only
just crawler   # cargo watch for crawler only
just content   # cargo watch for content only
```

Start a crawl:
```bash
scrapix crawl examples/simple-crawl.json
```

## Docker Compose

Docker Compose is available for full-stack containerized development, but `just dev` (native services) is faster for iteration.

```bash
# Engine stack in containers with file watching (standalone mode)
docker compose watch

# Infrastructure only (for use with `just services`)
docker compose -f docker-compose.yml -f docker-compose.dev.yml up -d

# Stop (preserves build caches in named volumes)
docker compose down

# Stop and remove all volumes (full reset)
docker compose down -v
```

## Diagnostic CLI Commands

Use these commands to quickly analyze system state during debugging (requires API server running):

```bash
# System-wide stats (jobs, domains tracked, success rate)
scrapix stats
scrapix stats --json

# Recent errors with status codes and domain breakdown
scrapix errors --last 20
scrapix errors --job <job_id>
scrapix errors --json

# Per-domain statistics (requests, success rate, avg latency)
scrapix domains --top 20
scrapix domains --filter wikipedia
scrapix domains --json

# Check API health
scrapix health
```

**API endpoints (for programmatic access):**
- `GET /stats` - System stats (job counts, domain counters, error counts)
- `GET /errors?last=20&job_id=X` - Recent errors with distributions
- `GET /domains?top=20&filter=X` - Per-domain request stats

**Notes:**
- All diagnostic data is from in-memory tracking (recent only, since API startup)
- Error ring buffer holds last 1000 errors
- Domain counters are aggregated from crawl events
- `/stats`, `/errors`, `/domains` require auth in **both** modes and are scoped
  per account (`bins/scrapix-api/src/diagnostics.rs`): an account sees its own
  jobs, errors and domains; the standalone admin key sees everything. Only
  `/health`, `/health/services` and `/metrics` are public. `/health/services`
  also reports `browser_available` (the API's browser: `render_js`,
  screenshots, actions) and `crawl_browser_available` (`CRAWL_BROWSER_AVAILABLE`;
  `null` = unknown).

## Analytics API (Tinybird-style)

When ClickHouse is configured (`CLICKHOUSE_URL` environment variable):
1. The **Rust engine persists crawl events to ClickHouse** - PageCrawled and PageFailed events are batched (100 events) and flushed every 5 seconds
2. The **Rust engine serves the analytics API** at `/analytics/v0/pipes/` (port 8080), **scoped per account**: API-key, OAuth and session callers see only their own account (every query filters on `account_id`, and an `account_id` parameter naming another account is a 404). In standalone the admin key sees every account and `account_id` is an optional filter; the four account-level pipes (`account_usage`, `account_daily_usage`, `account_daily_usage_by_operation`, `api_key_usage`) then need `account_id`. The code is `bins/scrapix-api/src/analytics_pipes.rs`; the Lab's Rails copy (meilisearch/lab `saas/app/controllers/analytics_controller.rb`) stays until the cleanup release, and the Lab repo's `contracts/analytics_parity.py` diffs the two.

This provides long-term analytics storage beyond the in-memory diagnostics.

### CLI Commands

```bash
# List available analytics pipes
scrapix analytics pipes

# Key performance indicators
scrapix analytics kpis --hours 24

# Top domains by request count
scrapix analytics top-domains --hours 24 --limit 10

# Stats for a specific domain
scrapix analytics domain example.com --hours 24

# Hourly crawl statistics
scrapix analytics hourly --hours 24

# Error breakdown by status code
scrapix analytics errors --hours 24

# Job statistics
scrapix analytics job abc123

# JSON output
scrapix analytics kpis --json
```

### REST API

**List available pipes:**
```bash
curl http://localhost:8080/analytics/v0/pipes
```

**Available pipes:**
```bash
# Top domains by request count
curl "http://localhost:8080/analytics/v0/pipes/top_domains.json?hours=24&limit=10"

# Stats for a specific domain
curl "http://localhost:8080/analytics/v0/pipes/domain_stats.json?domain=example.com&hours=24"

# Hourly crawl statistics
curl "http://localhost:8080/analytics/v0/pipes/hourly_stats.json?hours=24"

# Error breakdown by status code
curl "http://localhost:8080/analytics/v0/pipes/error_distribution.json?hours=24"

# Job statistics
curl "http://localhost:8080/analytics/v0/pipes/job_stats.json?job_id=abc123"

# Key performance indicators
curl "http://localhost:8080/analytics/v0/pipes/kpis.json?hours=24"
```

**Response format (Tinybird-compatible):**
```json
{
  "meta": [{"name": "domain", "type": "String"}, ...],
  "data": [...],
  "rows": 10,
  "statistics": {"elapsed": 0.015, "rows_read": 10, "bytes_read": 0}
}
```

## Architecture

### Engine and Lab (SCR-85 split, Lab split)

The hosted platform is split into two services that **share no database**,
in two repos. The **Lab** (Rails control plane + console) lives in
[`meilisearch/lab`](https://github.com/meilisearch/lab): auth + sessions,
social login, account/team/invites, API keys, billing + Stripe, saved crawl
configs + engines CRUD, the OAuth 2.1 provider, the MCP server at `/mcp`,
and the `/internal/*` API the engine calls. This repo is the **engine**, and
it talks to the Lab only through `LAB_URL`: the Lab's `/internal/*` API
(contract vendored at `contracts/vendor/lab/lab-internal.openapi.json`,
drift-checked by `contracts/check-drift.sh` / `just check-contracts`) and the
signed events webhook. It never touches the Lab's Postgres (enforced by
`bins/scrapix-api/tests/lab_boundary.rs`, which fails the build on any SQL
that names a Lab-owned table, reads included).

- **Rust crawl engine (`bins/scrapix-api`, port 8080)** — /scrape, /map,
  /search, /crawl*, jobs, WebSockets, diagnostics, and the analytics pipes
  (`/analytics/v0/pipes/*`, scoped per tenant). It keeps its own store
  (`DATABASE_URL`: jobs, job results, the lab-events outbox; SQLite by default
  or its own Postgres, migrated by the engine itself in **both** modes) and,
  when hosted, resolves everything it needs from the Lab through `LabClient`
  (`{LAB_URL}/internal/*`, `X-Lab-Instance-Id: LAB_INSTANCE_ID` + Bearer
  `LAB_INSTANCE_SECRET`): credentials are sent to
  `POST /internal/auth/introspect` (cached for the Lab's `cache_ttl`, default
  30 s, one Lab call per key however many requests wait for it, and a key in
  use is refreshed in the background from 80% of its `cache_ttl`, never
  served past it because of a refresh; stale up to 5 min if the Lab is down, except answers with
  `cache_ttl` 0 (expired or expiring), which are never served stale; an unknown credential while the
  Lab is down is a 503 with `Retry-After: 5`; so a revoked key keeps working
  on the engine for up to `cache_ttl`, documented in
  `docs/configuration/environment-variables.mdx`), the Meilisearch target comes
  from `GET /internal/projects/{id}/meilisearch` (the project's one
  Meilisearch; a project without one cannot crawl, a `meilisearch.url` naming
  another instance is 400 `validation_error`; `MEILISEARCH_URL` is ignored in
  hosted mode, never a fallback), the project's AI gateway target from
  `GET /internal/projects/{id}/ai[?rejected_key_id=]` (a Lumen `base_url`,
  a `lab-scrapix` key, the default and vision models; 404 = no AI for
  the project; cached for the answer's `cache_ttl`; **every hosted LLM call**
  goes through it, so hosted needs no `AI_PROVIDER` or provider key, and a key
  Lumen refuses (`LM-4004`) is re-resolved once with `rejected_key_id` and the
  call retried once), and the balance (`balance_micro_usd`, `can_spend`) and
  plan `limits` (`concurrent_jobs`, `rate_limit_rpm`, `max_depth`,
  `js_rendering`) from introspect / `GET /internal/projects/{id}`. The engine
  enforces concurrent jobs,
  `max_depth` (a hosted crawl without one gets the plan's) and JS rendering
  (crawl, scrape, batch, extract, `/map` with `render_js`), not
  `rate_limit_rpm`; it refuses billable work when the project cannot spend
  (`can_spend` false: 402 `insufficient_credits`; inactive or unknown: 404;
  503 past the stale window). It reports raw units (incl. `feature_pages`,
  the per-feature surcharge), never a price; `provider_cost_micro_usd` is 0
  (the engine knows token counts, not provider prices). It issues no
  credentials and reads no Lab table. At startup it calls
  `GET {LAB_URL}/internal/instances/me` and refuses to start on a 401
  (re-issue the credentials), a 404 (wrong `LAB_URL` or a pre-v2 Lab) or an
  instance that is not a hosted `scrapix` engine; the metric
  `scrapix_lab_requests_total{endpoint,outcome}` counts these calls. It also
  **reports lab events**: usage (`usage.recorded`) and job lifecycle (`job.completed` /
  `job.failed`) go to an engine-owned `lab_events` outbox and are delivered
  in batches of up to 500, signed (`X-Lab-Instance-Id`, `X-Lab-Timestamp`,
  `X-Lab-Signature: sha256=<hmac("<ts>.<body>", LAB_INSTANCE_SECRET)>`), to
  the Lab's `POST /internal/events`; an event never acknowledged for 24 h is
  dropped with an error log (contract: vendored at
  `contracts/vendor/lab/lab-events.schema.json` (Lab-owned), docs
  `docs/api-reference/lab-events.mdx`).
  The Lab owns everything that follows from them: credit debits, auto top-up,
  low-balance and job emails, the saved-config cron (which calls the engine
  with `LAB_SERVICE_TOKEN`, inbound only), and OAuth token cleanup. The hosted
  engine refuses to start without `LAB_URL`, `LAB_INSTANCE_ID`,
  `LAB_INSTANCE_SECRET` and `LAB_SERVICE_TOKEN` (`LAB_EVENTS_SECRET` is
  ignored, with a warning), and uses its own `DATABASE_URL` (SQLite if unset; use
  its own Postgres in production); the engine never reads
  `STRIPE_SECRET_KEY` or `JWT_SECRET`.

The engine owns `contracts/openapi.json` (the frozen full-platform spec the
Lab implements) and `contracts/openapi.engine.json` (the engine-only spec);
the Lab vendors a byte copy of `openapi.json` and drift-checks it, so change
it only intentionally (see `contracts/README.md`). The engine vendors two
Lab-owned files under `contracts/vendor/lab/` (`lab-internal.openapi.json`,
`lab-events.schema.json`).

#### The hosted tenant is the Lab project (SCR-97)

Hosted, every owned thing (jobs, job results, lab events, diagnostics,
analytics scoping, the concurrent-job limit, the OCR daily budget, the
Meilisearch target, the AI key) belongs to a Lab **project**, not a team.
`AuthenticatedAccount.project_id` / `AccountContext.project_id` /
`JobState.project_id` carry it; `AuthenticatedAccount.account_id` is the
team, informational only. API keys and OAuth tokens carry their project; a
console session names it with `X-Project-Id` (forwarded to introspection as
the `project_id` hint, with `X-Account-Id` as `account_id`, and part of the
cache key), and a session without one is 400 `project_required`. On
`/ws`, `/ws/job/{id}` and `/job/{id}/events` a session cookie may name them
as `?project_id=` / `?account_id=` instead, from an origin of the CORS allow
list only (`bins/scrapix-api/src/auth/origin.rs`, else 403). Lab service
calls send `X-Scrapix-Project-Id`. The store columns are
`jobs.project_id` and `lab_events.project_id`; events name `project_id`.
Pipeline messages, `CrawlEvent`s, documents and ClickHouse rows keep the
field name `account_id`, which now holds the project id (hosted). Standalone
is unchanged (no tenant).

#### Standalone vs hosted

The engine has the same store in both modes: a job-history store it migrates
itself (SQLite by default, or a dedicated Postgres), and it refuses to start
against a database that holds the Rails schema. `bins/scrapix-api` runs
**standalone** (`SCRAPIX_MODE=standalone`, the default) with no Rails control
plane at all: one operator key (`SCRAPIX_ADMIN_KEY`) instead of
accounts/sessions/API keys, and it refuses `LAB_INSTANCE_ID` /
`LAB_INSTANCE_SECRET` (a standalone engine has no Lab). `SCRAPIX_MODE=hosted`
adds the Lab: it requires `LAB_URL`, `LAB_INSTANCE_ID`, `LAB_INSTANCE_SECRET`
and `LAB_SERVICE_TOKEN` (plus the engine's own `DATABASE_URL` in production),
fails closed if one of them is missing, and ignores `JWT_SECRET`
(the Lab verifies sessions). Docs for self-hosters live in `docs/` (this is the
product repo's docs site); platform-only docs (accounts, billing, API key
CRUD, OAuth) live in the `meilisearch/lab` repo. See
`docs/deployment/self-hosting.mdx`.

### Workspace Structure

The project is organized as a Cargo workspace with two main directories:

**Library Crates (`crates/`):**
- `scrapix-core` - Shared types, traits, configuration schemas, error types
- `scrapix-frontier` - URL frontier store (exact dedup, priorities; Redis or in memory), politeness, SimHash/MinHash near-duplicate detection (used by the content worker)
- `scrapix-crawler` - HTTP fetching (reqwest), JS rendering (chromiumoxide), robots.txt, DNS caching, proxy rotation
- `scrapix-parser` - HTML parsing (scraper), content extraction, markdown conversion, language detection
- `scrapix-extractor` - Feature extraction: metadata, JSON-LD/microdata schemas, custom CSS selectors, block splitting
- `scrapix-ai` - AI enrichment via OpenAI: extraction, summarization, embeddings
- `scrapix-lab` - The engine's client for the Lab's internal API (`LabClient`) and the per-key Lumen AI services (`HostedAiClients`, one-retry on a refused key), shared by `scrapix-api` and `scrapix-worker-content`
- `scrapix-storage` - Storage backends: Meilisearch, RocksDB, Redis/DragonflyDB, S3/MinIO, ClickHouse
- `scrapix-queue` - Kafka/Redpanda message queue producer and consumer
- `scrapix-telemetry` - Prometheus metrics, distributed tracing, structured logging

**Binary Crates (`bins/`):**
- `scrapix-api` - REST API server (axum) with WebSocket support
- `scrapix-worker-crawler` - Crawler worker that fetches URLs from the frontier
- `scrapix-worker-content` - Content processor that parses HTML and indexes to Meilisearch
- `scrapix-frontier-service` - Frontier service managing URL queue and deduplication
- `scrapix-cli` - CLI tool for starting crawls and checking status

### Data Flow

1. API receives crawl request → publishes to Redpanda
2. Frontier Service deduplicates URLs → assigns priorities → partitions by domain
3. Crawler Workers consume URLs → fetch pages → extract links → publish raw HTML
4. Content Workers consume HTML → parse → extract features → index to Meilisearch

### Key Technologies

- **Message Queue:** Redpanda (Kafka-compatible, via rdkafka crate)
- **Search:** Meilisearch (primary store for documents, metadata, vectors)
- **Cache:** DragonflyDB/Redis (frontier store, politeness, incremental-crawl headers)
- **Job store:** SQLite (default) or Postgres, owned and migrated by the engine

### Near-Duplicate Detection

Optional (`ENABLE_DEDUP`, off by default), in the content worker, after the fetch,
scoped per job and index:
- **SimHash** (default): 64-bit fingerprints (Hamming distance threshold 3; indexed up to 7)
- **MinHash** (`DEDUP_USE_SIMHASH=false`): 128 hash functions, Jaccard similarity threshold 0.85

## Crawl Pipeline Behavior

### Job lifecycle: completion, cancel, pause/resume

A job completes from **exact accounting** of the work derived from it (dispatched
URLs, crawled/failed pages, indexed documents) — not an idle timer. Once every
dispatched URL is accounted for, the job waits `JOB_COMPLETION_GRACE_MS`
(default `3000`, `bins/scrapix-api/src/lib.rs`) for straggler events before
finalizing, to absorb ordinary event-arrival jitter. A job with **zero crawled
pages** is marked `Failed` rather than `Completed`. A job that stops making
progress for `JOB_STALL_TIMEOUT_SECS` (default `1800`) is finalized as
`FailStalled`; **stalled jobs are billed** for the pages they did crawl.
Hosted, a running crawl reports its pages every 60 s and the rest at its end
(`bins/scrapix-api/src/crawl_spend.rs`: the reports are kept in
`jobs.accounting`, key `usage`, persisted before they are recorded in the
outbox), and its project is checked again every 30 s: `can_spend: false`
fails the project's running crawls (reason `insufficient_balance`,
`project_budget_exhausted` or `project_inactive`), billed for their pages. A
used-up balance only counts once it was refused at every check for 90 s
(`BALANCE_GRACE`), the time of an auto top-up; a budget counts at once, an
unknown or inactive project the second time in a row. A Lab that does not
answer stops nothing.
`Replace`-strategy stale-document cleanup only runs after true completion, and
never deletes a document whose page returned `304` in this job. It is scoped
to the crawl (`crates/scrapix-core/src/crawl_scope.rs`): it deletes
`_crawl_scope = <id of the start URLs> AND _crawl_job_id != <job>`, plus
documents without `_crawl_scope` (pre-scope) whose `url` lies under a start
URL, so crawls sharing an index never delete each other's documents. It
deletes only what the run is sure of (`JobAccounting::stale_pages`,
`StalePages`): pages that failed for another reason than 404/410 keep their
documents and those below their URL. Only 404/410 pages are removed when a
page failed for a reason that may pass (429, 5xx, timeout, network, bot
protection: it may be the only one that links to others), when a sitemap was
not read whole (`SitemapPublished.incomplete`), when more than 1 page in 10 is
refused at every crawl (401, 403, too large), or when the new documents cannot
be verified in Meilisearch (failed tasks, too few documents). Nothing is
deleted when another crawl of the same scope into the same index overlapped
the job (`JobAccounting.overlapped`, set on both by
`mark_overlapping_runs`; one that starts during the cleanup stops it): the job
completes at once, without waiting for the index or a cleanup slot. A paused
run counts as overlapping, and the warning names it. The cleanup also stops as
soon as its job is cancelled, paused or otherwise over (`cleanup_stop`, asked
before each of its requests), so a run started right after is safe. A job that
kept documents completes with a warning. Each other Replace job is finalized in its own
task (at most 64 at once, 2 per project, one per Meilisearch URL and index,
15 min deadline), so it never holds the completion loop; shutdown stops them
and the restarted engine finalizes those jobs again.

- `DELETE /job/{id}` cancels a pending, running or paused job: it stops the
  frontier and every worker for that job and bills the pages crawled so far.
  Only a non-terminal job can be cancelled — cancelling a `completed`,
  `failed` or `cancelled` job returns `409`.
- `DELETE /job/{id}?purge=true` **deletes** a finished job the caller owns
  (memory + job store, `job_results` cascade; documents stay in Meilisearch):
  `204`; a non-terminal job is `409` (cancel first), and so is a job whose
  terminal write / Lab events are still owed (`Retry-After: 5`).
- `GET /jobs` takes `limit` (default 50, max 200), `offset` and `status`;
  list items omit `config` (it is on `GET /job/{id}/status`).
- Requests the engine cannot run are refused up front: invalid start URLs /
  batch URLs / `index_uid` (`^[a-zA-Z0-9_-]{1,511}$`) → 400
  `validation_error`; AI (`/scrape` `ai`, `/parse`, batch, crawl
  `features.ai_*`) without an AI provider → 503 `service_unavailable`;
  `crawler_type: browser` with `crawl_browser_available == false` → 503
  `render_js_unavailable`. Hosted AI work (a team without AI → 503
  `service_unavailable`, `AI is not available for this account`) is not
  charged by Scrapix: the team's Lumen bills the tokens. `/extract` and
  `/scrape` `ai` take an optional `model` (hosted: the Lab's default model
  when absent).
- Error code → status (`ApiError::into_response`): `quota_exceeded` 429,
  `fetch_error` 502, `render_js_unavailable` 503, `forbidden` 403, `timeout`
  504, `analytics_unavailable` 404 (`/analytics/v0/*` without ClickHouse),
  `job_failed` 422 (`POST /crawl/sync` of a crawl that failed or was cancelled).
- `POST /job/{id}/pause` / `POST /job/{id}/resume` — the frontier stops
  dispatching a paused job's URLs (in-flight pages finish, and links they
  discover keep being **admitted** into the queue, just not dispatched); a
  paused job is never auto-completed or stall-failed. Only `Running → Paused`
  and `Paused → Running` are valid; any other starting status returns `409`.
  Resuming restarts the job's stall clock from zero.
- Exactly one completion email is sent per job.
- The crawl-creation response and `GET /job/{id}/status` both carry a
  `warnings` array: non-fatal notices about config fields the engine accepted
  but could not fully honor (see "Per-job config fields" below) plus
  worker-raised warnings during the run. They are stored with the job
  (`jobs.warnings`).
- A crawl has at most 10,000 `start_urls`; its creation runs in a task of its
  own, so a client that disconnects does not leave seeds unpublished.

### Job accounting schema

The engine migrates its own schema in both modes (`bins/scrapix-api/migrations`),
so the `jobs.accounting` column is always present: the degraded,
in-memory-only accounting mode is unreachable (the engine migrates its own
schema) and is removed in the cleanup release.

### Durability, controls and rollout caveats

- **Upgrade with no job running** (drain or cancel first): a job spanning
  the upgrade loses the old in-memory frontier queue and has no restored
  accounting, so it ends `FailStalled` (billed). Checklist:
  `docs/operations/crawl-engine-rollout.mdx`.
- `INSTANCE_ID` (frontier) / `WORKER_ID` (crawler, content) must be **stable
  per instance**: they name the job-control consumer group; a random id
  (default, warned at startup) misses controls sent while down and leaks a
  group per restart.
- On one box, give each service a distinct `WAKE_PORT` (default `8081`
  collides with the Lab's Rails app; a failed bind only warns and metrics go
  missing), e.g. frontier 9101, crawler 9102, content 9103.
- The `REDIS_URL` Redis needs persistence (AOF or RDB) for frontier
  durability.
- Graceful frontier shutdown requeues popped-but-unsent URLs
  (`DISPATCH_SHUTDOWN_GRACE_MS`, 10 s); store calls are bounded at 5 s. A
  **crash** between pop and send still loses that batch.
- Accounting seen-sets are not persisted: a duplicate outcome whose original
  landed before an API restart can be double-counted (rare).
- The API publishes `JobControl`s in request order (one queue, one task);
  a Running job silent and unbalanced for `RESUME_HEAL_AFTER_SECS` (60) gets
  `Resume` re-published (no-op at the frontier for running jobs). A Cancel or
  Finish that could not be sent is retried every 10 s, and those of crawls
  ended in the last 24 h are sent again at API startup.
- The API is a **single instance**: a second one on the same store takes part
  of the events and fails the batch and extract jobs the first is running.
- Stored/returned job configs mask proxy credentials and custom header
  values (as well as the Meilisearch key and webhook secrets); the crawler
  uses the in-memory values.

### Politeness

Defaults: `CONCURRENT_PER_DOMAIN=8`, `DOMAIN_DELAY_MS=250`,
`MIN_DOMAIN_DELAY_MS=25` (`bins/scrapix-frontier-service/src/lib.rs`). The
per-domain delay is adaptive (`adapt_on_success` in
`crates/scrapix-frontier/src/politeness.rs`, mirrored in the Redis Lua
script): it starts at `DOMAIN_DELAY_MS` and, on each success, moves halfway
toward the crawler-reported `FetchFeedback.fetch_ms / CONCURRENT_PER_DOMAIN`
(dropping at most ×0.9 per success), clamped to
`[min(MIN_DOMAIN_DELAY_MS, DOMAIN_DELAY_MS), 30s]`; 429s and error streaks
raise it ×1.5 (a job can only raise the delay, never lower it). A domain
paced by its adaptive delay gets `1 / delay` whatever the dispatch period:
the stores keep a virtual last-request time per domain (a grant needs
`now >= last + delay` and sets `last = max(last + delay, now - credit, pause
end)`), so a pass that comes late grants the URLs it is owed in one call. The
credit is `DOMAIN_SPACING_CREDIT_MS` (default `100`, `0` = strict spacing
everywhere): at most `1 + credit / delay` requests at once (5 at the 25 ms
floor), within the free in-flight slots. Only the adaptive delay is
credited. When a job's `per_domain_delay_ms` or `requests_per_second`, a
robots `Crawl-delay` or `default_crawl_delay_ms` sets the delay, and for any
delay of 1 s or more, spacing is strict: two requests are never closer than
the delay. An explicit delay below the adaptive one is still a floor on the
gap. A pause banks no credit, and a 429 or an error drops it. The frontier holds a per-domain
slot from dispatch until the crawler's `FetchFeedback` — topic
`scrapix.fetch.feedback` — reports the fetch back (not at dispatch time); a
slot without feedback expires after `2 × REQUEST_TIMEOUT` (default `30`s), so
a lagging `scrapix.urls.processing` consumer effectively widens that safety
window. The effective per-domain delay is
`max(adaptive delay, job.rate_limit.per_domain_delay_ms (default 0), robots
Crawl-delay if respected, 1000 / requests_per_second)`. The dispatcher runs
up to 32 jobs concurrently per pass (never the same job twice), asks the
politeness store once per domain per pass (one atomic call grants up to one
slot per queued URL of that domain, up to 32 domains at once) and sends a
batch's granted URLs to the bus concurrently (a send waits for its delivery
report: `KAFKA_LINGER_MS`, default `0`, plus the broker ack). Paused jobs and jobs
leased by another instance are polled every 200 ms, idle running jobs every
100 ms. `rate_limit.default_crawl_delay_ms`
(config default `0`) is a fallback `Crawl-delay` used only when robots.txt was
fetched and set no `Crawl-delay` of its own, and the job set no explicit delay
or rate — it never lowers an explicit value. With `REDIS_URL` set on the
frontier, politeness state (and the frontier's admission/dedup state, via
`FrontierStore`) is shared across every frontier instance, so more than one
frontier instance can run at once (each holds a per-job dispatch lease).

Jobs on one site share its pace: a pass starts the jobs in a random order, so
each gets a share of the slots. What a job receives through its own `proxy`
(`FetchFeedback.proxied`: 429, 5xx, `Retry-After`) backs off that job alone, on
top of the domain's pace, and a proxied or browser-rendered success
(`rendered`) never lengthens the shared delay
(`crates/scrapix-frontier/src/politeness.rs`, mirrored in the Lua scripts).

### Sitemap discovery

A site's discovery is a task of the crawler that fetched its first page, started
once that page's event is sent (`bins/scrapix-worker-crawler/src/sitemaps.rs`),
and always ends with one `SitemapPublished`. It ends with what it has
(`incomplete`) after 4 minutes, 2,000 files or 200 MB, after 15 minutes waiting
for its turn, or 15 s after the worker is asked to stop; and with its job. One
project (else one job) runs 8 of the worker's 32 discoveries and reads 4 of its
16 files at once, which bounds memory and keeps a project from holding back
the others. Nothing is durable: a crawler that is killed loses its running
discoveries, and those jobs end `FailStalled` unless the page is redelivered.

### `/metrics`

The engine (`scrapix-api`) exposes unauthenticated Prometheus text-format
metrics at `GET /metrics` on its normal HTTP port (8080). Every worker
(`scrapix-worker-crawler`, `scrapix-worker-content`,
`scrapix-frontier-service`) exposes the same `/metrics` and a `GET /health`
on its `WAKE_PORT` (default `8081`), a bare-TCP listener. Metric names are a contract with
`qdq-server/monitoring` (see `crates/scrapix-core/src/metrics.rs`): don't
rename without updating the scrape config there. Current metrics:
`scrapix_crawler_fetches_total{outcome}`,
`scrapix_crawler_fetch_duration_seconds`, `scrapix_crawler_bytes_total`,
`scrapix_frontier_admissions_total{result}` (`Admission::label`, plus
`recrawl_skipped` and `error`), `scrapix_frontier_queued{job}`,
`scrapix_frontier_dispatched_total`, `scrapix_content_documents_total{outcome}`,
`scrapix_content_flush_duration_seconds`, `scrapix_api_jobs{status}`,
`scrapix_consumer_uncommitted{topic}`, `scrapix_lab_events_pending`,
`scrapix_lab_events_delivered_total{outcome}` (`accepted`|`rejected`|`failed`|`dropped`),
`scrapix_lab_requests_total{endpoint,outcome}` (the engine's calls to the Lab's
`/internal/*` API; endpoint `instances_me`|`introspect`|`project`|`meilisearch`|`ai`.
`project` replaced `account` with the Lab's projects, and the boot check was
`endpoint="ping"` before contract v2: dashboards filtering on those go empty).

### Webhooks (SCR-72)

Body: `{"event": "<snake_case>", "job_id", "timestamp", "data": <event JSON>}`,
headers `X-Scrapix-Event` (same event name) and `X-Scrapix-Delivery` (one UUID
per delivery, stable across its retries — dedupe on this, order by
`timestamp`, since concurrent delivery means events can arrive out of order).
Auth: `Bearer { token }`, `Headers { headers }` (validated against
`Content-Type`/`Host`/`X-Scrapix-*` collisions), or
`Hmac { secret, algorithm: "sha256", header }` sending
`header: sha256=<hex hmac-sha256 of the body>`. `timeout_ms` is clamped to
1000–30000ms. A job of any kind has at most 50 webhooks (400
`validation_error`). Up to 3 attempts total (1s then 5s backoff); a 4xx response is
terminal, a network error or 5xx retries. `crawl_failed` is also how
cancellation is reported (`data.error == "cancelled"`); `batch_sent` is
accepted in a hook's `events` list but never fires — there is no "batch
flushed to the store" `CrawlEvent` today. **Known limitation:** webhook
configs live in the API process's memory only (never persisted), so a job
that spans an API restart stops delivering webhooks after the restart.

### Per-job config fields now honored

Per job: `headers`, `user_agents` (rotation), `proxy` (urls/rotation/tiered,
`http`/`https` only — `socks5`/`socks5h` are rejected at job creation),
`crawler_type: browser` (JS rendering), `rate_limit.*`, `concurrency.max_concurrent_requests`,
`sitemap.enabled` (**default: `true`**, was `false`) / `sitemap.urls`,
`url_patterns.index_only`, every feature's `include_pages`/`exclude_pages`,
`schema.only_types`/`convert_dates`, `meilisearch.primary_key`/`batch_size`/
`settings`/`keep_settings`, `webhooks`, `features.pdf.*` (incl. `max_pages`,
`extract_links`), `features.documents`, `features.ocr`. A browser job (`crawler_type:
"browser"`) that also sets `proxy` fails closed — its warning says the shared
browser only has one worker-level proxy, so browser-rendered pages of that
job fail rather than silently connect unproxied.

Fields accepted but **worker-level only** (ignored per job, warned about when
set to a non-default value): `concurrency.browser_pool_size`,
`concurrency.dns_concurrency`.

### Documents & OCR (SCR-81, SCR-86)

Binary documents go through one format dispatch in `scrapix-parser`
(`document.rs`): Content-Type first, magic bytes as fallback (never the URL
extension). PDFs → `pdf-inspector` (classification + per-page OCR
recommendation + layout-aware Markdown with tables); Word/PowerPoint/Excel/
OpenDocument/RTF/EPUB/CSV → `anydoc`. Both pinned exactly (fast-moving).
The crawl path (fetcher base64 transport, gated by `features.pdf` /
`features.documents`, predicate `scrapix_core::content_types::is_binary_document`
on both sides of Kafka), `POST /scrape` of a document URL and
`POST /parse` (multipart upload, `bins/scrapix-api/src/documents.rs`) all
share it. Scanned pages are flagged (`metadata.needs_ocr`), never silently
blank. OCR (`scrapix-ocr`) is opt-in (`off`/`auto`/`force`): PDFium
rasterization (runtime-loaded, `PDFIUM_LIB_PATH`), vision-LLM (via
`scrapix-ai`, usage tracked as feature `ocr`) or Tesseract backend, page cap,
per-account daily budget, page-image-hash cache (hits not billed). OCR pages
are reported as a separate `ocr` usage event on scrape/parse
(`{documents: <recognized pages>, pages_ocr}`; the Lab prices them),
`pages_ocr` in crawl accounting (`DocumentIndexed.ocr_pages`),
`request_events.ocr_pages` in ClickHouse. Fixtures + generator:
`crates/scrapix-parser/tests/fixtures/`. Guide: `docs/guides/documents.mdx`.

### `scrapix all` limitation

The in-process channel bus used by `scrapix all` has no redelivery on
failure — at-least-once delivery only holds when running over Kafka/Redpanda.

## Billing Data Model

The system tracks usage data for pricing/billing purposes.

### Data Tracked Per Request

| Field | Type | Description |
|-------|------|-------------|
| `account_id` | String | Account for billing attribution |
| `content_length` | u64 | Bytes downloaded (bandwidth billing) |
| `js_rendered` | bool | Premium JS rendering feature |
| `job_id` | String | Job attribution |
| `domain` | String | Domain crawled |

### Billing is the Lab's

The engine has no tiers or plan constants (the old `scrapix-billing` crate
and `scrapix-core::billing` are gone): it reports raw units in
`usage.recorded` events (incl. `feature_pages`, counted by the permanent
`bins/scrapix-api/src/usage_units.rs`) and enforces the plan `limits` the
Lab returns. `bins/scrapix-api/src/billing.rs` is only the balance
pre-check (`can_spend`); `crawl_spend.rs` checks running crawls. The engine sends no price (the pre-v2 `credits`
field and `legacy_credits.rs` are gone): the Lab prices the units.
`provider_cost_micro_usd` is 0: the engine knows token counts, not
provider prices. **AI is not charged by Scrapix**: hosted LLM calls (`/scrape`
`ai`, `/extract`, `/parse`, crawl AI, vision OCR) go through the project's
Lumen gateway, which bills the tokens to the team, and `/extract` emits no
usage event. The units still report `ai_summary`, `ai_extraction`,
`pages_ai` and `pages_ocr`.

### ClickHouse Analytics Queries

```sql
-- Account usage summary
SELECT account_id, count() as pages, sum(content_length) as bytes
FROM crawl_events
WHERE crawled_at >= now() - INTERVAL 30 DAY
GROUP BY account_id;

-- Daily breakdown for billing
SELECT toDate(crawled_at) as date, count() as requests, sum(content_length) as bytes
FROM crawl_events
WHERE account_id = 'acct_123'
GROUP BY date ORDER BY date;
```

### API Endpoints for Billing

- `GET /analytics/v0/pipes/account_usage.json?account_id=X&hours=24` - Account usage
- `GET /analytics/v0/pipes/top_accounts.json?hours=24&limit=10` - Top accounts

## Environment Variables

| Variable | Description |
|----------|-------------|
| `SCRAPIX_MODE` | API and content worker: `standalone` (default) or `hosted`. Validated at startup; an unrecognized value refuses to start. A hosted content worker resolves each team's AI key from the Lab (crawl AI and vision OCR), so it needs `LAB_*` too; a standalone one ignores `LAB_*` (warned) and uses the env AI provider, except for pages carrying an account (a hosted engine's): it skips their AI and AI OCR rather than spend the env key on a tenant |
| `SCRAPIX_ADMIN_KEY` | API, standalone only: the operator key guarding every protected route (`Authorization: Bearer` or `X-API-Key`; `?token=` on WebSocket routes). Required unless `SCRAPIX_AUTH=disabled`; must be ≥16 chars after trimming |
| `SCRAPIX_AUTH` | API, standalone only: `disabled` turns off all authentication (local dev only, logs a loud warning; refused in hosted mode and together with `SCRAPIX_ADMIN_KEY`) |
| `DATABASE_URL` | API: the engine's **own** job-history store in both modes; default `sqlite://./data/scrapix.db` (image default `sqlite:///data/scrapix.db`), or a dedicated `postgres://`/`postgresql://` URL the engine migrates itself (refuses a database that already has the Rails schema, so it can never be the Lab's). Hosted production should point it at a dedicated Postgres database (e.g. `scrapix_engine`). |
| `JWT_SECRET` | Ignored by the engine (logs a line if set) — the Lab verifies sessions |
| `KAFKA_BROKERS` | Kafka/Redpanda broker addresses |
| `MEILISEARCH_URL` | Meilisearch server URL (API: ignored in hosted mode, warned; tenants use their Lab-registered targets) |
| `MEILISEARCH_API_KEY` | Meilisearch API key |
| `REDIS_URL` | Redis/DragonflyDB URL (frontier store, politeness, incremental crawls). Crawler and content workers must share it for incremental crawls: the crawler keeps the page history per tenant, destination and URL, the content worker records the pages Meilisearch accepted (one split by `block_split` once its old sections are deleted, `crates/scrapix-storage/src/follow_up.rs`), and a page is answered from its history (304) only when its documents are still in the index |
| `CLICKHOUSE_URL` | ClickHouse HTTP URL (enables analytics API) |
| `CLICKHOUSE_DATABASE` | ClickHouse database name (default: scrapix) |
| `CLICKHOUSE_USER` | ClickHouse username |
| `CLICKHOUSE_PASSWORD` | ClickHouse password |
| `RUST_LOG` | Log level (info, debug, trace) |
| `AI_PROVIDER` / `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` | Standalone only: the env AI provider (`AI_PROVIDER` default `anthropic`). Hosted needs none (AI goes through the team's Lumen key from the Lab) |
| `JOB_STALL_TIMEOUT_SECS` | API: seconds without progress before a job is finalized `FailStalled` (default `1800`) |
| `JOB_COMPLETION_GRACE_MS` | API: grace period after exact accounting says a job is done, before finalizing (default `3000`) |
| `MAX_PENDING_ACKS` | API: max event acks held awaiting the accounting flush before the consumer blocks (default `50000`) |
| `ALLOW_PRIVATE_IPS` | API: allow webhook deliveries to private/loopback/link-local addresses (default `false`, SSRF opt-out, tests only); same-named flag also exists on the crawler worker for its own fetches |
| `WEBHOOK_MAX_CONCURRENT_DELIVERIES` | API: max webhook deliveries in flight at once across all jobs/hooks (default `64`) |
| `CRAWL_BROWSER_AVAILABLE` | API: whether the crawlers can render pages; unset = unknown (browser crawls accepted), `false` = `POST /crawl` refuses `crawler_type: browser`. `scrapix all` sets it from `BROWSER_RENDER` |
| `LAB_URL` | API and content worker, hosted only, required: the Lab's base URL (`http://`/`https://`, no path, e.g. `http://127.0.0.1:8091`). Events go to `{LAB_URL}/internal/events`, everything else to `{LAB_URL}/internal/*`. Ignored in standalone (the worker warns) |
| `LAB_EVENTS_URL` | **Deprecated** fallback for `LAB_URL` (the old `…/internal/events` URL; the base is derived from it, with a warning). Do not set it |
| `LAB_INSTANCE_ID` / `LAB_INSTANCE_SECRET` | API and content worker (the API's values), hosted only, required; the standalone API refuses them (a standalone worker ignores them, warned). Minted by the Lab (`bin/rails lab:hosted_engine:create PRODUCT=scrapix REGION=... URL=... CREDENTIAL=<LAB_SERVICE_TOKEN>` prints `LAB_URL`, `LAB_INSTANCE_ID`, `LAB_INSTANCE_SECRET` once; rotate with `lab:hosted_engine:rotate ID=`): a uuid and 64 hex chars. Sent as `X-Lab-Instance-Id` + `Authorization: Bearer <secret>` on `{LAB_URL}/internal/*`; the secret also signs event batches (`X-Lab-Signature`) |
| `LAB_SERVICE_TOKEN` | API, hosted only, required (≥32 chars; generated first and passed to the Lab at mint time as `CREDENTIAL=`, stored per engine), inbound only: the Lab presents it (with `X-Scrapix-Project-Id`) when it calls the engine for a project (saved-config cron). Never sent to the Lab |
| `LAB_EVENTS_SECRET` | **Deprecated, ignored** (warned at boot): batches are signed with `LAB_INSTANCE_SECRET` |
| `DOMAIN_DELAY_MS` | Frontier: starting per-domain delay, then adaptive (default `250`) |
| `MIN_DOMAIN_DELAY_MS` | Frontier: lowest adaptive per-domain delay (default `25`) |
| `CONCURRENT_PER_DOMAIN` | Frontier: max concurrent in-flight requests per domain (default `8`) |
| `FRONTIER_KEY_PREFIX` | Frontier: Redis key prefix for the frontier store (default `scrapix:frontier`) |
| `JOB_RETENTION_HOURS` | Frontier: how long a finished/cancelled job's state stays queryable after release (default `168`) |
| `WAKE_PORT` | Every worker: bare-TCP port serving `/metrics` and `/health` (default `8081`) |
| `DOCUMENT_MAX_SIZE_MB` | API: max document size for `/scrape` of a document and `/parse` uploads (default `50`) |
| `OCR_BACKEND` | API + content workers: `auto` (vision if an AI provider is set, else tesseract), `vision`, `tesseract`, `off` |
| `PDFIUM_LIB_PATH` | API + content workers: PDFium library used to rasterize pages for OCR (`/opt/pdfium/lib` in the images) |
| `API_BROWSER_CONCURRENCY` | API: pages its browser renders at once (default `5`, at least 1); `/map` with `render_js` uses at most the pool minus a fifth, kept for `/scrape` |
| `KAFKA_LINGER_MS` | Every service with a Kafka producer: producer `linger.ms`, `0` to `1000` (default `0`: send immediately). A send waits for its delivery report, so each publish stage costs at least one linger. An invalid value refuses to start |
| `DOMAIN_SPACING_CREDIT_MS` | Frontier: how much of the time lost between a request becoming due and the dispatch pass is given back to a domain paced by its adaptive delay (default `100`; `0` = strict spacing). Never applies to a delay set by the job, by robots.txt, or of 1 s or more |
| `FLUSH_INTERVAL_MS` | Content worker: milliseconds between periodic Meilisearch flushes (default `1000`, minimum `50`); a request is also cut at `BATCH_SIZE` documents or 20 MiB |
| `MEILISEARCH_OUTAGE_TIMEOUT_SECS` | Content worker: how long a destination Meilisearch may go without answering a document batch (answered reads do not count) before the pages waiting for it fail (default `900`; keep it under `JOB_STALL_TIMEOUT_SECS`) |
| `SPOOL_DIR` / `SPOOL_MAX_MB` | Content worker: where, and how much of, the pages that do not fit in memory (128 MB for all destinations, as JSON, until Meilisearch accepts them) wait on disk for their Meilisearch, un-acked (`bins/scrapix-worker-content/src/spool.rs`; defaults: the temp directory, `2048`, `0` = never on disk; in memory and on disk, one destination takes at most half of what the others leave, `room.rs`). The directory must be writable (checked once at startup) and should not be a `tmpfs`. Without room there, pages wait on the topic `scrapix.pages.waiting` (read by the worker itself, group `<KAFKA_GROUP_ID>-waiting`; the raw topic instead when it cannot be written, and in `scrapix all`), never failed before the outage timeout; a page is processed (AI, OCR) once: its room is reserved before, and `in_hand.rs` keeps a worker from processing its copies |
| `OCR_MAX_PAGES_PER_DOCUMENT` / `OCR_DAILY_PAGE_BUDGET` | OCR cost controls (defaults `50` / `1000` per account per UTC day, `0` = unlimited) |

`BLOOM_CAPACITY`/`BLOOM_FP_RATE` on the frontier are now deprecated and
ignored — dedup lives in the `FrontierStore` (Redis or in-memory), not a
bloom filter.

## Kubernetes Deployment

```bash
# Local development (Docker Desktop)
scrapix k8s deploy
scrapix k8s port-forward

# Production
scrapix k8s deploy -o prod

# Or manually with kubectl:
kubectl apply -k deploy/kubernetes/overlays/local
kubectl port-forward -n scrapix svc/scrapix-api 8080:8080
```

## CLI Usage Guide (for Testing, Benchmarking, and Review)

This section is a guide for using the Scrapix CLI to test, benchmark, and review crawling operations.

### Quick Reference

| Task | Command |
|------|---------|
| Start infrastructure | `scrapix infra up` |
| Stop infrastructure | `scrapix infra down` |
| Run distributed crawl | `scrapix crawl config.json` |
| Run standalone crawl | `scrapix local config.json` |
| Check system status | `scrapix stats` |
| View errors | `scrapix errors --last 20` |
| View domain stats | `scrapix domains --top 10` |
| Run benchmarks | `scrapix bench all` |
| Deploy to Kubernetes | `scrapix k8s deploy` |
| Show K8s status | `scrapix k8s status` |

### Infrastructure Commands

```bash
# Start infrastructure (Redpanda, Meilisearch, DragonflyDB)
scrapix infra up

# Stop infrastructure
scrapix infra down

# Restart infrastructure
scrapix infra restart

# Show status
scrapix infra status

# View logs (optionally for specific service)
scrapix infra logs
scrapix infra logs redpanda -f

# Full reset (removes all data volumes)
scrapix infra reset
scrapix infra reset -y  # Skip confirmation
```

### Test Workflows

#### 1. Quick Single-Page Test (No Infrastructure)

For testing parser/extractor changes without starting Kafka/Meilisearch:

```bash
# Standalone crawl - fetches, parses, outputs result directly
scrapix local --inline '{"start_urls":["https://example.com"],"index_uid":"test"}'
scrapix local config.json --output results.json
```

This bypasses the distributed system entirely. Useful for:
- Testing HTML parsing changes
- Debugging content extraction
- Quick validation without infrastructure overhead

#### 2. Full Distributed Test

For testing the complete pipeline (API → Kafka → Workers → Meilisearch):

```bash
# 1. Start infrastructure
scrapix infra up

# 2. Start all services (in separate terminals, or use screen/tmux)
KAFKA_BROKERS=localhost:19092 MEILISEARCH_URL=http://localhost:7700 MEILISEARCH_API_KEY=masterKey cargo run --release --bin scrapix-api &
KAFKA_BROKERS=localhost:19092 cargo run --release --bin scrapix-frontier-service &
KAFKA_BROKERS=localhost:19092 cargo run --release --bin scrapix-worker-crawler &
KAFKA_BROKERS=localhost:19092 MEILISEARCH_URL=http://localhost:7700 MEILISEARCH_API_KEY=masterKey cargo run --release --bin scrapix-worker-content &

# 3. Submit a crawl job
scrapix crawl examples/simple-crawl.json

# 4. Monitor progress
scrapix job <job_id>
scrapix stats
scrapix errors --last 10
scrapix domains --top 5
```

#### 3. Crawl Configuration Examples

**Simple single-site crawl:**
```json
{
  "start_urls": ["https://docs.example.com"],
  "max_depth": 3,
  "max_pages": 100,
  "index_uid": "test-crawl"
}
```

**Multi-site crawl with domain restrictions:**
```json
{
  "start_urls": ["https://site1.com", "https://site2.com"],
  "max_depth": 2,
  "max_pages": 500,
  "allowed_domains": ["site1.com", "site2.com"],
  "index_uid": "multi-site-test"
}
```

### Reviewing Crawl Results

#### Check Indexed Documents in Meilisearch

```bash
# Search indexed documents
curl "http://localhost:7700/indexes/test-crawl/search" \
  -H "Authorization: Bearer masterKey" \
  -H "Content-Type: application/json" \
  -d '{"q": "search term", "limit": 10}'

# Get document count
curl "http://localhost:7700/indexes/test-crawl/stats" \
  -H "Authorization: Bearer masterKey"

# Get specific document by ID
curl "http://localhost:7700/indexes/test-crawl/documents/doc_id" \
  -H "Authorization: Bearer masterKey"
```

#### Check Analytics (if ClickHouse enabled)

```bash
# Key metrics
scrapix analytics kpis --hours 24

# Domain performance
scrapix analytics top-domains --limit 10

# Error analysis
scrapix analytics errors --hours 24

# Job-specific stats
scrapix analytics job <job_id>
```

### Benchmarking

```bash
# Run all benchmarks
scrapix bench all

# Run Wikipedia E2E benchmark
scrapix bench wikipedia

# Run integrated component benchmarks
scrapix bench integrated

# Run parser benchmarks
scrapix bench parser

# Run with multiple iterations and verbose output
scrapix bench all -i 3 -v

# Save results to custom directory
scrapix bench wikipedia -o ./my-bench-results
```

**Key benchmark targets:**
- `all` - Both wikipedia_e2e and integrated_benchmarks
- `wikipedia` - Real-world Wikipedia crawling
- `integrated` - Full pipeline performance
- `parser` - Parser/extractor microbenchmarks

### Kubernetes Commands

```bash
# Deploy to Kubernetes (local overlay)
scrapix k8s deploy

# Deploy to production
scrapix k8s deploy -o prod

# Show deployment status
scrapix k8s status
scrapix k8s status -w  # Watch mode

# View logs
scrapix k8s logs           # All components
scrapix k8s logs crawler   # Specific component
scrapix k8s logs -f        # Follow logs

# Scale components
scrapix k8s scale crawler -r 5

# Restart components
scrapix k8s restart        # All
scrapix k8s restart api    # Specific

# Port forward for local access
scrapix k8s port-forward

# Destroy deployment
scrapix k8s destroy
scrapix k8s destroy -y  # Skip confirmation
```

### Troubleshooting

| Issue | Check |
|-------|-------|
| Crawl not progressing | `scrapix stats` - check queue sizes, error counts |
| High error rate | `scrapix errors --last 50` - identify patterns |
| Slow domain | `scrapix domains --filter domain.com` - check avg latency |
| Service not connecting | Check env vars (KAFKA_BROKERS, MEILISEARCH_URL) |
| Kafka issues | `scrapix infra logs redpanda` |

### Clean Up

```bash
# Stop infrastructure
scrapix infra down

# Full reset (removes all data volumes)
scrapix infra reset

# Clean local data directories
rm -rf ./data ./bench-results ./crawl-results
```

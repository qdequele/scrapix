# Changelog

All notable changes to the Scrapix engine are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions
follow SemVer. Releases are tagged `vX.Y.Z` by the release workflow (see
"Versioning, releases and deployment" in CLAUDE.md). The
SDKs in `sdks/` are versioned and tagged on their own (`sdk-*-vX.Y.Z`).

## [Unreleased]

### Added
- Job status now reports the latest scheduled HTTP 429 retry time in
  `warnings`. Page analytics record the wait in the `rate_limited` event.
- `browser_projection` on `/scrape` and `/batch/scrape` captures selected CSS
  subtrees after browser actions and before HTML serialization. A small table
  can now fit within the capture limit even when the full page exceeds it.
- **Pages wait for a Meilisearch that is down.** The content worker keeps them
  in memory, then on disk, and indexes them when it is back. `SPOOL_DIR`
  (default: the system temp directory) and `SPOOL_MAX_MB` (default `2048`,
  `0` = never on disk) set where and how much; past that they wait on the new
  topic `scrapix.pages.waiting`. They fail only after
  `MEILISEARCH_OUTAGE_TIMEOUT_SECS` (default `900`) without a document batch
  answered. **Upgrade note:** create the topic with the limits of
  `scrapix.pages.raw` before upgrading (without it those pages go around on
  the raw topic), and let it empty before going back to an older version.
- Hosted: a console session can open `/ws`, `/ws/job/{id}` and
  `/job/{id}/events` by naming its project in the query (`?project_id=`,
  optionally `?account_id=`). CORS also allows the `X-Project-Id` and
  `X-Account-Id` headers.

### Changed

- Crawls filtered to `Product` or `ProductGroup` prioritize product links
  and sitemap entries, then collections. The Schema.org extractor follows
  nested product lists and keeps variants together when the group is selected.
- **Hosted: the tenant is the Lab project, not the team** (needs the Lab's
  projects release). Jobs, results, usage, diagnostics, analytics pipes,
  the concurrent-job limit, the OCR daily budget, the Meilisearch target and
  the AI key are per project. A console session names its project with the
  `X-Project-Id` header; a session without one gets `400 project_required`.
  API keys and OAuth tokens act in their own project. A hosted crawl indexes
  into its project's one Meilisearch: a `meilisearch.url` naming another
  instance is `400 validation_error`. A project that cannot spend gets
  `402 insufficient_credits`. The engine calls
  `GET /internal/projects/{id}` (and its `/meilisearch` and `/ai`) instead
  of the account lookups, takes `X-Scrapix-Project-Id` on the Lab's service
  calls, and its lab events name `project_id`. The job store's
  `jobs.account_id` and `lab_events.account_id` columns become `project_id`
  (migration `0004`, which drops undelivered pre-project events).
  **Upgrade note: drain the Lab events outbox before upgrading** (stop
  taking hosted work and wait for `scrapix_lab_events_pending` to reach 0):
  events still queued when `0004` runs are deleted, never sent. ClickHouse
  keeps its `account_id` columns, which now hold the project id. Standalone
  is unchanged.
- **A refusal says whether the balance or the project's monthly budget
  stops it**, from the optional `reason` of the Lab's project answer: the
  `402` message is "Over budget: this project is over its monthly budget"
  or "Insufficient balance: the team's balance is used up". The code stays
  `insufficient_credits` (public contract); messages and docs say
  "balance" instead of "credits".
- **The metric `scrapix_lab_requests_total`'s `endpoint="account"` is now
  `endpoint="project"`.** Dashboards filtering on `account` go empty.
- **Hosted: a running crawl reports its usage every minute** instead of once
  when it ends, so the balance and the monthly budget follow it. Each page is
  still charged once. **Upgrade note:** before going back to an older engine,
  wait for running crawls to end or cancel them: it would charge their pages
  again.
- **Hosted: a running crawl stops when its project can no longer spend**: at
  the next check over the monthly budget, and after 90 seconds of refusals for
  a used-up balance, so an auto top-up arrives in time. The job ends `failed`
  with the reason and is charged for the pages it crawled. Crawls go on while
  the Lab does not answer.
- **Incremental crawls keep their page history per tenant, Meilisearch, index
  and page**, and skip an unchanged page only when Meilisearch still holds its
  documents. The first crawl after the upgrade fetches every page in full.
  Content workers need the crawlers' `REDIS_URL`; without it every page is
  fetched in full.
- `include_selectors` and `exclude_selectors` take at most 100 selectors each
  on `/scrape` and `/batch/scrape`; more is a `400 validation_error`.
- With `block_split`, a heading is kept up to 1,000 characters in `h1`-`h6`
  (its full text is in a block), and a page whose `schema`, `custom` and
  metadata would take over 32 MB once copied to its blocks has them on the
  first block only.
- The Kubernetes content worker mounts a 3 GiB disk-backed volume for waiting
  pages, and KEDA also scales on `scrapix.pages.waiting`.
- **Hosted: a `Replace` crawl whose cleanup of earlier documents fails is
  charged** for the pages it crawled, like a cancelled or stalled crawl.
- **Hosted: resuming a paused job is checked like creating one**: `402` when
  the project cannot spend, `429` at the plan's concurrent-job limit, `503`
  when the balance cannot be checked. A refused job stays paused.
- **`POST /crawl/sync` answers `422 job_failed`** when the crawl fails or is
  cancelled (it was `200` or `500` depending on timing), and `503` when the
  engine shuts down first. `details.job_id` names the job.
- `POST /crawl` answers `503 service_unavailable` when the job store cannot
  save the job, instead of running it untracked, and `400 validation_error`
  when the config contains a NUL character.
- `GET /job/{id}/events/history` returns at most 5,000 events per page (page
  with `offset`), and an unknown `filter` type is a `400`.
- `GET /job/{id}/events` and `/ws/job/{id}` end after the job's last event.
- One project (one job in standalone) uses at most a quarter of
  `WEBHOOK_MAX_CONCURRENT_DELIVERIES`, and one slot in eight is kept for
  projects with no delivery in flight, so a slow webhook endpoint no longer
  delays the webhooks of other projects.
- **A job can have at most 50 webhooks**, disabled ones included, and a
  webhook URL at most 8,192 bytes; more is a `400 validation_error`. This
  holds for crawls, batch scrapes, extracts and suggests.
- `SHUTDOWN_TIMEOUT_SECS` also applies to the API, and its default is 75 s for
  every service (was 90 s), below systemd's default stop timeout. The
  Kubernetes manifests set `terminationGracePeriodSeconds: 90`.
- The API retries, then refuses to start, when it cannot read the running jobs
  from its job store, instead of starting without them.
- **With browser rendering, custom `headers` go only to the page's own host**
  (with or without `www.`) and, for a crawl, to the job's `allowed_domains`. A
  crawl whose pages call another host with these headers, such as an `api.`
  subdomain, must list that host there.
- A page whose rendered HTML is larger than 10 MB (`MAX_BODY_SIZE_MB` on the
  crawler) fails as too large, as it does without a browser. Full-page
  screenshots are cropped to 4,096 px wide and 48 million pixels, in addition
  to the 16,384 px height limit.
- `/scrape` answers `504 timeout`, no longer `502 fetch_error`, when a
  rendered page takes too long to load. A page gets at most 30 seconds to load
  in the browser, even with a longer `timeout_ms`.
- Chrome's launch flags were passed in a form Chrome ignores. The few that
  matter now apply, the others are gone, and rendered pages have no WebGL.
- **`robots.txt` groups that name Scrapix are obeyed** (`User-agent:
  Scrapix`), with their `Allow` and `Crawl-delay` rules, and rules on query
  strings (`Disallow: /*?sort=`) apply.
- Sitemap discovery stops after 2,000 files or 4 minutes and keeps the URLs
  found so far; at most 2,000 of the sitemaps a `robots.txt` declares are
  read. A project reads the sitemaps of 8 sites at once per crawler; the
  others wait their turn, for up to 15 minutes.
- `crawled_at` on indexed documents is the time the page was fetched, not the
  time it was processed.
- `content` includes tables, definition lists, links, short paragraphs and
  bare text placed directly in `<main>` or `<body>`. Affected pages are
  rewritten once at their next crawl.
- Vision OCR asks again with a larger output limit when a dense page is cut. A
  page that is still cut, or whose second answer is empty, keeps the text that
  was read, stays flagged with a warning, and is not billed as an OCR page;
  neither are blank pages.
- `parse_number` reads European decimals: `12,99` is 12.99 and `1.299,00` is
  1299. `1,299` is still 1299.
- CLI exit codes follow the kind of error, not the words of its message: 2
  when the API key is refused, 3 for an invalid request or configuration, 1
  for any other failure, a failed crawl included.
- **Kubernetes: the API runs as a single replica** with the `Recreate`
  strategy and no autoscaler, and the bundled Redpanda as one broker. The
  production overlay builds again. **Upgrade note:** delete the old
  `init-kafka-topics` job, autoscaler and disruption budgets first; the
  commands are in the Kubernetes guide.
- A crawl accepts at most 10,000 `start_urls`; more is a `400
  validation_error`. List more pages in a sitemap (`sitemap.urls`) or split
  the crawl.
- The start URLs of a crawl are published 32 at a time instead of one by one,
  so a crawl with many of them is created faster.
- `scrapix_frontier_admissions_total{result}` tells refusals apart:
  `over_depth`, `over_max_pages`, `queue_full`, `job_not_running` and
  `recrawl_skipped` are new values. `duplicate` now counts only real
  duplicates, so it is lower than before.
- Content worker: near-duplicate detection (`ENABLE_DEDUP`) with SimHash uses
  an index for thresholds up to 7 instead of comparing each page with every
  other page of the job.
- `scrapix k8s` commands follow the new StatefulSets, and `scrapix k8s status`
  lists them.

### Removed

- **Usage events no longer carry `credits`** (the pre-v2 price of the
  contract v2 transition release) and `legacy_credits.rs` is gone: the Lab
  prices the raw units.
- The unused bloom-filter deduplication, priority queue, partitioner and
  duplicate clusterer of the `scrapix-frontier` crate, and the `bloomfilter`
  dependency. `BLOOM_CAPACITY` and `BLOOM_FP_RATE` are still accepted and
  ignored.
- The unused WebDriver renderer of the `scrapix-crawler` crate, its
  `browser-webdriver` feature and the `fantoccini` dependency.
- CLI commands `whoami`, `engines`, `engine`, `api-keys`, `api-key` and
  `billing`: they could not work with an API key. They now point to the
  console, https://lab.meilisearch.com. `scrapix login` and `scrapix status`
  no longer show credits or the tier.
- The ignored `BLOOM_CAPACITY` and `BLOOM_FP_RATE` settings from the
  Kubernetes manifests.

### Fixed

- **Tables nested in tables stay readable in Markdown.** A table that
  contains another table is page layout: its cells are now written as blocks
  and the tables inside it as tables, instead of one row that repeated the
  inner text. Other tables are unchanged. A `<li>` outside any list no longer
  indents the whole page. Pages with either are rewritten once at their next
  crawl.
- **`index_strategy: replace` deletes only what it is sure of.** When a page
  fails for a reason that may pass (429, 5xx, timeout, network error, bot
  protection), a sitemap could not be read whole, or the new documents are not
  all in Meilisearch, only the pages that answered 404 or 410 are removed, and
  the job's `warnings` say so. A page that fails this way at every crawl holds
  the cleanup back each time: exclude it with `url_patterns`.
- **Two overlapping `replace` crawls of the same start URLs into one index no
  longer delete each other's documents**: neither cleans up, and the next run
  on its own does. A paused crawl counts as overlapping; the warning names it.
  Cancelling or pausing a crawl during its cleanup stops it.
- A slow or unreachable Meilisearch no longer delays the completion of other
  jobs, nor the indexing of other destinations.
- A content worker sends only the newest job's settings to an index, reports a
  page whose processing panics as failed, and does not stop as idle while
  pages wait.
- **A rendered page reports its real HTTP status and headers** instead of
  always `200`: a 404 or 503 behind `render_js` or `crawler_type: "browser"`
  is now a failure.
- A render whose caller goes away closes its tab before freeing its browser
  slot, and one page's connections or name lookups no longer hold up another's.
- Markdown keeps the `<` and `>` of the page's own text (`Vec<String>`, JSX and
  HTML samples), which were deleted as if they were tags. Such pages are
  rewritten once at their next crawl.
- `include_selectors` returns each part of the page once, in page order. Text
  in lists nested more than 8 levels deep is not repeated in `content`.
- **With `block_split`, sections removed or renamed on a page leave the
  index** when the page is crawled again. Only sections written by an earlier
  crawl of the same `start_urls` are deleted.
- A `replace` crawl no longer fails because another crawl keeps writing to the
  same index, or because Meilisearch is slow to index: it waits only for the
  tasks queued when the crawl ends, and completes with a warning, without
  deleting anything, if they take more than 10 minutes.
- A crawl warns when its index has a primary key other than `uid`, and when
  Meilisearch accepted documents but then failed to index them.
- Event streams (SSE, `/ws`, `/ws/job/{id}`) always deliver a job's last
  event, cancellation included, and the WebSockets send their documented
  replies (`subscribed`, `unsubscribed`, `status`, `error`, `pong`).
- An open event stream, a sync crawl or a stuck request no longer blocks the
  API's shutdown, and a job cancelled or paused during the shutdown is saved.
- Jobs that the job store does not hold count toward the plan's concurrent-job
  limit.
- Cancelled, stalled and other failed crawls appear in the usage analytics
  with the pages they fetched.
- A Chromium that crashes or stops answering is restarted. `browser_available`
  in `GET /health/services` is `false` while it is being replaced.
- Browser crawls retry pages that timed out or lost their connection, as HTTP
  crawls do.
- Crawls of the same site running at the same time share its request rate
  instead of one of them taking nearly all of it. A rate limit or error
  received through a crawl's own proxies slows that crawl only, and slow
  proxies or renders no longer lengthen the delay used by other crawls.
- Pages that are not in UTF-8 (windows-1251, ISO-8859-1, Shift_JIS and others)
  are decoded with their own charset. A UTF-8 page with a few broken bytes
  stays UTF-8 when its server announces another charset.
- Pages of a finished job's event history have a stable order: paging with
  `offset` neither repeats nor skips events of the same second.
- A crawl no longer ends as stalled when a crawler is restarted while reading
  the site's sitemaps, and sitemaps that wrap their URLs in CDATA are read.
- AI summary and extraction no longer fail on long pages when the token limit
  falls inside a character (Chinese, Japanese, emoji).
- Selector transforms listed after a `regex` are applied.
- Plain text made from Markdown and documents keeps identifiers such as
  `max_tokens` and full URLs, and `markdown` keeps the indentation of nested
  lists and of code inside list items.
- `ocr.warning` lists every OCR problem of a document instead of only the last
  one.
- CLI: `crawl --sync` works and waits up to an hour; `crawl --follow` (also
  with `--json`) and `job --events` run until the job ends, and exit with an
  error when it fails or its outcome is not known.
- CLI: the flags of `scrape` and `map` take effect, `local` waits for slow
  pages and follows their links, `k8s logs`, `scale` and `restart` find the
  deployments of the manifests, and `search` no longer panics on a long result
  with non-Latin text.
- A job's `warnings` are stored with the job and survive an API restart, and
  `GET /job/{id}/status` also lists the warnings about config fields that the
  creation response returned.
- A client that disconnects during `POST /crawl` no longer leaves a crawl with
  part of its start URLs, which stayed running until the stall timeout.
- A crawl paused while the job store failed to write its status no longer
  resumes by itself after an API restart.
- The end of a crawl is sent to the pipeline again until it is delivered, and
  again at API startup for crawls that
  ended in the last 24 hours (at most 1,000), so the frontier no longer keeps
  the state of a finished crawl after a Kafka outage or an API crash.
- Page events are written to ClickHouse every 5 seconds and at shutdown, so
  the event history of a job no longer loses its last pages at a restart.
- `POST /map` answers `502 fetch_error` (or `504 timeout`) and is not charged
  when the site has no sitemap and its start page cannot be fetched, instead
  of a successful map of one link.
- `POST /batch/scrape` refuses the whole batch when `mobile`, `actions` or the
  `screenshot` format need a browser the server or the plan does not have, as
  it did for `render_js`.
- A format listed twice in `formats` counts once in `feature_pages`.
- `exclude_selectors` no longer removes another element of the page that has
  the same markup as the excluded one.
- Frontier: a crawl cancelled or paused right after its creation stays
  cancelled or paused; its first URLs could start it again.
- Frontier: when a paused site with a large queue becomes available again, its
  URLs are made ready in bounded steps instead of one long call that blocked
  Redis for every crawl.
- Frontier: `IDLE_EXIT_MINUTES` no longer stops a frontier that still has a
  pending, running or paused job.
- Frontier: a job that discards URLs because its queue is full
  (`MAX_PENDING_PER_JOB`) now gets a warning, and the frontier logs it.
- Frontier: with `ENABLE_RECRAWL`, a new crawl of a recently crawled site no
  longer stalls. The history is kept per project, Meilisearch and index, and
  start URLs, retries and the pages of a job that replaces its index are never
  skipped.
- Frontier: a job whose stop message was lost is reported again every 6 hours,
  so the API sends the message again and its state is released.
- Frontier without `REDIS_URL`, and `scrapix all`: the memory of finished
  jobs, old leases and idle domains is freed.
- Frontier: with `ENABLE_LINKGRAPH`, computing the page scores no longer
  blocks URL admission.
- **A robots.txt that cannot be read no longer drops a site's rules for an
  hour.** The crawler tries again once (except after a timeout), then applies
  the last rules it read in the past 24 hours; without any, every URL is
  allowed, as before. It asks for the file again after a minute,
  and the pages of a running crawl do not wait for that request.
- **Incremental crawls no longer miss pages below a page with more than 1,000
  links.** Only 1,000 links of a page are remembered, so a page that reached
  that number is now fetched in full at every crawl.
- **Crawled PDFs and office documents report their real size** in
  `page_crawled` events, job statistics, metrics and analytics, instead of the
  size of their base64 form (a third larger).
- **`BROWSER_TIMEOUT` applies to pages rendered in Chrome**, below and above
  30 seconds. Loading a page always took up to 30 seconds before, whatever the
  setting.
- **A browser render ends at its timeout even when the browser does not
  answer.** The time to open the tab counts, and the answer no longer waits
  for the tab to close.
- Crawls with `keep_settings` or the `replace` strategy work on an index whose
  `filterableAttributes` contain objects (`attributePatterns`, `features`).
  The objects are kept as they are, and `_crawl_job_id` and `_crawl_scope` are
  added before them.
- An AI provider that never answers no longer blocks a call without limit: an
  attempt is cut after 11 minutes and asked again, and a call takes at most 22
  minutes, retries included. A call waiting to try again no longer holds one
  of the concurrent AI requests.
- OCR of a PDF continues when one page cannot be rendered: only that page is
  reported in `pages_failed`. A very large page is rendered at a lower
  resolution instead of failing.
- **`scrapix all` stops when one of its services stops.** It exits with an
  error that names the frontier, crawler or content service, instead of
  staying healthy and accepting crawls that nothing processes. Run it under
  something that restarts it.
- **Kubernetes: a crawl survives the loss of a pod.** Dragonfly, which holds
  the frontier's queue, is a StatefulSet with a volume, a snapshot every 5
  minutes and a pinned version. The frontier and the workers are StatefulSets
  whose pod name is their `INSTANCE_ID` / `WORKER_ID`. Upgrading a cluster:
  delete the old Deployments first, see `docs/deployment/kubernetes.mdx`.
- **Kubernetes (Scaleway overlay): the frontier is no longer scaled to zero**
  while URLs wait in Redis, and a single waiting URL is enough to start a
  crawler.
- The production Kubernetes overlay uses released images. The release script
  writes their tag, and CI checks it.
- `scrapix search` prints the number of results and the search time, and fills
  them in its `--json` output.
- TypeScript SDK: the timeout and the abort signal also cover the response
  body, so a response that stalls after its headers no longer hangs (published
  with the SDK's own next release).

### Security

- **A page can no longer stop the engine by nesting its HTML.** About 10,000
  nested tags overflowed the stack and aborted the API or the content worker.
  What a page nests deeper than 256 levels is now flattened, its text kept.
  Nested tables could also grow a small page into gigabytes of Markdown; each
  part of a page is now written once.
- **A malformed `meilisearch.api_key` can no longer stop job completion.** A
  key with a line break or a non-ASCII character is refused at job creation
  (`400 validation_error`), and a job already stored with one fails on its
  own. A panic while completing a job now fails that job only. The start of
  the key is no longer written to the logs.
- **Hosted crawls only write to the team's own Meilisearch instances.** A
  crawl's `meilisearch.url` that is not one of the account's instances in
  the Lab is now refused (`400 validation_error`) even with a
  `meilisearch.api_key`. Before, a URL with a key was used as is, so a
  tenant could make the engine connect to loopback or private services of
  its host (`http://127.0.0.1:7700`, ...) and read their status back from
  `GET /job/{id}/results` (SSRF). This covers `POST /crawl`, `/crawl/sync`,
  `/crawl/bulk` and the Lab's saved-config triggers. A job's results are
  also read only from an instance of the account, so a job created before
  this fix is not read from the URL it named. Standalone is unchanged: the
  operator's `meilisearch.url` can be any address.
- **Everything a rendered page requests can only reach public addresses**,
  WebSockets, workers and iframes included: Chrome connects through a proxy
  inside the process. The URL and HTML of a page are read and checked together.
- **Every browser render has its own context, discarded afterwards**: cookies,
  storage and cache are not shared between pages, crawls or projects. Small
  pages of one site render more slowly as a result.
- **Sitemaps are bounded by their decompressed size** (50 MB each, 200 MB per
  discovery) and `robots.txt` to 500 KB, and malformed or deeply nested pages
  are bounded before they are parsed, in links as in content.
- `quick-xml` upgraded to 0.41 (RUSTSEC-2026-0194).
- `POST /batch/scrape` masks cookie values, text typed by `write` actions and
  scripts in the stored job and in `GET /job/{id}/status`.
- Custom `headers` of a browser crawl no longer reach the other hosts its
  pages load.
- What a rendered page or an `execute_javascript` action can send to the
  engine is limited. The results of a request's scripts can take 10 MB of
  JSON, and less when they hold very many small values (about 90,000 small
  objects pass) or are nested more than about 100 deep; past that the request
  fails with `action_error`.
- Webhooks waiting for a slow endpoint, and sites with many nested sitemaps,
  take a bounded amount of memory.
- Hosted: a WebSocket or event stream opened with a session cookie must come
  from an allowed origin (the built-in ones and `CORS_ORIGINS`), else `403
  forbidden`.
- The analytics pipes and `/job/{id}/events/history` no longer return
  ClickHouse's own error text; it is only logged.
- The Gemini API key is sent in a header instead of the request URL, so it no
  longer appears in logs or OCR warnings when a request fails.

## [0.7.1] - 2026-12-10

### Security

- serde_json 1.0.157 (was 1.0.154), for RUSTSEC-2026-0649, RUSTSEC-2026-0650
  and RUSTSEC-2026-0659 (a `RawValue` that skips JSON validation, a stack
  overflow on crafted input, and undefined behaviour on `bool` map keys).

### Changed

- The vendored `lab-events.schema.json` follows the Lab's (Connect's
  `sync.collections_discovered` event), which fixes CI's Lab contract drift
  job. No change to the events Scrapix sends.

## [0.7.0] - 2026-12-02

### Added

- **Bot-protection refusals are named.** When a site's bot protection
  (DataDome, Cloudflare, HUMAN/PerimeterX, Imperva, Akamai, AWS WAF) answers
  with a challenge page, the failure now says so instead of a bare
  `HTTP 403`: batch scrape, extract and `/crawl/suggest` report the new
  error code `bot_protection` with a message naming the product, `/scrape`
  sets a `warning`, and a crawl's failed page carries the same reason.
  Scrapix does not try to get past the protection: the site's owner has to
  allowlist the crawler.

### Changed

- **Minimum Rust is 1.95** (was 1.88): the upgraded crates need it
  (`parking_lot` 0.13, `sqlx` 0.9). Build from source with Rust 1.95 or newer.
- **Dependencies upgraded.** Rust crates move to their latest releases,
  majors included: reqwest 0.13, async-openai 0.43, sqlx 0.9, redis 1.8,
  meilisearch-sdk 0.33, clickhouse 0.15, scraper 0.29, chromiumoxide 0.9,
  hickory-resolver 0.26, rdkafka 0.40, rocksdb 0.25, tower-http 0.7,
  axum-extra 0.12, rmcp 3, thiserror 2, rand 0.10 and others;
  quick-xml stays on 0.37 and utoipa on 5. Behaviour is kept: the
  OpenAI-compatible chat call keeps its retry policy (5xx and rate-limit 429 retried for up to
  60 s), ClickHouse rows still use plain `RowBinary` (schema validation
  off), the DNS resolver still uses Google Public DNS and the browser
  still blocks link-local URLs with the same patterns. Language detection
  now also recognises Welsh (`cy`). regex 1.13 fixed non-leftmost match
  offsets, so on a Markdown line where a link sits inside an image source
  or a link title (`[![](a [b](c)d](e)`), the outer link is the one
  rewritten now. The SDKs' dev tooling (vitest 5,
  tsup 9, pytest 9, mypy 2, ruff, datamodel-code-generator), the GitHub
  Actions and the Docker images (Rust 1.100 builder, Meilisearch v1.59,
  Redpanda v25.3.18, Prometheus v2.55.1, Grafana 10.4.19) are upgraded
  too. The SDKs' runtime dependencies and supported Node/Python versions
  are unchanged.
## [0.6.0] - 2026-11-26

### Added

- **Live progress on config suggestions.** `GET /crawl/suggest/{id}` now
  has `progress` while the job runs: its `stage` (`start_page`, `mapping`,
  `following_links`, `sampling`, `checking_js`, `classifying`) and what it
  has found so far: the site after redirects, the pages found, the section
  keys, the languages, the pages being sampled and the pages rendered for
  the JavaScript check. Once the job ended it keeps the last stage reached.
- **Lab events: `job.cancelled`, failure reasons and failed counts.**
  Cancelling a running crawl now reports `job.cancelled` (pages crawled,
  documents indexed, index) to the Lab, as the job's one lifecycle event, so
  it can email about it. `job.failed` carries a `reason` code (`stalled`,
  `no_pages`, `destination_auth`, `destination_unreachable`,
  `destination_rejected`, `internal`) and the `index_uid`; `job.completed`
  carries `pages_failed`, and `documents_failed` (documents in Meilisearch's
  failed tasks) for `Replace` crawls. The `Replace` cleanup now counts the
  failed tasks after the index settled, and the documents they carried.
  Vendors the Lab's new `lab-events.schema.json`.
- **Suggest a crawl config from a URL (`POST /crawl/suggest`).** A job
  scrapes the start page, maps the site, samples a few pages (8 by default)
  and proposes a crawl config, polled with `GET /crawl/suggest/{id}`. It
  groups the pages into sections, classifies each (product, listing,
  article, docs, support, marketing, or archive, legal and account pages,
  which are left out) and the site (ecommerce, blog, docs, marketing,
  support or mixed) from schema.org types, dated URLs, section names and
  the platform (Shopify, WooCommerce, Docusaurus, Mintlify, WordPress, …).
  It renders up to two pages that look like JavaScript app shells to
  decide on `crawler_type: browser`. The server's AI provider (hosted: the
  team's AI gateway) confirms or corrects the classification when there is
  one. The config scopes each feature to the sections it suits with
  `include_pages`: schema.org on products, block splitting on long pages
  with headings, AI summary on long articles and docs, AI extraction on
  products without markup, PDFs and office documents when pages link to
  them. It comes with a reason for each choice, an estimate (pages, browser
  rendering, LLM calls) and warnings. Billed as one or two `/map`s and one
  `/scrape` per sampled page. New job type `crawl_suggest`.

- **Microdata in crawled documents.** The `schema` field of a crawled
  document now also carries the page's schema.org Microdata items
  (`itemscope` / `itemprop`), after its JSON-LD: until now only `/scrape`
  returned them. `schema.only_types` and `schema.convert_dates` apply to
  them. A Microdata item is left out when the page's JSON-LD already has a
  top-level item of the same type. A page with one JSON-LD script and
  Microdata of another type now has an array in `schema` where it had an
  object.

- **Sitemap discovery finds more sitemaps** (`/map`, `/extract` globs and
  crawls; SCR-91).
  - With no sitemap declared in `robots.txt`, `sitemap_index.xml`,
    `sitemap-index.xml`, `sitemap.xml.gz` and `wp-sitemap.xml` are tried at
    the root as well as `sitemap.xml`. They are also tried when the declared
    sitemaps give no URL.
  - A start URL with a path also reads `sitemap.xml` in its folder and in
    its first folder (`/docs/sitemap.xml` for `/docs/guide/`).
  - RSS and Atom feeds and plain-text sitemaps (one URL per line) are read.
  - `POST /map` returns `sitemaps`: the sitemaps its links were read from
    (empty when the site has none).

- **AI usage and cost on jobs and scrapes.** `GET /jobs/{id}` (crawl and
  extract jobs), `GET /extract/{id}`, `POST /scrape` and `POST /parse` carry
  `ai_usage`: the LLM calls made (AI summary, extraction, vision OCR), their
  tokens, and `cost_micro_usd`, the provider cost the hosted AI gateway
  reported for them (Lumen's `x-lumen-cost-micro-usd`, which needs a Lumen
  release that sends it). The gateway bills that cost, not the job's
  credits; the Lab console shows it on the job. Each crawled page reports
  its AI usage on `DocumentIndexed` (`ai_usage`), summed into the job's
  accounting snapshot. Batch scrape jobs do not report it yet.

- **Lightpanda renderer for browser crawls (prototype).** With
  `BROWSER_RENDER` and the new `LIGHTPANDA_URL` (and
  `LIGHTPANDA_CONNECTIONS`, default `8`), the crawler worker renders plain
  crawl pages on a running Lightpanda 1.0+ first, and re-renders in Chrome
  when Lightpanda fails, times out, meets a bot challenge or returns a page
  with almost no text. `/scrape` (screenshots, actions, mobile, stealth)
  stays on Chrome. In a 46-URL benchmark at 8 pages at once, Lightpanda
  rendered every page in 7 to 11 s against 38 to 58 s for Chrome, with
  about a tenth of the memory, and handed 5 pages to Chrome.
  `scrapix-crawler` gains the `browser-lightpanda` feature
  (`LightpandaRenderer`, enabled by the worker's `browser` feature) and the
  `lightpanda_vs_chrome` benchmark example.

- **Automated releases.** `scripts/prepare-release.sh` bumps the workspace
  version in `Cargo.toml` and `Cargo.lock` and the contract versions
  (`info.version` of `contracts/openapi.json` and
  `contracts/openapi.engine.json`, and `info(version)` in
  `bins/scrapix-api/src/openapi.rs`), and folds `[Unreleased]` into a dated
  section of this file, in one idempotent step. The "Prepare release"
  workflow runs it and opens the `chore(release): vX.Y.Z` PR; merging it tags
  the merge commit and runs `release.yml` (GitHub release with this file's
  notes, role images `ghcr.io/qdequele/scrapix-<role>:vX.Y.Z`, linux/amd64),
  which notifies `meilisearch/lab` (`scrapix-released`) when the
  `LAB_DISPATCH_TOKEN` secret is set. A new CI job, `Version sync`, fails
  when the version copies disagree.

### Changed

- The vendored `lab-events.schema.json` follows the Lab's copy, which adds
  `sync.health_changed`, an event only Connect sends. Nothing Scrapix sends
  changes. The drift check (`just check-contracts`, CI's "Lab contract
  drift") compares with the Lab's `main` again instead of a pinned commit.
- **`/map` treats `example.com` and `www.example.com` as one site.** A map
  of `example.com` whose sitemap lists `www.example.com` URLs dropped them
  all and returned only the start URL; URLs and links on either host are
  now kept. When `robots.txt` redirects to the other host (or to https),
  the sitemaps are looked up there, and when the host does not answer at
  all the other one is tried once (SCR-91).
- **`/map` of a URL with a path lists that section first.** The URLs under
  the folder of the start URL come before the rest of the site, so `limit`
  keeps them. Nothing is filtered out.
- **A `robots.txt` that cannot be fetched no longer stops sitemap
  discovery** (the usual locations are tried, robots.txt is given 10 s), and
  an HTML page served with a 200 in place of a sitemap is skipped instead of
  being read as an empty sitemap. A gzipped sitemap is refused past 50 MB
  once decompressed.

- **A site paced by the adaptive delay is crawled at the rate that delay
  allows, whatever the dispatch period.** The frontier granted a domain one
  URL per dispatcher pass, and only once a full delay had passed since the
  last one, so the time between a request becoming due and the pass that
  sent it was lost: a 25 ms delay with a pass every 33 ms gave 30 pages/s
  instead of 40. The politeness stores now keep a schedule per domain and
  give that time back: a late pass sends the URLs it is owed in one call.
  The credit is 100 ms (`DOMAIN_SPACING_CREDIT_MS`, `0` restores the old
  spacing), so such a site gets at most `1 + 100 / delay` requests at once
  (5 at the 25 ms floor), never more than its free in-flight slots, and
  never more than `1 / delay` on average. Explicit delays are unchanged: a
  job's `per_domain_delay_ms` or `requests_per_second`, a robots
  `Crawl-delay`, `default_crawl_delay_ms` and any delay of 1 s or more stay
  a strict floor on the gap between two requests. A `Retry-After` pause
  banks no credit, and a 429 or an error drops it (SCR-90). Measured end to
  end on a local stack: a single site goes from 26 to 37 pages/s (24 with
  the credit at `0`), against a ceiling of 40 at the 25 ms floor.

- **Kafka producers no longer wait 20 ms before sending.** Every publish
  stage awaits its delivery report, so the old `linger.ms=20` added about
  20 ms to each one (about 40 ms per page in the crawler, one linger per
  frontier dispatch pass). The default is now `0`: on a local Redpanda an
  awaited send takes 0.12 ms instead of 22 ms, and sustained throughput is
  unchanged because batches fill by size. End to end, a crawl of 20 sites
  in one job runs at about 84 pages/s with `0` and 65 with `20`; a single
  site is paced by politeness and does not change. The new `KAFKA_LINGER_MS`
  (integer, 0 to 1000) sets it for every producer; an invalid value refuses
  to start.

- **The binaries can be built with mimalloc.** A new cargo feature,
  `mimalloc`, on each binary crate, off by default (`--features mimalloc`).
  On the parser benchmarks in a Linux container it is 3 to 4% faster on HTML
  parsing and 8 to 10% faster on Markdown conversion and the full parse
  pipeline. It is not the default because a full crawl is not faster with
  it (84 pages/s with and without, 20 sites in one job, macOS arm64) and
  the content worker's peak memory doubles (about 230 MB against 105 MB).

- **Markdown conversion is up to a third faster, with the same output.**
  The tags dropped from a page are found in one scan instead of one regex
  pass per tag, the Markdown cleanup skips the patterns that cannot match,
  and links on ordinary lines are resolved without the regex engine. On the
  parser benches: 29 to 37% less time for the crawl's conversion, 12 to 20%
  for `html_to_markdown`. The Markdown is byte-identical: the previous
  implementation is kept as a test reference and compared on 1,750 pages.

- **robots.txt costs one connection and one request per new origin.** The
  crawler worker fetches robots.txt through the page fetcher's DNS cache
  and connection pool, and the first URLs of an origin share a single
  robots.txt fetch instead of each fetching it. The body is read up to
  500 KiB (the rest is ignored, cut at a line end), and the cache drops
  expired entries and keeps at most 100,000 origins. What robots.txt
  allows, its TTL, `Crawl-delay` and the SSRF checks are unchanged. The
  request now also carries the fetcher's `Accept-Language` header.

- **The engine asks the Lab once per credential, not once per request.**
  When a cached Lab answer expired (every 30 s for a busy API key), every
  request in flight for that key called the Lab at the same time.
  Concurrent requests for the same key now share one Lab call, and a key in
  use is refreshed in the background from 80% of its `cache_ttl`. The
  guarantees are unchanged: a revoked key works for at most `cache_ttl`,
  answers are served stale for at most 5 minutes while the Lab is down, and
  `cache_ttl` 0 answers are fetched by every request. `/scrape`, `/map` and
  `/search` also record their usage event in one database round trip
  instead of three.

- **The crawler publishes a page's messages together.** Each message
  waited about 20 ms for its delivery report while the page held a worker
  slot, so a page with 100 links took about 2 s to publish. A page, its
  links (256 at a time) and its fetch feedback are now sent together, and
  sitemap entries 256 at a time. `PageCrawled` is still published after the
  page and its links (SCR-89).

- **A crawler worker publishes a link once per job.** Links repeated on
  every page (navigation, sidebar, footer) were sent to the frontier from
  each page and refused there as duplicates. A worker now skips the links
  it already sent for the job, so `links_published` and
  `UrlsDiscovered.count` are the links actually sent. A skipped link is
  sent again after 10 to 20 minutes, or by another worker; the frontier
  still decides what is a duplicate.

- **The frontier dispatches every running job concurrently.** One pass
  used to handle the jobs one after another, each waiting for its batch's
  sends, so ten single-site jobs shared about 40 URLs/s. A pass now runs up
  to 32 jobs at once (never the same job twice), and a batch asks for the
  politeness slots of up to 32 domains at once. After a grant, the domain's
  other URLs in the batch are parked without asking the politeness store
  again. Paused jobs and jobs leased by another instance are checked every
  200 ms, idle running jobs every 100 ms, instead of every 20 ms tick.
  Politeness rules and defaults are unchanged.

- **The content worker publishes page outcomes concurrently.**
  `DocumentIndexed`, `DocumentSkipped` and `DocumentFailed` go out with up
  to 256 sends in flight, each page acked when its own event is delivered.
  One awaited send per page capped a worker near 45 pages/s and delayed job
  completion. Outcome events of different pages can arrive out of order.

- **The content worker parses a page once, off the async runtime.** The
  job's schema options, custom selectors and block splitting reuse the
  parser's DOM, Markdown is converted only when the page's features keep
  it, and the parse runs on blocking threads (one per core). Language
  detection reads the first 8 KiB of the content. The crawler worker parses
  pages over 32 KiB for links on blocking threads too, and URL pattern
  matching no longer allocates on each call.

- **Meilisearch flushes are faster and isolated per tenant.** The periodic
  flush runs every `FLUSH_INTERVAL_MS` (new, content worker, default
  `1000`; it was a fixed 5 s) and per storage, so a slow or unreachable
  Meilisearch only delays its own tenant. A document request is cut at
  `BATCH_SIZE` documents or 20 MiB, whichever comes first, and a request
  refused for its size (413) is split in two and retried instead of failing
  every document in it. A storage idle for 10 minutes is dropped from
  memory.

- **Browser renders skip images, fonts, audio and video.** The Chrome
  renderer's `block_images`, `block_fonts` and `block_stylesheets` options
  were never applied; they now are, with a new `block_media`. The crawler
  worker and the API (`/scrape`, `/map` with `render_js`) block images,
  fonts and media. A render with a screenshot or page actions loads
  everything, and stylesheets always load. Page setup before navigation is
  sent in one batch instead of one CDP round trip after the other.

- **The API's browser pool is configurable, and `/map` no longer starves
  it.** `API_BROWSER_CONCURRENCY` (new, default `5`) sets how many pages
  the API's browser renders at once. `/map` with `render_js` runs at most
  the pool minus a reserve for `/scrape` (a fifth of it, at least one
  page) instead of 50 renders queued on 5 pages, and its 30 s render
  timeout starts when the render gets its page.

- **`/scrape` fails faster on a page that is down.** A page answering 429
  or 5xx is fetched twice (one retry) instead of four times with 3.5 s of
  backoff, in `/scrape`, `/batch/scrape` and `/extract`. `timeout_ms` now
  bounds the whole fetch for requests with `headers` or `cookies` too: a
  slower page is a `timeout` (504), where it used to be reported as
  `fetch_error` (502) after every attempt.

- **`/scrape` does its HTML work once, off the async runtime.** The page is
  parsed once instead of once per format, Markdown is converted once when
  `markdown` and `content` are both requested, and the stage runs on
  blocking threads. Responses are unchanged.

- **`/scrape` requests with `headers` reuse the shared HTTP client**
  (connection pool, DNS cache) instead of building two clients per request.
  They no longer keep a cookie store, so a cookie set along a redirect
  chain is not sent back on the next hop. Requests with `cookies` or a
  `Cookie` header keep their own client and cookie store.

- **Responses are gzipped.** Bodies of 1 KB and more are compressed when
  the client sends `Accept-Encoding: gzip`, `/metrics` included. Event
  streams and WebSockets are not.

- **`/batch/scrape` and `/extract` scrape on separate tasks**, so pages
  keep being fetched while finished results are stored. **`/search` uses
  one pooled client with timeouts**: a Meilisearch that does not answer
  within 30 s (5 s to connect) is a `timeout` (504) instead of a request
  that never returns. **`/map` with `depth`** fetches the start page while
  it reads the sitemaps.

- **Single-site crawls up to about 10× faster: the per-domain delay
  adapts to the site.** It used to be a fixed 250 ms floor
  (`DOMAIN_DELAY_MS`), capping one site at about 4 pages/s; a job could
  only raise it. It now starts at `DOMAIN_DELAY_MS` and, after each
  successful fetch, moves halfway toward the fetch time divided by
  `CONCURRENT_PER_DOMAIN` (dropping at most ×0.9 per success), down to the
  new `MIN_DOMAIN_DELAY_MS` (default `25`). A site answering in 200 ms
  reaches about 40 pages/s, the ceiling the 20 ms `DISPATCH_INTERVAL_MS`
  also sets (one URL per domain per dispatch). A site that slows down gets
  a longer delay, even above `DOMAIN_DELAY_MS`. 429s, `Retry-After`, error
  streaks and robots.txt `Crawl-delay` still slow it down as before.
  `CONCURRENT_PER_DOMAIN` defaults to `8` (was `4`). Set
  `MIN_DOMAIN_DELAY_MS` to `DOMAIN_DELAY_MS` to never go below the old
  delay. The crawler reports the fetch time in `FetchFeedback`
  (`fetch_ms`); feedback from older crawlers keeps the old behavior.

- **A job's `rate_limit.per_domain_delay_ms` defaults to `0`** (was `100`):
  the adaptive delay applies unless the job sets one, and an explicit value
  is still a floor. As a side effect, `rate_limit.default_crawl_delay_ms`
  now applies to jobs that set no delay or rate, as documented; the
  implicit `100` used to switch it off.

- **The frontier sends URLs to the crawlers concurrently.** It used to
  wait for each URL's bus send (producer linger plus broker ack) before
  the next, capping one frontier at about 45 URLs/s across every job.
  Politeness slots are still taken one URL at a time, but a batch's sends
  now go out together (about 19,000 sends/s measured on a local Redpanda).
  A graceful shutdown still sends the URLs already granted a slot and puts
  the rest back; a failed or abandoned send puts its URL back first, then
  frees its slot (skipped after the shutdown hard stop: the slot expires).

- The OpenAPI `info.version` of `contracts/openapi.json` and
  `contracts/openapi.engine.json` (and the `/openapi.json` the engine serves)
  is now the crate version, `0.3.0`; it was a fixed `0.1.0`. The Lab
  re-vendors `contracts/openapi.json` for this.
- `benches/Cargo.toml` takes the workspace version.
- **`/map` is much faster.** Each page is fetched once at most (with
  `depth > 0`, a page was fetched once for its title and again for its
  links), and only its `<head>` is kept and parsed when its links are not
  followed. Pages run from one queue instead of depth by depth, so one slow
  page no longer holds up its level. Concurrency starts at 32, grows to 100
  while the site keeps up and halves on `429`/`503`/timeouts (it was a fixed
  50). A page fetched only for its title gets 8 s and no retry (it was 30 s
  and 3 retries); a page whose links are followed keeps 30 s. On a local
  site with 2% of pages taking 20 s, a depth-2 map went from 60 s (cut by
  the deadline) to 20 s, and a depth-3 map found 5,000 URLs in 21 s instead
  of 931 in 60 s. Sitemaps, and the children of a sitemap index, are fetched 8 at
  a time (for crawls and `/extract` globs too), and `/map` stops reading
  them at about twice its `limit` instead of 100,000 URLs.

### Fixed

- **A team viewer could cancel, pause and resume the team's jobs.** On the
  hosted engine, a viewer's session or OAuth connection (the Lab's
  introspection `role: "viewer"`) was refused the product calls (`/scrape`,
  `/crawl*`, `/map`, …), but not `DELETE /job/{id}` (cancel or purge),
  `POST /job/{id}/pause` or `/resume`. The role is now enforced in the auth
  middleware for every guarded route: a viewer gets 403 `forbidden` on any
  method that is not a read (`GET`), before the handler runs, so a new route
  is covered without a check of its own. Reads (jobs, status, results,
  events, WebSockets, diagnostics, analytics) are unchanged. API keys,
  service calls and the standalone engine carry no role and are unaffected,
  and so are `member`, `admin`, `owner` and any role the engine does not
  know. The 403 is documented on the 13 write operations in
  `contracts/openapi.json` (and the SDKs' generated types) and
  `contracts/openapi.engine.json`.

- **Pages of Tailwind sites lost their main content.** Content extraction
  matched its non-content class names (`menu`, `nav`, `ad`, …) anywhere in
  a `class` attribute, so `<main class="group-data-[menu=opened]/body:hidden">`
  was dropped as a menu, and `shadow-md`, `loading` or `address` as ads. The
  page's `content` fell back to whatever was left, often only its skip links
  ("Skip to main content"), and with near-duplicate detection on, every such
  page was skipped as a copy of the first: a crawl of nous-larochelle.fr
  indexed 36 of its 700 pages. Class names are now matched word by word
  (`ad-banner`, `main-nav`, `navbar` still are), Tailwind variants
  (`md:hidden`) are ignored, and the element chosen as the content
  (`<main>`, `<article>`) is never dropped for its own classes. A short
  `<main>` is kept rather than the whole body. Hidden elements (`hidden`,
  `aria-hidden="true"`, `display: none`, the `hidden` / `d-none` / `sr-only`
  classes unless a responsive variant shows them) are left out, and blocks
  are set apart in the text (`About The hotel…`, not `AboutThe hotel…`).

- **`POST /crawl/suggest` from a language root kept one language.**
  Suggested from `https://site/en` on a site also in `/fr` and `/de`, the
  config only crawled `/en/**`. The crawl now covers every language (a
  warning says so), and the profile's new `base_path` gives the path the
  crawl stays under (`/` here).

- **Sitemaps with images or videos lost their pages.** In a sitemap whose
  `<url>` entries carry an `<image:image>` or `<video:video>` (every Shopify
  store, among others), the image's `<image:loc>` replaced the page's
  `<loc>`: crawls and `/map` got the images' CDN URLs instead of the product
  pages. Only the `<url>`'s own `<loc>`, `<lastmod>`, `<changefreq>` and
  `<priority>` are read now, and the same for `<sitemap>` entries of an
  index.

- **Microdata extraction** (`/scrape` `schema.microdata`, crawled
  documents). An item inside another item without `itemprop` is read as
  its own item (an `Article` in a `<body>` marked as `WebPage` was lost),
  `itemref` is followed, `itemprop="name headline"` sets both properties,
  `content` is read on any element, `itemid` is returned as `@id`, text
  values have their whitespace collapsed, and `convert_dates` applies. The
  work on one page is bounded (nesting depth, `itemref` loops).

- **Page text that looks like deeply nested Markdown links no longer
  crashes the process.** Resolving links recursed once per link nested in a
  link text, so a 160 KB page repeating `[![a](b)` overflowed the stack and
  aborted the content worker (or the API on `/scrape`), which then got the
  page again. The nesting is followed 32 levels deep; past that the text of
  a link is kept as it is.

- **A page too large to publish fails instead of stalling its job.** A
  document between about 7.5 and 10 MB is over the 10 MiB message limit
  once base64-encoded, and so is HTML that grows past it when escaped. Its
  send failed every time, the message was never acknowledged and the job
  ended `FailStalled`. Such a page is now a failed page (`page too large to
  publish`) and the crawl goes on.

- **`exclude_selectors` removes every matched element.** An element whose
  HTML was not written the way a parser serializes it (unquoted attributes,
  unclosed tags, tables without `<tbody>`) was silently kept. The page is
  also parsed once instead of once per selector.

- **A crashed scrape no longer hangs its batch or extract job.** The URL
  gets an `internal_error` result and the job finishes.

- **Re-crawling an index failed on sites that send `ETag` or
  `Last-Modified`.** On an `update` crawl, an unchanged page answered `304`
  and its links were never followed: a second crawl of books.toscrape.com
  failed with "No page could be crawled (0 failures)", and on other sites
  changed pages below an unchanged one were never reached. The crawl history
  now keeps each page's links, and a `304` page publishes them again; a
  crawl whose pages are all unchanged completes. The first re-crawl after
  this release fetches pages in full once, to store their links, and so
  does the first re-crawl after a config's link filters (include/exclude,
  `allowed_domains`) change, so widened patterns find their new pages.
- **A start URL that redirected crawled one page.** The include pattern
  generated from a start URL with a path used it as typed, so after
  `https://meilisearch.com/docs` redirected to `www.`, every link was
  filtered out. The generated patterns accept `http`/`https` and the host
  with or without `www.`, and drop a trailing page name (`/index.html`). A
  root start URL listed next to start URLs with a path now crawls its host;
  its links were all filtered out.
- **One page was crawled twice under two spellings.** Start URLs and sitemap
  entries skipped the normalization links get, so `/post/` from a sitemap
  and `/post` from a link were two pages, each counted against `max_pages`
  and billed. A redirect target is also recorded as seen, so a page reached
  by a redirect and by a link is fetched once. A page known only from a
  sitemap, listed with a trailing `/` on a server that answers both forms
  without redirecting, is now indexed under the form without it: on an
  `update` crawl the old copy stays until a `replace` crawl.
- **Redirects bypassed the crawl's scope.** A link that redirected to
  another host, outside the include/exclude patterns or to a path
  robots.txt disallows was fetched and indexed. It is now skipped with the
  reason (start URLs may still redirect anywhere).
- **`<base href>` was ignored** when resolving links, in crawls and in
  `/map`.
- **Sitemap discovery in crawls forced `https` and dropped the port**, so
  http-only sites and sites on a non-default port got no sitemap. (`/map`
  was fixed earlier.)
- **Pages blocked by robots.txt and unsupported content types were
  failures.** They are now skipped pages with the reason (`page_skipped`),
  not `errors`, so the console no longer lists them under failed pages.

- **`block_split` dropped `custom` and `schema`.** Custom selectors and
  JSON-LD were extracted onto the page, but only the block documents were
  indexed, and they carried neither: a crawl of the Meilisearch docs with
  `schema` on indexed 241 blocks and no `schema`. Every block now carries
  them, like `metadata`. Block documents also get unique ids when a page
  repeats a heading `id` (the later block overwrote the earlier one) or has
  an empty one.
- **`custom_selectors` kept only the first match.** `".breadcrumb li"` gave
  `"Home"` and dropped the rest, and a list of selectors was run as one CSS
  selector (`".a, .b"`), so it gave the first match in page order. A
  selector now returns every match (a string for one, an array for
  several), a list combines the matches of all its selectors in list order,
  an invalid selector in a list is skipped instead of failing the field, and
  an element without text (`<meta>`) gives its `content` attribute. A field
  that matches several elements is now an array where it was a string:
  update anything that sorts on it or expects a string.
- **A `replace` crawl reported the whole index's document count as its
  own.** After its cleanup, `pages_indexed` was overwritten with the index's
  `numberOfDocuments`, documents of other crawls sharing the index included
  (a 1-page blog crawl reported 20). It keeps the job's own count and only
  lowers it when Meilisearch holds fewer of the job's documents. The "index
  may be incomplete" warning only counts document tasks that failed since
  the job started (it counted every failure the index ever had).
- **`meilisearch.primary_key` other than `uid` emptied the index.** Crawled
  documents only carry `uid`, so Meilisearch refused every batch after the
  job had reported the pages indexed. Any other value is now a `400`.
- **`documents_sent` counted pages.** With `block_split` it was 14 for 241
  documents written. It now counts documents, as documented; the
  `page_indexed` webhook and the `DocumentIndexed` event carry `documents`
  (events from older workers count 1).
- **`index_only` and the features' `include_pages` / `exclude_pages` matched
  the URL before redirects**, not the URL the page is indexed under.
- **Block titles carried zero-width characters** (`… - ​How it works`
  on Mintlify sites). Headings drop U+200B–U+200D, U+2060 and U+FEFF.
- **With `ENABLE_DEDUP`, near-duplicates were remembered across jobs**, so a
  page that moved to a new URL was skipped as a copy of its old one (and a
  `replace` crawl then deleted the old one). Detection is now per job.
- **Crawled `content` was not plain text.** Headings, list items and code
  kept markdown markers (`# Herman Melville - Moby-Dick`). `/scrape`'s
  `content` with `only_main_content: false` was the page's markdown; it is
  plain text too.
- **Markdown links stayed relative.** Crawled and scraped `markdown` had
  `[Login](/login)`; links and images now resolve against the page's
  `<base href>` or URL. A link without an `href` (`<a class="tag">`) is kept
  as its text instead of `[change]()`.

- **The link-local URL block now applies on Lightpanda.** Lightpanda 1.0
  only accepts the newer `Network.setBlockedURLs` form (`urlPatterns`), so
  the block (169.254.0.0/16, fe80::/10, the cloud metadata endpoints) failed
  on every Lightpanda render and logged `Could not block link-local URLs on
  the page`. The Lightpanda renderer now sends that form. The target and
  final-URL checks, and Lightpanda's `--block-private-networks`, were in
  place meanwhile.

- **`/map` ran past its 60 s limit.** The link-following levels never
  checked it, and fetches kept running after it. Sitemap discovery now
  counts toward it too, and pending fetches are cancelled when it is hit.
- **`/map` resolved relative links against the map's URL**, not the page
  they were on: `href="intro"` on `/docs/` became `/intro`.
- **Sitemap discovery dropped the port** of the site's URL, so it found no
  sitemap on a site served on a non-default port.
- **Replace crawls sharing an index deleted each other's documents.** After a
  `"index_strategy": "replace"` crawl, every document of the index not
  indexed by that job was deleted (`_crawl_job_id != <job>`). Two saved
  configs writing to one index (a blog crawl and a docs crawl) wiped each
  other every day. Documents now carry `_crawl_scope`, an id of the crawl's
  `start_urls` (scheme, `www.` and a trailing `/` ignored), and the cleanup
  only deletes `_crawl_scope = <this crawl> AND _crawl_job_id != <job>`.
  Documents indexed before this release have no `_crawl_scope`; the cleanup
  deletes those only when their `url` lies under one of the crawl's start
  URLs. `_crawl_scope` is made filterable like `_crawl_job_id` (also by the
  cleanup itself on an index that lacks it), and a failed cleanup task now
  fails the job instead of passing silently.
- **A `*` at the start of a URL pattern matched nothing.** A single `*`
  does not cross `/`, and every URL starts with `scheme://host`, so
  `*/blog/*` excluded every link and a crawl with that `include` never left
  its start page. A leading `*` now matches like `**` (as a trailing one
  already did).
- **`http://` and `https://` of one page were crawled and indexed twice.**
  The frontier now treats both schemes of a URL as one page; a redirect from
  `https` to `http` on the same host keeps the `https` URL (some sites behind
  a TLS proxy redirect `https://h/x` to `http://h/x/`, so every page of an
  `https` crawl was indexed as `http`); and a same-host `http://` link on an
  `https` page is followed as `https`.
- **Browser crawls indexed almost nothing.** The renderer took the content
  type and status of whatever request CDP reported for the navigation, which
  was often one of the page's subresources (`text/css`, `font/woff2`), so the
  content worker skipped the page as "unsupported content type". A
  `crawler_type: browser` crawl of quotes.toscrape.com crawled 4 pages and
  indexed 0. Only the document's own response counts now, and without one
  the page's `document.contentType` is used.
- **URL patterns that mix `**` and `*`.** After a `**`, a `*` was compared
  literally, so `**/page/*`, `**/login*`, `**/*.pdf` and `**?lang=*` (the
  last two from the docs) never matched: an `index_only` of `**/page/*`
  indexed nothing and an `exclude` of `**/login*` excluded nothing. Patterns
  are now matched as globs over the whole URL (`**` crosses `/`, `*` does
  not). A trailing `*` still matches like `**`. A pattern that ends in a
  literal must now end the URL: `https://a.com/*/feed` no longer takes
  `https://a.com/news/feeds`. This applies to `include`, `exclude`,
  `index_only`, the features' `include_pages` / `exclude_pages` and
  `/extract` globs.
- **`/scrape` custom `headers` with a browser.** With `render_js`, `mobile`,
  `actions` or a screenshot, the headers were not sent; they are now, minus
  the same hop-by-hop headers the HTTP path blocks. `/batch/scrape` and
  `/extract` follow.
- **`/scrape` `timeout_ms` with a browser.** It only bounded the HTTP fetch; a
  rendered page could take as long as it liked. It now bounds the render too
  (`timeout`, 504), with `actions` keeping their 30 s budget on top, and the
  page is still closed.
- **Crawl `markdown` was plain text.** The content worker converted
  readability's text output, so `markdown` repeated `content`. It is now
  built from the page's main content HTML, with headings, links, lists and
  tables, like `/scrape`.
- **Crawled titles** collapse whitespace (`Poetry | Books to Scrape`, was
  `Poetry | \n     Books to Scrape`).
- **Why a crawled page was not indexed.** The content worker's
  `document_skipped` and `document_failed` events are now kept in the job's
  event history (`GET /job/{id}/events/history`) as `page_skipped` (with the
  reason) and `page_failed`.

- The spec types a selector's `default` (`/scrape` and `/batch/scrape`
  `extract`) and `schema.json_ld` as any JSON value instead of an object, so
  clients that validate against it (the Lab's MCP tools) accept
  `"default": "none"` or a number, as the engine always did. The SDKs follow:
  `unknown` in TypeScript (was `Record<string, never>`), `Any` in Python.
- `/scrape` and `/batch/scrape` `ai.summary` / `ai.extract` run whatever the
  requested `formats`: without `markdown` or `content` they used to do
  nothing and return "could not be generated".
- `/scrape` `timeout_ms` bounds the default fetch (`timeout` error, 504). It
  only applied with custom `headers` or `cookies`.
- `metadata` comes from the whole page even with `include_selectors` (the
  title was `null` when they dropped `<head>`), and ignores the `itemprop`
  metas of microdata items: `keywords` was the last quote's tags on
  quotes.toscrape.com.
- A document's fallback title keeps a dot followed by digits:
  `arxiv.org/pdf/1706.03762` is titled `1706.03762`, not `1706`.
- `schema` items carry `@type` once (it was serialized twice).
- An `extract` selector's `attribute` field is read by the `text`, `first`
  and `list` modes (`{"mode": "list", "attribute": "src"}`), as documented;
  it was ignored.
- `/extract` globs without a slash before `*` (`/learn*`) include their
  prefix page (`/learn`).
- Docs: the request format is `rawhtml` (the response field `raw_html`),
  `blocks` items show their real fields, and the `extract` examples use
  `mode`, not `type`.
- `contracts/openapi.json` catches up with the engine: `features.documents`
  (`DocumentsConfig`) and `features.ocr` (`OcrConfig`), `pdf.max_pages`, and
  `pdf.extract_links`, which follows links inside PDFs (the spec still called it
  a no-op). The Lab re-vendors it, so its MCP crawl tools gain these options.
- `POST /scrape` with no `formats` returns `markdown`, `content` and `metadata`;
  the spec (both contracts) and the API reference said "all".
- The crawl docs no longer mark `index_uid` and `meilisearch` as required: the
  index name is derived from the first start URL, and behind the Meilisearch Lab
  a crawl without `meilisearch` writes to the team's default instance. They
  document `index_strategy` instead of the legacy `replace_index`.

[Unreleased]: https://github.com/qdequele/scrapix/compare/v0.7.1...HEAD
[0.7.1]: https://github.com/qdequele/scrapix/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/qdequele/scrapix/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/qdequele/scrapix/compare/v0.5.0...v0.6.0

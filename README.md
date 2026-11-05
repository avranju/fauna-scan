# Fauna Scan

Fauna Scan is a Linux Rust service that discovers Hikvision cameras, searches
NVR picture metadata, downloads new JPEGs into a backend-neutral durable state
(SQLite or PostgreSQL), and classifies them through one or more
OpenAI-compatible vision API endpoints.

## Optional local fauna-presence filter

A local SystemOne decision model can filter candidates before the existing
vision classifier. It estimates the probability of an **actual animal** (wild
or domestic), rather than identifying species or locating animals. Only a
probability **strictly greater than** the configured threshold proceeds to the
unchanged vision pipeline; equality is rejected.

```toml
[classifier.decision]
enabled = true
endpoint = "http://127.0.0.1:8080/v1/systemone" # complete request URL
model = "your-local-decision-model"
threshold = 0.6
request_timeout_seconds = 30
# Optional: override the fauna-presence question for future prompt refinement.
# prompt = "Does this image contain at least one actual visible animal?"
```

Omit this table or set `enabled = false` to restore vision-only processing.
The client uses the sample SystemOne protocol: `model`, `state`, a JPEG data
URL in `images`, and a `questions.wildlife` question of type `noul`. It requires
`answers.wildlife.noul` to be a finite number in `[0, 1]`. HTTP failures,
timeouts, and malformed responses schedule processing retries with the existing
classifier backoff and retry limit. Exhausted retries become `failed`, **not**
a rejection, and retain the image. The processing lease is renewed during the
decision call. Vision quota reserved by the existing claim mechanism is released
when no vision request is sent because of rejection or decision failure. Claims
still wait for available vision quota before evaluating the presence filter.

Migration 12 adds nullable `images.decision_json` and a `decision_rejected`
flag in both database backends. The JSON stores the latest successful decision's
probability, model, threshold, exact prompt, timestamps, and processing generation.
Passing decisions remain stored even if vision classification fails or succeeds.
Rejections use the existing `done` processing state with `decision_rejected = 1`
and **do not create a wildlife classification**. They are not independently
verified negative detections and are excluded from no-wildlife garbage collection.
The image list and detail APIs expose the filter outcome separately. In **Images →
Image filters → Presence filter**, choose **Rejected** to view skipped images
(`/images?range=all&decision_rejected=true`). Cards and table rows show **Skipped by
presence filter**, **Vision: skipped**, and the fauna probability/threshold rather
than implying classification is pending or that fauna absence was verified.
The **Not rejected** option also includes images that have not been evaluated;
it does not mean that the presence model accepted them. This filter uses the
current `decision_rejected` flag, so requeued images stop matching even while
retaining historical decision metadata. Historical records remain unchanged,
with null decision metadata, and are not automatically reprocessed.

To reevaluate rejected images, first change the model, threshold, or prompt in
your configuration (or disable the filter), then run:

```bash
fauna-scan --config config.toml reprocess-rejected                 # all retained rejections
fauna-scan --config config.toml reprocess-rejected --image-id 123  # one image
fauna-scan --config config.toml scan --once
```

Requeueing resets processing attempts, clears the current rejection flag, and
invalidates the old processing generation. The previous successful decision is
retained until a new successful decision replaces it; this is latest-result
storage, not a complete decision-history log. Disabling the filter preserves
that historical metadata while allowing vision classification. Images without
a retained local path are not requeued. Missing files discovered during scanning
follow the existing `missing` behavior. Rejected files are retained indefinitely
unless explicitly removed, so plan storage capacity accordingly.

## Privacy and security

Fauna Scan processes surveillance data. It persists camera metadata, NVR
image URLs, downloaded JPEGs, and classification results in its configured
database and output directory. When classification is enabled, each image sent
for classification is transmitted to the configured OpenAI-compatible endpoint.
When the optional decision filter is enabled, candidate JPEGs are also transmitted
to its configured endpoint; only passing candidates reach the vision endpoint.

Classifications include `bounding_boxes`: one image-relative box per visible
animal (including domestic animals), with `x_min`, `y_min`, `x_max`, and `y_max`
in the range `0.0` to `1.0`. The origin is the image's top-left corner. An
image without animals has an empty array. Validated boxes are stored in
`classifications.bounding_boxes_json` and included in `classification_json`;
the image detail API returns them as `classifications[].bounding_boxes`.
Historical classifications return `null` for boxes; new classifications with
no animals return `[]`. Existing `prompt_version` settings
should be changed to `wildlife-v2` for new classifications using this contract;
completed images are not automatically classified again.

Request `/api/v1/images/IMAGE_ID/content?draw-bounding-box=true` to draw the
newest classification's boxes on the returned JPEG. The original JPEG is
returned when there are no boxes. Set `[web].bounding_box_color` to a `#RRGGBB`
color (default `#FFFF00`, yellow) and `[web].bounding_box_width_pixels` to a
stroke width from 1 to 64 (default 3). These settings only affect rendered
responses; stored images are unchanged. Use
`[web].max_concurrent_bounding_box_renders` to limit simultaneous annotated
JPEG renders (1 to 16, default 2). Requests above the limit wait before the
image file is read.
Only configure providers and storage locations you trust, and ensure that your
use of camera footage complies with applicable consent, privacy, and retention
requirements.

The web interface and API require a database-backed login. Keep the listener on loopback,
as in the default configuration, or put it behind an authenticated TLS reverse
proxy. Protect the configuration and secret files, database, and image output
directory from unauthorized access.

## Data backend

Fauna Scan stores all durable state behind a backend-neutral abstraction.
The default backend is SQLite; PostgreSQL is available for deployments that
require a shared database server.

### SQLite (default)

SQLite stores state in a single file. The default path is
`${XDG_STATE_HOME:-$HOME/.local/state}/fauna-scan/fauna-scan.sqlite3`.  No
external server is required.

### PostgreSQL

PostgreSQL stores state in a remote database server. Configure the backend
with `config.postgres.example.toml` as a starting point.

#### Secure URL configuration

PostgreSQL credentials must never appear in logs, diagnostics, or committed
configuration files. Choose exactly one secure source:

| Source        | TOML field     | Example                                    |
|---------------|----------------|--------------------------------------------|
| Environment   | `url_env`      | `url_env = "FAUNA_SCAN_POSTGRES_URL"`      |
| File          | `url_file`     | `url_file = "/run/secrets/postgres_url"`   |
| Literal       | `url`          | Not recommended for production             |

The connection URL must use the `postgres` or `postgresql` scheme and include
a host and database name (e.g. `postgres://user@host:5432/fauna_scan`).

#### Backend switching

Switching between SQLite and PostgreSQL does **not** transfer existing data.
Each backend maintains its own independent state. When you change the backend,
Fauna Scan starts fresh on the selected backend. Back up the PostgreSQL
database directly (e.g. with `pg_dump`) instead of copying SQLite files.

Database migrations run automatically on first connect for the selected backend.
Always back up your database before upgrading.

## Install and release verification

Build the frontend with Node.js 22.12+ (Node.js 24 is used in Docker), then
build with the current stable Rust toolchain:

```bash
npm ci --prefix web
npm run format:check --prefix web
npm run build --prefix web
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --no-fail-fast
cargo build
cargo build --release
install -Dm755 target/release/fauna-scan ~/.local/bin/fauna-scan
```

Copy `config.example.toml` to `${XDG_CONFIG_HOME:-$HOME/.config}/fauna-scan/config.toml`.
Persistent state defaults to `${XDG_STATE_HOME:-$HOME/.local/state}/fauna-scan/`;
cache is conventionally `${XDG_CACHE_HOME:-$HOME/.cache}/fauna-scan/`. The image
output directory is explicit and may be outside state.

Replace every `/home/user` placeholder with the real home and NVR/classifier
values. Create empty secret files securely, then populate them with a secure editor (do
not place the values in shell history):

```bash
mkdir -p ~/.config/fauna-scan ~/.local/state/fauna-scan ~/Pictures/fauna-scan
install -m 600 /dev/null ~/.config/fauna-scan/nvr-password
install -m 600 /dev/null ~/.config/fauna-scan/classifier-api-key
${EDITOR:-vi} ~/.config/fauna-scan/nvr-password
${EDITOR:-vi} ~/.config/fauna-scan/classifier-api-key
```

Verify that the files remain private with `stat -c '%a %n'
~/.config/fauna-scan/nvr-password ~/.config/fauna-scan/classifier-api-key` (the
mode should be `600`).

For each password or API key choose exactly one literal, file, or environment
source. File secrets have one trailing newline removed. Do not put credentials
in URLs. `check-config` validates paths, timestamps, TLS policy, lease values,
and secret readability without contacting external services:

```bash
fauna-scan --config ~/.config/fauna-scan/config.toml check-config
```

Use `scheme = "https"` and leave invalid TLS certificates disabled unless the
operator explicitly understands the risk. `start_at` accepts RFC 3339 and is
converted to UTC. Playback URLs are rebased to the configured NVR origin by
default; if rebasing is disabled, use the explicit playback host allowlist.

### Capture-time filtering

To consider only images captured during a daily time window, configure an
optional `[nvr.search.capture_time_window]` table:

```toml
[nvr.search.capture_time_window]
start_time = "19:00"
end_time = "07:00"
utc_offset = "+05:30"
```

Times use 24-hour `HH:MM` notation and are evaluated using the explicit fixed
UTC offset for the NVR's clock (`Z` is also accepted). The start is inclusive,
the end is exclusive, and an end earlier than the start crosses midnight. Thus
this example accepts captures from 7 PM through 6:59:59 AM and ignores all
other search results before they are persisted or downloaded. Omit the table
to retain the existing behavior of accepting images at all times.
Classifier Basic authentication uses `username` plus `password_file`; API-key
and Basic authentication may be combined. Configure classifier servers with
one or more `[[classifier.endpoints]]` tables. Each endpoint requires
`base_url` and `model`, and runs one concurrent worker. Set an endpoint's
`enabled = false` to remove it from request rotation without removing its
configuration. Endpoint settings do not inherit from other endpoints;
credentials, timeouts, prompts, and generation settings are resolved
independently. Images are claimed atomically and distributed among enabled
workers. An empty endpoint list disables classification. On HTTP 429, Fauna
Scan durably cools down the affected provider quota group (when `rate_limit`
is configured) or otherwise that endpoint/model, honoring a numeric
`Retry-After` header when supplied and using the configured retry backoff as a
fallback. Other classifier endpoints continue to process work during that
cooldown.

## Commands

```bash
fauna-scan --config PATH run
fauna-scan --config PATH web
fauna-scan --config PATH discover
fauna-scan --config PATH download --once
fauna-scan --config PATH scan --once
fauna-scan --config PATH status
fauna-scan --config PATH users list
fauna-scan --config PATH users add "USER NAME" "PASSWORD"
fauna-scan --config PATH users remove "USER NAME"
fauna-scan --config PATH api-token create automation --expires-at 2027-01-01
fauna-scan --config PATH api-token create automation --no-expiry
fauna-scan --config PATH api-token list
fauna-scan --config PATH api-token revoke automation
fauna-scan --config PATH check-config
fauna-scan --log-level debug --config PATH run
fauna-scan --help
fauna-scan --version
```

Set `[web].enabled = true` to serve the interface and API with `run` at the
configured address (the example uses `http://127.0.0.1:8787`). Open that address
in a browser to sign in, then access Overview, Images, Scan activity, and About. The `web` command
serves the same interface against the durable database without starting workers.
The production HTML, CSS, and JavaScript are embedded in the Rust executable;
rebuild the frontend **before** rebuilding Rust whenever frontend source changes.
`just build` and `just release` do this automatically, as does the Docker build.
A Rust-only build without frontend assets still provides the API and explains
how to build the missing interface.

Use the search icon in the top right to search the entire image archive. Searches
match text within species names, model summaries and structured descriptions
(including uncertainties), classification history, and camera names. Results
open in the image explorer with gallery/table views, pagination, and shareable
URLs. Refine results with time, camera, and image filters. Matching is
case-insensitive for ASCII text and treats `%`, `_`, and `!` literally.

Web authentication is mandatory for all pages, APIs (including health), images,
clips, and live events. The login page and its static assets are public. Create
the first user with `fauna-scan --config PATH users add "USER NAME" "PASSWORD"`
before signing in. There are no default users, registration, or automatic
credential provisioning. `users list` prints only user names; `users add`
rejects duplicates; `users remove` deletes the user and all their sessions.
All authenticated users can access all pages. User names are case sensitive;
spaces are preserved. Passwords are never trimmed or silently truncated.

Both SQLite and PostgreSQL have a `users(username, password_hash)` table.
Passwords use Argon2id v19 with 19 MiB of memory, two iterations, one lane,
and an independently generated random salt. The stored PHC string contains the
algorithm, parameters, salt, and hash, following the
[OWASP password-storage guidance](https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html).
For manual database provisioning, insert a compatible Argon2id PHC string into
`password_hash`; inserting plaintext will never authenticate. The CLI generates
these hashes for you. To change a password with the CLI, remove the user and add
them again. Updating `password_hash` directly also invalidates existing sessions.
The positional password argument can appear in shell history and process listings.

Sessions use a random 256-bit token in a host-only `HttpOnly`, `SameSite=Lax`
cookie; only its SHA-256 digest is stored in `web_sessions`. Sessions survive
server restarts. `[web].session_expiry_seconds = 0` (default) means no server-side
expiry. A positive value sets a fixed lifetime for newly issued sessions, in
seconds; renewing the cookie does not extend that lifetime. Signing out revokes
the current session. An indefinitely valid session gets a persistent cookie
renewed on each authenticated request, with a 400-day lifetime. Browsers impose
their own retention limits ([Chrome caps cookies at 400 days](https://developer.chrome.com/blog/cookie-max-age-expires/)),
so a cookie can still disappear after prolonged inactivity or clearing browser
data. A literal forever cookie is not supported by browsers.

For remote access, serve through HTTPS and set `[web].secure_cookie = true`
to prevent the browser from sending the session token over HTTP. The default
`false` supports local HTTP access; proxy headers do not override it. Login
attempts are throttled, password verification concurrency and request size are
bounded, and errors do not reveal whether a user exists. Authenticated responses
are marked `private, no-store`. Unsafe API requests require the
`X-Fauna-Scan-Request: 1` header for CSRF protection; no cross-origin allowance
is provided. The web interface sends it automatically. API clients must log in
using `POST /api/v1/auth/login` with JSON `{"username":"...","password":"..."}`
and that header, then retain the returned cookie. `GET /api/v1/auth/session`
reports the signed-in user; `POST /api/v1/auth/logout` revokes their session.
The `sqlite-to-pg` utility preserves users, sessions, and API tokens when migrating backend.

### API tokens for automation

Create a named bearer token on the server using the same configuration/database
as the web service. Choose either a future expiry or explicitly opt out of expiry:

```bash
fauna-scan --config PATH api-token create image-script --expires-at 2027-01-01T00:00:00Z
# Or create a token with no expiry:
fauna-scan --config PATH api-token create image-script --no-expiry
```

The examples are alternatives: active token names must be unique. Expiry accepts
RFC 3339 with an explicit timezone, or `YYYY-MM-DD` meaning **00:00 UTC at the
start of that date**. Past expiry dates and missing/conflicting expiry options
are rejected. The secret is printed as a single line to stdout only after the
database write succeeds; command logs go to stderr. Save it immediately in your
automation's secret store: it cannot be displayed or recovered later.

Tokens contain 256 random bits and an `fs_api_` prefix. Only the SHA-256 hash,
management name, and optional expiry timestamp are persisted, in both SQLite
and PostgreSQL. Tokens are independent of web users and their passwords; they
grant access to **all API operations**, including writes. There are currently
no permission scopes. Treat a token as a credential and send it over HTTPS in
the Authorization header, never in a query parameter:

```bash
# FAUNA_API_TOKEN comes from your secret store.
curl --fail \
  --header "Authorization: Bearer ${FAUNA_API_TOKEN}" \
  --output 108662.jpg \
  'https://fauna.nerdworks.dev/api/v1/images/108662/content?draw-bounding-box=true'
```

Each protected `/api/` request checks the stored hash and expiry. An invalid,
expired, revoked, malformed, or duplicate Authorization header returns `401`
without falling back to browser cookies. Valid bearer requests do not need
`X-Fauna-Scan-Request: 1` and do not create or change browser session cookies.
Browser pages continue to require a cookie login. The public login endpoint
still requires username/password and the CSRF header; a token cannot be
exchanged for a browser session. `GET /api/v1/auth/session` returns
`{"api_token":"image-script"}` for a bearer client. Browser logout is for
cookie sessions and returns `403` for a bearer client; revoke tokens with the CLI:

```bash
fauna-scan --config PATH api-token list
fauna-scan --config PATH api-token revoke image-script
```

Listing shows names and expiry dates (or `never`), including expired tokens,
without secrets or hashes. Revocation deletes the stored hash and takes effect
on the next request without a server restart. A request already authorized,
including an open event stream, is not interrupted. A revoked name can be reused
to issue a fresh token; its previous secret remains invalid.

Images supports shareable UTC time/camera filters, gallery/table views, species,
confidence, model/prompt, lifecycle, text and local-file filters, and signed keyset
pagination. Image detail preserves classification provenance and older results,
provides zoom/pan controls and bounding-box overlays, and resolves NVR recordings
only when **Find recording** is selected. This prepares a bounded MP4 for the
embedded player and **Download video** using server-side FFmpeg and the existing
`[nvr]` username/password secret. Credentials are never returned to the browser
or included in FFmpeg logs. Use the raw NVR password in the configuration; the
adapter URL-encodes it when authenticating RTSP.

`[web].rtsp_port` defaults to 554, independently of the NVR ISAPI HTTP port.
The returned RTSP URL uses the requested pre/post-roll times rather than the
entire storage segment. Browser clips require FFmpeg with `libx264` and AAC
support (included in the Docker image). For native installations, install FFmpeg
and optionally set `[web].ffmpeg_path`. Set `clips_enabled = false` to disable
preparation. Availability is detected at web-server startup.

MP4 clips are transcoded to H.264/AAC, with video scaled to at most 1920 pixels
wide, so H.265 and other NVR codecs can play in browsers. Preparation is limited
to `max_concurrent_clip_encodes` jobs (default 1, allowed 1–4), two codec threads,
the configured maximum duration, a wall-clock timeout, and 64 MiB per clip.
At most eight prepared clips are retained in private temporary directories,
expire after 15 minutes, and support HTTP byte ranges for seeking. A fresh
preparation is required after expiry or server restart. A capture near a gap or
recording boundary may have a shorter clip if the NVR lacks the full interval.

`POST /api/v1/images/{id}/clip?pre_roll_seconds=10&post_roll_seconds=20`
prepares a clip and returns temporary `playback_url` and `download_url` values.
Playback and download share the same prepared MP4.

Live pages use SSE invalidations with polling fallback and retain their last
successful data during connection failures. Continuous downloader/scanner workers
persist heartbeats every five seconds. Databases without heartbeat metadata show
unknown pipeline health; expired leases and stale heartbeats never count as active.
Current pipeline state covers all dates/cameras, while summary cards and activity
queues use the selected capture interval.

For frontend development, run the backend in one terminal and Vite in another:

```bash
fauna-scan --config PATH web
npm ci --prefix web
npm run dev --prefix web
```

Vite proxies `/api` to `http://127.0.0.1:8787`; set `FAUNA_API_URL` to override that
address. `npm test --prefix web` builds production assets and runs Chromium
workflows, responsive checks, and Axe accessibility checks. It uses
`/usr/bin/chromium` when available, `CHROMIUM_PATH` when supplied, or Playwright's
installed Chromium otherwise (`cd web && npx playwright install chromium`).
`npm run format --prefix web` applies Prettier plus the project's required blank
lines after imports, between functions, and between interface blocks;
`npm run format:check --prefix web` checks both rules.

The default listener is loopback-only. Keep it on loopback or place it behind a
TLS reverse proxy with `[web].secure_cookie = true`. The service authenticates
browser users with cookies and API clients with cookies or bearer tokens.
Thumbnail rendering shares the configured render semaphore with
bounding-box overlays, limits decoding to 32 MP/128 MiB, and maintains a bounded
64 MiB / 512-entry memory cache. Local-file filtering checks actual safe filesystem
presence; sparsely matching pages may offer another batch to scan.

`run` supervises downloader and scanner pipelines. `download --once` performs
currently due discovery/search/download work; `scan --once` drains eligible
classifications. Configuration and migration errors stop startup. Temporary
network or classifier failures remain durable for retry, and expired leases are
recovered on restart. Completed downloads are not redownloaded, even if their
local file is later deleted.

### Image retention and garbage collection

Fauna Scan automatically garbage collects locally downloaded images that have
been classified as not containing wildlife. Only images whose classification
processing has completed and that contain no wildlife-positive classification
are eligible. Images with any wildlife-positive classification are preserved
indefinitely.

Retention is controlled by `general.non_wildlife_image_retention_days` in the
configuration file (default: `4`). An image is eligible for collection when
its `capture_start_at` is strictly older than the cutoff (current time minus
retention), its processing status is `done`, and it has at least one
`contains_wildlife = false` classification with no `contains_wildlife = true`
classification. Collection runs as part of every scanner pass, including
`scan --once`.

When an eligible image is collected, its local file is removed and the
`local_path` in the database is cleared to `NULL`. The image row, all
classification records, download status, and completion timestamps are
preserved in SQLite. Collected images remain available as
metadata/classification records through the API but no longer expose content
or thumbnail URLs. The `downloaded` status is unchanged, preserving the
guarantee that collected files are not redownloaded.

## Docker Compose deployment

The Compose deployment pulls `ghcr.io/avranju/fauna-scan:latest` from
the registry. Log in first if the registry requires authentication, then prepare
the container-specific configuration and secret files:

```bash
docker login ghcr.io
cp config.docker.example.toml config.toml
mkdir -p secrets
install -m 600 /dev/null secrets/nvr-password
install -m 600 /dev/null secrets/classifier-api-key
${EDITOR:-vi} config.toml
${EDITOR:-vi} secrets/nvr-password
${EDITOR:-vi} secrets/classifier-api-key
docker compose config
docker compose pull
docker compose up -d
docker compose logs -f fauna-scan
```

With the example Compose configuration, the API is available only on the
Docker host at `http://127.0.0.1:8787`.

The read-only container needs writable temporary storage for video clips.
The Compose example mounts a 1 GiB tmpfs at `/tmp`; include this mount in
custom deployments too. Prepared clips disappear when the container restarts.

Set `[database].path` (SQLite) or `[database].url_env` (PostgreSQL) and
`general.output_directory` to the container paths already used by
`config.docker.example.toml`. Compose persists those paths in the
`fauna-scan-state` and `fauna-scan-images` named volumes. Classifier and
NVR hostnames must be reachable from the container; `localhost` inside the
container refers to Fauna Scan itself.

To deploy a newly published image, run `docker compose pull` followed by
`docker compose up -d`. Compose stops the old container with a 30-second grace
period and reuses the persistent volumes.

## User systemd service

The repository's `fauna-scan.service` is a user-level example. Its
`ProtectHome=read-only` setting means the database and image directory must be
listed in `ReadWritePaths`; adjust those directives to exactly match the
configured paths before installation. For PostgreSQL deployments, no local
database path is needed, but the output directory and any secret files must
still be accessible. Install and manage it with:

```bash
mkdir -p ~/.config/systemd/user
cp fauna-scan.service ~/.config/systemd/user/
systemd-analyze --user verify ~/.config/systemd/user/fauna-scan.service
systemctl --user daemon-reload
systemctl --user enable --now fauna-scan.service
systemctl --user status fauna-scan.service
journalctl --user -u fauna-scan.service -f
systemctl --user restart fauna-scan.service
systemctl --user stop fauna-scan.service
```

The service uses `Restart=on-failure`, a 30-second stop timeout, and logs to
the user journal. A restart reopens/migrates the same SQLite database, resumes
cursors and pending work, and uses uniqueness plus durable statuses to avoid
duplicate downloads or classifications. Stop sends SIGTERM; the service
should log orderly downloader/scanner termination. Enable lingering or ensure a
user manager/login session is available if it must run without an interactive
login.

## Status, upgrades, and troubleshooting

Use `status` for grouped download and processing counts and inspect the journal
for discovery, completed windows, retries, downloads, classifications, and
shutdown details. If startup fails, run `check-config`, verify secret file
permissions and NVR reachability, and confirm the database/output parents are
writable. With hardening enabled, check that every database and output path is
covered by `ReadWritePaths`.

Before an upgrade, stop the service, install the new binary, and start it
again. Migrations run automatically for the selected backend and failures are
reported rather than ignored; retain a backup of the state database
(SQLite file or `pg_dump` for PostgreSQL). The acceptance evidence for this
release is in `docs/acceptance-checklist.md`.

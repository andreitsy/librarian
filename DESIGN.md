# Librarian — Architecture & System Design

**Librarian** is a fast, lightweight, self-hosted web book library and reader built in **Rust**, designed to read any existing **Calibre** library in the browser through **Mozilla PDF.js** (and native browser PDF tabs), standalone or behind a reverse proxy / Tailscale Serve.

---

## 1. Design Goals & Format Strategy

### Supported Calibre Book Formats

| Format | Reader Strategy |
| --- | --- |
| **PDF** | Stream directly via HTTP `Range` (`206 Partial Content`) |
| **DJVU** | Convert on demand via `ddjvu` → cached PDF in `/data/pdf-cache` |
| **EPUB** | Convert on demand via `mutool convert` → cached PDF in `/data/pdf-cache` |
| **FB2** | Convert on demand via `mutool convert` → cached PDF in `/data/pdf-cache` |
| **PS** | Convert on demand via `ps2pdf` → cached PDF in `/data/pdf-cache` |
| **Other (DOC / MOBI / etc.)** | Direct original-file download |

### Core Architectural Principles

1. **Strictly Read-Only Calibre Access (Sync-Folder Safe)**
   - Calibre libraries often live inside cloud-synced folders (Syncthing, Nextcloud, Dropbox, etc.) where concurrent SQLite writes cause sync conflicts.
   - Librarian mounts `CALIBRE_DIR` as **`:ro`** in Docker and opens `metadata.db` strictly in read-only immutable mode (`SQLITE_OPEN_READ_ONLY` / `immutable=1`) so it **never** creates `-wal`, `-shm`, or journal files in the library folder.
2. **Unified Standard PDF Viewer Experience**
   - Every readable format resolves to a standard PDF endpoint (`/books/{id}/file.pdf`).
   - Primary reader embeds **Mozilla PDF.js Full Viewer (`viewer.html`)** — providing text selection, `Ctrl+F` search with highlights, TOC/outline sidebar, page thumbnails, zoom modes, two-page odd/even book spread, rotation, print, and dark/sepia reading modes — plus **automatic page progress sync** across laptop, tablet, and phone.
   - A 1-click **"Open in Native Tab"** button opens `/books/{id}/file.pdf#page={current_page}` directly in Chrome/Firefox's built-in PDF engine whenever raw native tab viewing is preferred.
3. **Pure Rust SSR + HTMX (Zero Node/TypeScript Build Step)**
   - Backend and UI rendering live in a single compiled Rust binary (`axum` + `askama` compile-time templates + `htmx` for instant partial updates on search, tag/format filters, favorites, and conversion progress).
   - Plain vanilla JavaScript (`static/js/reader.js`) bridges `PDFViewerApplication.eventBus` events (`pagesloaded`, `pagechanging`, `scalechanging`) to auto-save reading state and manage bookmarks.
4. **Fully Parametrized & Portable**
   - Zero hardcoded host paths, container paths, or fixed ports: every path (`CALIBRE_DIR`, `CALIBRE_METADATA_DB`, `DATA_DIR`, `STATE_DB_PATH`, `PDF_CACHE_DIR`, `COVER_CACHE_DIR`, `STATIC_DIR`, `PDFJS_DIR`), network interface (`LIBRARIAN_BIND_IP` / `--host`), host/container/Tailscale port (`LIBRARIAN_PORT` / `--port`, `LIBRARIAN_CONTAINER_PORT`, `TAILSCALE_PORT`), URL subpath (`BASE_PATH`), and converter binary/limit is configurable via **CLI flags → environment variables → `.env` → portable defaults**.
   - By default, binds to `127.0.0.1:${LIBRARIAN_PORT:-8085}` and optionally publishes via `tailscale serve --bg --https=${TAILSCALE_PORT} http://127.0.0.1:${LIBRARIAN_PORT}`, while remaining usable on any other directory, port, LAN bind IP, or reverse-proxy subpath.
   - Exposes `/healthz` and `/api/status` (book counts, library mount readability, cache size, active conversions) for external health monitoring and dashboards.

---

## 2. High-Level Architecture

```mermaid
flowchart LR
    subgraph Host["Host Machine"]
        TS["Reverse Proxy / Tailscale Serve\nhttps://your-host:8085"]
        MON["Health Monitor / Dashboard\n(polls /api/status + /healthz)"]
        CAL[("CALIBRE_DIR\nmetadata.db + books (:ro)")]
        DATA[("DATA_DIR (:rw)\nstate.db + pdf-cache/ + cover-cache/")]
    end

    subgraph Container["Docker Container: librarian (127.0.0.1:8085)"]
        AX["Axum HTTP Server (Rust)"]
        CAT["In-Memory Catalog Index\n(auto-reloads on metadata.db mtime)"]
        STATE["SQLite State Store\n(WAL mode: progress, bookmarks, favorites)"]
        STREAM["Async HTTP Range Streamer\n(206 Partial Content + ETag)"]
        CONV["Single-Flight PDF Converter\n(ddjvu / mutool / ps2pdf)"]
        UI["Askama SSR + HTMX\n+ Mozilla PDF.js Viewer"]
    end

    TS --> AX
    MON --> AX
    AX --> CAT
    CAT -. "read-only SQLite" .-> CAL
    AX --> STATE
    STATE <--> DATA
    AX --> STREAM
    STREAM -. "direct PDF" .-> CAL
    STREAM -. "cached PDF" .-> DATA
    AX --> CONV
    CONV -. "read source" .-> CAL
    CONV --> DATA
    AX --> UI
```

---

## 3. Data Model & Storage Layout

### 3.1 Read-Only Source: Calibre Catalog (`CatalogIndex`)

Scaling cleanly to 50,000+ books in <50 MB RAM, Librarian loads normalized metadata from `metadata.db` into an `Arc<RwLock<CatalogSnapshot>>` in memory:

- **Tables read from `metadata.db`**:
  - `books` (`id`, `title`, `sort`, `pubdate`, `series_index`, `author_sort`, `path`, `uuid`, `has_cover`, `last_modified`)
  - `authors` via `books_authors_link`
  - `tags` via `books_tags_link`
  - `series` via `books_series_link`
  - `languages` via `books_languages_link`
  - `publishers` via `books_publishers_link`
  - `ratings` via `books_ratings_link`
  - `comments` (`text` HTML description, sanitized for display)
  - `identifiers` (`isbn`, `doi`, `arxiv`, etc.)
  - `data` (`format`, `name`, `uncompressed_size`)
- **On-disk path resolution** (verified against live library):
  - Book file: `{CALIBRE_DIR}/{book.path}/{data.name}.{data.format.to_lowercase()}`
  - Cover image: `{CALIBRE_DIR}/{book.path}/cover.jpg`
- **Live Hot-Reload**:
  - A pre-query `stat()` check throttled to `CATALOG_REFRESH_SECS` (default 5 seconds) compares `(mtime, size)` of `metadata.db`. When desktop Calibre or a sync client updates the library, `CatalogSnapshot` reloads atomically in <10 ms with zero downtime.
- **Fast Search**:
  - Case-folded, Unicode-normalized (Cyrillic + Latin) search tokens across `title`, `authors`, `tags`, `series`, `identifiers`, and `formats`, enabling sub-millisecond HTMX live search (`hx-get="/books" hx-trigger="input changed delay:150ms"`).

### 3.2 Writable App State: `/data/state.db` (SQLite, WAL mode)

Keyed by `book_id` (plus `book_uuid` stored alongside so records can reconcile even if a book ID ever shifts):

```sql
CREATE TABLE IF NOT EXISTS reading_progress (
    book_id       INTEGER PRIMARY KEY,
    book_uuid     TEXT NOT NULL,
    current_page  INTEGER NOT NULL DEFAULT 1,
    total_pages   INTEGER,
    zoom          TEXT DEFAULT 'page-width',
    is_finished   INTEGER NOT NULL DEFAULT 0,
    updated_at    TEXT NOT NULL -- RFC3339 UTC
);

CREATE TABLE IF NOT EXISTS bookmarks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    book_id       INTEGER NOT NULL,
    page          INTEGER NOT NULL,
    label         TEXT NOT NULL DEFAULT '',
    created_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_book ON bookmarks(book_id, page);

CREATE TABLE IF NOT EXISTS favorites (
    book_id       INTEGER PRIMARY KEY,
    created_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS pdf_cache (
    book_id       INTEGER PRIMARY KEY,
    source_format TEXT NOT NULL,
    source_mtime  INTEGER NOT NULL,
    source_size   INTEGER NOT NULL,
    cache_relpath TEXT NOT NULL,
    pdf_size      INTEGER NOT NULL,
    created_at    TEXT NOT NULL
);
```

### 3.3 Disk Cache Directories (`/data`)

```text
/data/
├── state.db              # Reading progress, bookmarks, favorites, cache index
├── pdf-cache/            # Converted non-PDF books: {book_id}.pdf
└── cover-cache/          # Extracted page-1 cover thumbnails when Calibre cover.jpg is missing
```

- **Cache invalidation**: If the source DJVU/EPUB/FB2 file's `(mtime, size)` changes in Calibre, the cached PDF is regenerated automatically.
- **Optional cache eviction**: Configurable `MAX_PDF_CACHE_GIB` (default `10` GiB) using LRU eviction based on last access time.

---

## 4. Non-PDF → PDF Conversion Pipeline

When a user opens `/read/{id}`:

1. **Native PDF exists** (`PDF` in `book.formats`):
   - Reader loads immediately; `/books/{id}/file.pdf` streams the original PDF directly from `/calibre/...`.
2. **Cached converted PDF exists** (and matches source `mtime` + `size`):
   - Reader loads immediately; `/books/{id}/file.pdf` streams `/data/pdf-cache/{id}.pdf`.
3. **Needs conversion** (`DJVU` > `EPUB` > `FB2` > `PS` priority order):
   - `/read/{id}` renders a clean HTMX conversion interstitial ("Converting to PDF…") that polls `GET /read/{id}/status` every 1s and auto-transitions into the PDF.js reader as soon as conversion finishes.
   - **Single-flight deduplication**: A shared job map (`Mutex<HashMap<BookId, ConversionState>>`) ensures concurrent requests for the same book share one conversion subprocess, guarded by a global semaphore (`MAX_CONCURRENT_CONVERSIONS=2`) so host CPU/RAM stay bounded.
   - **Atomic output**: Subprocess writes to `/data/pdf-cache/.tmp-{id}.pdf` and atomically `rename()`s to `/data/pdf-cache/{id}.pdf` on exit code `0`.

| Format | Converter Command inside Container | Package (`debian:bookworm-slim`) |
| --- | --- | --- |
| `DJVU` | `ddjvu -format=pdf -quality=85 <in.djvu> <out.pdf>` | `djvulibre-bin` |
| `EPUB` | `mutool convert -F pdf -o <out.pdf> <in.epub>` | `mupdf-tools` |
| `FB2` | `mutool convert -F pdf -o <out.pdf> <in.fb2>` | `mupdf-tools` |
| `PS` | `ps2pdf <in.ps> <out.pdf>` | `ghostscript` |

*(Font packages `fonts-dejavu-core`, `fonts-liberation2`, and `fonts-noto-core` are installed in the runtime image so Cyrillic, Latin, and math glyphs in EPUB/FB2 render cleanly.)*

---

## 5. HTTP Routes & API Surface

### Web UI Routes (Askama SSR + HTMX)

| Method & Path | Description |
| --- | --- |
| `GET /` | Home library view: **Continue Reading** strip + searchable/filterable book grid |
| `GET /books` | Full or HTMX-partial book grid (`?q=`, `?tag=`, `?author=`, `?series=`, `?format=`, `?status=reading\|finished\|favorites`, `?sort=recent\|title\|author\|added`, `?page=`) |
| `GET /books/{id}` | Book detail drawer/page: metadata, description, tags, series link, formats, bookmarks, Read & Download buttons |
| `GET /authors`, `/tags`, `/series` | Browse facets with book counts |
| `GET /read/{id}` | Reader shell embedding Mozilla PDF.js (`viewer.html?file=/books/{id}/file.pdf`) + top slim bar (Back to Library, Title, Bookmark button, Dark filter toggle, **Open Raw PDF Tab** link) |
| `GET /read/{id}/status` | HTMX polling fragment during first-time DJVU/EPUB/FB2 → PDF conversion |

### Media & Streaming Routes

| Method & Path | Description |
| --- | --- |
| `GET /books/{id}/file.pdf` | Full RFC 7233 `Range` (`206 Partial Content`, `Accept-Ranges: bytes`, `ETag`, `Content-Disposition: inline`) async file streaming (`tower_http::services::ServeFile` / custom range responder). Enables PDF.js linearized chunk loading without downloading an entire 100 MB textbook upfront. |
| `GET /books/{id}/cover` | Serves Calibre `cover.jpg` with `Cache-Control: public, max-age=86400`, cached page-1 thumbnail, or a crisp deterministic SVG book cover if none exists. |
| `GET /books/{id}/download/{fmt}` | Downloads original file (`PDF`, `DJVU`, `EPUB`, `FB2`, `MOBI`, `DOC`, `PS`) with clean filename. |

### JSON / HTMX State & Ops Endpoints

| Method & Path | Description |
| --- | --- |
| `PUT /api/books/{id}/progress` | Upsert `{ current_page, total_pages, zoom, is_finished }` (called debounced from `reader.js` on page turn) |
| `POST /api/books/{id}/bookmarks` | Add bookmark `{ page, label }`; `DELETE /api/bookmarks/{bookmark_id}` removes it |
| `POST /api/books/{id}/favorite` | Toggle favorite status (returns updated HTMX star button) |
| `GET /healthz` | Lightweight `200 OK` (`ok`) for Docker `HEALTHCHECK` and `start.sh` readiness loop |
| `GET /api/status` | Detailed JSON telemetry (`status`, `books_total`, `formats`, `in_progress_count`, `cached_pdfs`, `cache_bytes`, `calibre_readable`, `catalog_loaded_at`) |

---

## 6. Rust Crate Stack & Repository Layout

### Crate Selection (Minimal, Fast, Battle-Tested)

- `axum` (`0.8`) + `tokio` (`1`, multi-thread) — HTTP routing, extractors, async I/O
- `tower-http` (`0.6`) — `ServeDir`, `ServeFile` (native HTTP `Range` + `206` support!), `CompressionLayer`, `TraceLayer`
- `askama` (`0.12` / `0.13`) — Compile-time type-checked HTML templates (zero runtime template parsing overhead)
- `rusqlite` (`0.32`, `bundled`) — Bundled modern SQLite C library (no host `libsqlite3` mismatch; supports `SQLITE_OPEN_READ_ONLY` URI flags and `WAL` mode)
- `serde` + `serde_json` — API payloads & `/api/status` telemetry
- `tracing` + `tracing-subscriber` — Structured container logs (`docker logs librarian`)
- `anyhow` + `thiserror` — Clean error handling

### Directory Structure

```text
librarian/
├── Cargo.toml
├── Dockerfile              # Multi-stage build (rust:1-bookworm -> debian:bookworm-slim + PDF.js + converters)
├── docker-compose.yml      # Binds 127.0.0.1:${LIBRARIAN_PORT:-8085}:8080, mounts Calibre :ro and ./data :rw
├── .env.example            # Port, Calibre library path, UID/GID, cache limits
├── start.sh                # Standalone launcher + Tailscale Serve (:8085)
├── stop.sh                 # Stop container + remove Tailscale Serve route
├── DESIGN.md               # Architecture & system design specification
├── README.md               # Quickstart, configuration, and operations guide
├── src/
│   ├── main.rs             # CLI/env config, state initialization, graceful shutdown
│   ├── config.rs           # Environment variable config parser
│   ├── calibre.rs          # Read-only metadata.db loader, mtime watcher, search/filter engine
│   ├── state.rs            # Writable state.db (reading progress, bookmarks, favorites, cache index)
│   ├── converter.rs        # Single-flight async DJVU/EPUB/FB2/PS -> PDF conversion pipeline
│   ├── covers.rs           # Calibre cover.jpg resolver + deterministic SVG fallback / page-1 cache
│   └── routes/
│       ├── mod.rs          # Router assembly
│       ├── pages.rs        # Askama SSR + HTMX handlers (library, facets, details, reader shell)
│       ├── files.rs        # Range-capable PDF streamer, cover endpoint, original format downloads
│       └── api.rs          # Progress sync, bookmarks, favorites, /healthz, /api/status
├── templates/              # Askama HTML templates (base.html, index.html, partials/book_grid.html, reader.html, ...)
└── static/
    ├── css/app.css         # Clean responsive dark/light bookshelf & reader chrome
    ├── js/htmx.min.js      # Vendored HTMX (no external CDN dependency on tailnet/offline)
    ├── js/reader.js        # PDF.js eventBus integration (resume page, auto-save progress, bookmarks, dark mode)
    └── pdfjs/              # Official Mozilla PDF.js prebuilt viewer (populated in Docker build / scripts/fetch-pdfjs.sh)
```

*(Note: vendoring `htmx.min.js` and serving `pdfjs/` locally means Librarian makes **zero external CDN requests** — ideal for offline/tailnet use and privacy.)*

---

## 7. Configuration Model, Docker & Monitoring Integration

### 7.0 Configuration Precedence & Parametrization

All settings are resolved in strict precedence order:
1. **CLI flags** (`librarian --calibre-dir ... --port ...` and `./start.sh --calibre-dir ... --port ...`)
2. **Environment variables** (`CALIBRE_DIR`, `DATA_DIR`, `PDF_CACHE_DIR`, `COVER_CACHE_DIR`, `STATE_DB_PATH`, `STATIC_DIR`, `PDFJS_DIR`, `BIND_HOST`, `PORT`, `LIBRARIAN_BIND_IP`, `LIBRARIAN_PORT`, `BASE_PATH`, `USE_TAILSCALE`, `TAILSCALE_PORT`, `DDJVU_BIN`, `MUTOOL_BIN`, `PS2PDF_BIN`, etc.)
3. **`.env` file** (`--env-file` or `./.env`, loaded without clobbering existing environment variables)
4. **Portable defaults** (`./calibre`, `./data`, `127.0.0.1:8085` on host / `0.0.0.0:8080` inside container)

When `BASE_PATH` is set (e.g. `/books`), all application and static routes mount under `BASE_PATH` while `/healthz` remains available at both `/healthz` and `${BASE_PATH}/healthz` so container healthchecks work unchanged.

### 7.1 Container Security & Runtime Model

- **Bind address & ports**: `${LIBRARIAN_BIND_IP:-127.0.0.1}:${LIBRARIAN_PORT:-8085}:${LIBRARIAN_CONTAINER_PORT:-8080}` in `docker-compose.yml`.
- **Unprivileged execution**: Runs with `user: "${PUID}:${PGID}"` (`start.sh` auto-detects `$(id -u):$(id -g)` when unset) so any `CALIBRE_DIR` is readable without root inside the container.
- **Parametrized volumes**:
  - `${CALIBRE_DIR:-./calibre}:${CONTAINER_CALIBRE_DIR:-/calibre}:ro`
  - `${DATA_DIR:-./data}:${CONTAINER_DATA_DIR:-/data}`
  - `${PDF_CACHE_DIR:-${DATA_DIR:-./data}/pdf-cache}:${CONTAINER_PDF_CACHE_DIR:-/data/pdf-cache}`
  - `${COVER_CACHE_DIR:-${DATA_DIR:-./data}/cover-cache}:${CONTAINER_COVER_CACHE_DIR:-/data/cover-cache}`
- **Healthcheck**: `curl -fsS http://127.0.0.1:${LIBRARIAN_CONTAINER_PORT:-8080}/healthz || exit 1`.

### 7.2 Monitoring & Reverse-Proxy Integration

- **Health probe**: `GET /healthz` returns `200 OK` (`ok`) even when `BASE_PATH` is set.
- **Status telemetry**: `GET /api/status` returns JSON including `status` (`"running"` or `"degraded"`), `calibre_readable`, `books_total`, `formats`, `in_progress_count`, `favorites_count`, `cached_pdfs`, `cache_bytes`, `active_conversions`, and `pdfjs_available`.
- **Subpath proxying**: Set `BASE_PATH=/books` to serve the entire UI and API under a reverse-proxy prefix.

---

## 8. Phased Implementation Roadmap

1. **Milestone 1 — Core Catalog & Native PDF Reader**
   - Implement `calibre.rs` read-only `metadata.db` loader + `mtime` hot-reload + Unicode/Cyrillic search & filtering.
   - Implement Askama + HTMX library grid, facet filters (Author, Tag, Series, Format), book detail page, cover serving + SVG fallback.
   - Integrate official Mozilla PDF.js viewer (`scripts/fetch-pdfjs.sh` + `Dockerfile` layer), `/books/{id}/file.pdf` HTTP `Range` streaming, and "Open Raw PDF Tab" button.
2. **Milestone 2 — Reading Progress, Bookmarks & Favorites**
   - Implement `state.db` (`reading_progress`, `bookmarks`, `favorites`).
   - Build `static/js/reader.js` hook into `PDFViewerApplication.eventBus` to resume exact page/zoom, auto-save progress on page turns, toggle dark/sepia reader mode, and add/jump to bookmarks.
   - Add "Continue Reading" shelf at the top of `/`.
3. **Milestone 3 — On-Demand DJVU / EPUB / FB2 / PS → PDF Conversion**
   - Implement single-flight async `converter.rs` (`ddjvu`, `mutool convert`, `ps2pdf`) with `/data/pdf-cache` storage, `(mtime, size)` cache validation, and HTMX live conversion progress view.
4. **Milestone 4 — Docker Hardening & Deployment**
   - Finalize multi-stage `Dockerfile`, `docker-compose.yml`, `start.sh` / `stop.sh`, and verify against live Calibre libraries.

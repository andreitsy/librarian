# Librarian — Architecture & System Design

**Librarian** is a fast, lightweight, self-hosted web book library and reader built in **Rust**, designed to read any existing **Calibre** library in the browser through **Mozilla PDF.js** (and native browser PDF tabs), standalone or behind a reverse proxy / Tailscale Serve.

---

## 1. Design Goals & Format Strategy

### Supported Calibre Book Formats

| Format | Reader Strategy |
| --- | --- |
| **PDF** | Stream directly via HTTP `Range` (`206 Partial Content`) |
| **DJVU** | Convert on demand via `ddjvu` (preserving DjVu outlines via `djvused` + Ghostscript `pdfmark`) → cached PDF in `/data/pdf-cache` |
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
   - A 1-click **Raw PDF** button opens `/books/{id}/file.pdf#page={current_page}` directly in Chrome/Firefox's built-in PDF engine whenever raw native tab viewing is preferred.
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
        STATE["SQLite State Store\n(WAL mode: progress, bookmarks, notes, edited metadata, favorites)"]
        STREAM["Async HTTP Range Streamer\n(206 Partial Content)"]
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

### 3.1 Read-Only Source: Calibre Catalog (`CatalogSnapshot`)

Librarian loads normalized metadata from `metadata.db` into an `Arc<RwLock<CatalogSnapshot>>` in memory. In a test with 50,000 generated books, that took half a second and about 90 MiB:

- **Tables read from `metadata.db`**:
  - `books` (`id`, `title`, `sort`, `pubdate`, `series_index`, `author_sort`, `path`, `uuid`, `has_cover`)
  - `authors` via `books_authors_link`
  - `tags` via `books_tags_link`
  - `series` via `books_series_link`
  - `languages` via `books_languages_link`
  - `publishers` via `books_publishers_link`
  - `ratings` via `books_ratings_link`
  - `comments` (`text` HTML description, reduced to plain text)
  - `identifiers` (`isbn`, `doi`, `arxiv`, etc.)
  - `data` (`format`, `name`, `uncompressed_size`)
- **On-disk path resolution**:
  - Book file: `{CALIBRE_DIR}/{book.path}/{data.name}.{data.format.to_lowercase()}`
  - Cover image: `{CALIBRE_DIR}/{book.path}/cover.jpg`
- **Live Hot-Reload**:
  - A `stat()` before a query, at most every `CATALOG_REFRESH_SECS` (default 5) seconds, compares `(mtime, size)` of `metadata.db`. When desktop Calibre or a sync client has updated the library, a new `CatalogSnapshot` is loaded and replaces the old one in one step.
  - If the file can't be read, the last known books stay available, `/api/status` reports `degraded`, and the reason is logged once.
- **Metadata edited in Librarian**:
  - Edited fields are kept in `state.db` and laid over Calibre's values whenever a snapshot is loaded or a field is edited, so search, filters, lists, sorting and file names all use them. The snapshot also keeps Calibre's version of the edited books, for the form.
  - All other fields keep following Calibre, and so does a field that was set back to Calibre's value.
- **Search**:
  - Finds books that contain every word of the query, in any case (Cyrillic + Latin), in `title`, `authors`, `tags`, `series`, `publisher`, `identifiers`, or `formats`. Accents are not ignored. HTMX searches while you type; a request took about 10 ms with 50,000 books.

### 3.2 Writable App State: `/data/state.db` (SQLite, WAL mode, `synchronous = FULL`)

User data is keyed by `(book_id, book_uuid)` so a sync conflict or another library sharing the same `book_id` cannot attach notes, bookmarks, progress, favorites, metadata edits, or annotated copies to the wrong book. Schema upgrades run in numbered transactions via `PRAGMA user_version` in `src/state.rs`:

| Table | One row per | Holds |
| --- | --- | --- |
| `reading_progress` | `(book_id, book_uuid)` | Current page, number of pages, zoom, finished flag, time of the last change |
| `bookmarks` | bookmark | Book and its UUID, page, label, when it was added |
| `notes` | note | Book and its UUID, page (none for a note on the whole book), Markdown text, revision `version`, when it was written and changed |
| `metadata_overrides` | `(book_id, book_uuid, field)` | Edited field value as text, when it was edited |
| `favorites` | `(book_id, book_uuid)` | When it was added |
| `annotated_pdfs` | `(book_id, book_uuid)` | Format, modification time and size of the file that was annotated |
| `local_books` | book added to Librarian | UUID and metadata; its `book_id` starts at 1,000,000 |
| `local_book_formats` | `(book_id, format)` | Name and size of the file |
| `meta` | setting | `catalog_revision`, counted up when added books or edited metadata change, so that the server notices changes made by the CLI, and `last_local_book_id`, so that no ID is used twice |
| `pdf_cache` | converted book | Format, modification time and size of its source; name and size of the PDF; when it was last opened |

### 3.3 Disk Cache Directories (`/data`)

```text
/data/
├── state.db              # Reading progress, bookmarks, notes, edited metadata, favorites, cache index
├── books/                # Books added to Librarian: {book_id}/{name}.{format}, {book_id}/cover.jpg
├── annotated/            # Annotated copies of books: {book_id}-{uuid}.pdf
├── library-backups/      # Preserved library PDFs saved before non-prefix write-back (when enabled)
├── pdf-cache/            # Converted non-PDF books: {book_id}.pdf
└── cover-cache/          # Optional covers of your own: {book_id}.jpg (Librarian only reads them)
```

- **Cache invalidation**: If the source DJVU/EPUB/FB2 file's `(mtime, size)` changes in Calibre, the cached PDF is regenerated the next time the book is opened.
- **Cache eviction**: Above `MAX_PDF_CACHE_MIB` (default `10240`, `0` = unlimited), the PDFs that were not opened for the longest time are deleted.

---

### 3.4 Annotated Copies

Highlights, text, drawings and images added in the reader are saved into a copy of the PDF, `/data/annotated/{id}-{uuid}.pdf`. By default the library and `pdf-cache/` stay as they are. While a copy exists, `/books/{id}/file.pdf` serves it.

- **Saving** (`static/js/annotations.js`): PDF.js returns the file as it was opened, followed by a section with the changes. Only that section is uploaded, so annotating a 270 MB book sends a few kilobytes. This happens shortly after a change, on `Ctrl+S`, with the Save button, and when the tab is hidden. A drawing in progress waits until it is finished or saved explicitly. Every save also sends the book's UUID and is refused with `409` if that ID now belongs to another book. Very large PDFs (2 GiB+, where browsers cannot allocate a contiguous `Uint8Array` in `saveDocument()`) display a notice so reading and Notes still work without a retry loop.
- **Loading** (`static/js/loading.js`): PDF.js needs the whole book for a save, but never repeats a failed request. So the viewer's `fetch` is wrapped: when the connection is lost, it goes on where the answer broke off as soon as the server can be reached again.
- **Versions**: An upload names the version of the PDF it is based on (modification time and size). If another tab or device has saved in the meantime, or the book's own file was replaced, the server answers `409` and the reader asks which version to keep. If the book was only converted again, the reader uploads its whole PDF without asking. The answer to a save can get lost, so uploads also carry a random name for the tab and a number: the tab that saved last may go on from there.
- **Several devices**: When the reader is shown again, gets the focus or is back online, it checks whether there is a newer version, and loads that if nothing is unsaved.
- **Safety**: The new copy is written to a temporary file, flushed, synced to disk, checked, and renamed over the old one.
- **Caching**: The reader opens `file.pdf?v={version}`. That address gives exactly this version or `410 Gone`, so parts of two versions never mix and browsers may keep it for good. Without `v`, they have to ask every time.
- **Changed while loading**: If a book is replaced before the reader has all of it, the reader opens the new version. With unsaved annotations, it says first that they can't be saved.
- **Going back**: When the last annotation is removed, so is the copy. "Discard" on the book's page sends the copy's version and UUID so an outdated page cannot discard newer annotations. If the original has been replaced since, that page says so.
- **Optional write-back (`ANNOTATION_WRITE_BACK`, off by default)**: When enabled (with a writable library mount), the book's page offers to write the annotated copy back over the book's native PDF in the Calibre library. If the annotated copy starts byte-for-byte with the library's present PDF, the library PDF is atomically replaced and the copy is removed. Otherwise (for example, another device wrote back different annotations or the library file was replaced), a plain write-back is refused with `409`; confirming "Write Back & Keep Previous PDF" (`keep_previous=true`) first saves a synced backup of the library's present PDF in `/data/library-backups/` (downloadable from the book's page) before replacing the library PDF.

---

## 4. Non-PDF → PDF Conversion Pipeline

When a user opens `/read/{id}`:

1. **Annotated copy exists**:
   - Reader loads immediately; `/books/{id}/file.pdf` streams `/data/annotated/{id}-{uuid}.pdf`.
2. **Native PDF exists** (`PDF` in `book.formats`):
   - Reader loads immediately; `/books/{id}/file.pdf` streams the original PDF directly from `/calibre/...`.
3. **Cached converted PDF exists** (and matches source `mtime` + `size`):
   - Reader loads immediately; `/books/{id}/file.pdf` streams `/data/pdf-cache/{id}.pdf`.
4. **Needs conversion** (`DJVU` > `EPUB` > `FB2` > `PS` priority order):
   - `/read/{id}` renders a clean HTMX conversion interstitial ("Converting to PDF…") that polls `GET /read/{id}/status` every 1s and auto-transitions into the PDF.js reader as soon as conversion finishes.
   - **Single-flight deduplication**: A shared job map (`Mutex<HashMap<BookId, ConversionState>>`) ensures concurrent requests for the same book share one conversion subprocess, guarded by a global semaphore (`MAX_CONCURRENT_CONVERSIONS=2`) so host CPU/RAM stay bounded.
   - **Atomic output**: Subprocess writes into a folder of its own, `/data/pdf-cache/.tmp-{n}/`, and the PDF is atomically `rename()`d to `/data/pdf-cache/{id}.pdf` on exit code `0`. The folder is always deleted afterwards, or at the next start.
   - **DjVu outline preservation** (`src/djvu_outline.rs`): After `ddjvu` produces the PDF, Librarian extracts the DjVu file's native `NAVM` outline with `djvused -u -e print-outline` (and `djvused -u -e ls` when entries target page filenames) and injects UTF-16BE `pdfmark` bookmarks via Ghostscript (`gs -sDEVICE=pdfwrite -dPassThroughJPEGImages=true`). If `djvused` or `gs` is missing, times out, or fails, conversion falls back cleanly to the converted PDF without outlines.
   - **Time limit**: After `CONVERSION_TIMEOUT_SECS` (default `900`), the subprocess is stopped and the page offers to try again.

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
| `GET /books/{id}` | Book detail page: metadata, description, tags, series link, formats, bookmarks, Read & Download buttons |
| `GET /books/{id}/edit` | Form for the metadata of a book. `POST` saves edited fields (or returns `409` with the form again if an edited field changed elsewhere); `DELETE` goes back to Calibre's metadata |
| `POST /books/{id}/notes` | Add a note (`body`, `page`); returns its markup |
| `PUT /books/{id}/notes/{note_id}` | Change a note. `seen` names the version that was changed; `409` if there is a newer one |
| `DELETE /books/{id}/notes/{note_id}` | Delete a note. `seen` names the version shown; `409` if it was changed elsewhere |
| `GET /books/{id}/notes.md` | Notes and bookmarks as one Markdown file, with the book's title, authors, tags and series as front matter |
| `GET /authors`, `/tags`, `/series` | Browse facets with book counts |
| `GET /read/{id}` | Reader shell embedding Mozilla PDF.js (`viewer.html?file=/books/{id}/file.pdf`) + top slim bar (Back to Library, Title, Bookmark button, Dark filter toggle, **Raw PDF** link) |
| `GET /read/{id}/status` | HTMX polling fragment during first-time DJVU/EPUB/FB2 → PDF conversion |

Requests that would change something are refused if they come from another website (`Sec-Fetch-Site: cross-site`).

### Media & Streaming Routes

| Method & Path | Description |
| --- | --- |
| `GET /books/{id}/file.pdf` | The PDF that the book opens with, or the version `v`. Full RFC 7233 `Range` (`206 Partial Content`, `Accept-Ranges: bytes`, `Last-Modified`) async file streaming (`tower_http::services::ServeFile`), never compressed. PDF.js shows the first page without downloading an entire 100 MB textbook upfront. |
| `GET /books/{id}/annotated.pdf` | Downloads the annotated copy as "Title (annotated).pdf" |
| `GET /books/{id}/backups/{filename}` | Downloads a previous library PDF preserved before a non-prefix write-back |
| `GET /books/{id}/cover` | Serves Calibre `cover.jpg`, `{id}.jpg` from `COVER_CACHE_DIR`, both with `Cache-Control: public, max-age=86400`, or a crisp deterministic SVG book cover if none exists. That one shows the title and authors, so browsers ask for it every time. |
| `GET /books/{id}/download/{fmt}` | Downloads original file (`PDF`, `DJVU`, `EPUB`, `FB2`, `MOBI`, `DOC`, `PS`) with clean filename. |

### JSON / HTMX State & Ops Endpoints

| Method & Path | Description |
| --- | --- |
| `PUT /api/books/{id}/progress` | Upsert `{ current_page, total_pages, zoom, is_finished }` (called debounced from `reader.js` on page turn). Also accepts `POST`, for `sendBeacon`; `GET` reads it |
| `POST /api/books/{id}/finished` | Mark as finished or unfinished (returns the updated HTMX button) |
| `POST /api/books/{id}/bookmarks` | Add bookmark `{ page, label }`; `DELETE /api/bookmarks/{bookmark_id}` removes it |
| `POST /api/books/{id}/favorite` | Toggle favorite status (returns updated HTMX star button) |
| `PUT /api/books/{id}/annotated.pdf` | Save annotations: keep the first `offset` bytes of version `base` and append the body. `uuid`, `tab` and `number` check the book and tab. Answers with the new version, or `409` and the current one |
| `DELETE /api/books/{id}/annotated.pdf` | Discard the annotated copy (`v` and `uuid` must match the current copy, else `409`) |
| `POST /api/books/{id}/annotated.pdf/write-back` | Opt-in (`ANNOTATION_WRITE_BACK`): write the annotated copy back to the library PDF (`v`, `uuid`, optional `keep_previous=true`) |
| `GET /api/books/{id}/pdf-version` | The PDF that `/books/{id}/file.pdf` serves now: its `version`, whether it is `annotated`, and the `source` it was made from (format, modification time and size of the book's own file) |
| `GET /api/books`, `GET /api/books/{id}` | Search (`q`, `author`, `tag`, `series`, `format`, `status`, `sort`, `page`, `limit`), and everything about one book |
| `POST /api/books` | Add a book to `/data/books/`: the file is the request body, the metadata the query |
| `DELETE /api/books/{id}` | Remove an added book. `403` for Calibre's books, also for the next two |
| `POST /api/books/{id}/formats`, `PUT /api/books/{id}/cover` | Add or replace a file or the cover of an added book |
| `GET/PUT/DELETE /api/books/{id}/metadata` | Read, edit or reset the edited metadata |
| `GET/POST /api/books/{id}/convert` | State of the conversion, or start it (`force=true` converts again) |
| `GET/POST /api/books/{id}/notes`, `PUT/DELETE .../notes/{note_id}` | Notes as JSON. A change can send the `version` it is based on, and gets `409` if there is a newer one |
| `GET /api/authors`, `/api/tags`, `/api/series`, `/api/annotations` | Lists for the CLI |
| `PUT /api/books/{id}/favorite` | Set the favorite status to `{ favorite }` |
| `GET /healthz` | Lightweight `200 OK` (`ok`) for Docker `HEALTHCHECK` and `start.sh` readiness loop |
| `GET /api/status` | Detailed JSON telemetry (`status`, `books_total`, `formats`, `in_progress_count`, `cached_pdfs`, `cache_bytes`, `calibre_readable`, `catalog_loaded_at`) |

---

## 6. Rust Crate Stack & Repository Layout

### Crate Selection (Minimal, Fast, Battle-Tested)

- `axum` (`0.8`) + `tokio` (`1`, multi-thread) — HTTP routing, extractors, async I/O
- `tower-http` (`0.6`) — `ServeDir`, `ServeFile` (native HTTP `Range` + `206` support!), `CompressionLayer`, `TraceLayer`
- `askama` (`0.12`) — Compile-time type-checked HTML templates (zero runtime template parsing overhead)
- `rusqlite` (`0.32`, `bundled`) — Bundled modern SQLite C library (no host `libsqlite3` mismatch; supports `SQLITE_OPEN_READ_ONLY` URI flags and `WAL` mode)
- `http-body-util` — Reads uploads piece by piece
- `pulldown-cmark` (`0.13`) — Markdown in notes. HTML inside a note is shown as text
- `serde` + `serde_json` — API payloads & `/api/status` telemetry
- `tracing` + `tracing-subscriber` — Structured container logs (`docker logs librarian`)
- `anyhow` — Clean error handling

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
├── scripts/fetch-pdfjs.sh  # Downloads PDF.js for native runs
├── tests/fixtures/         # Helper programs used by the tests
├── src/
│   ├── main.rs             # CLI/env config, state initialization, graceful shutdown
│   ├── config.rs           # Environment variable config parser
│   ├── calibre.rs          # Read-only metadata.db loader, mtime watcher, search/filter engine
│   ├── state.rs            # Writable state.db (reading progress, bookmarks, favorites, cache index)
│   ├── local_books.rs      # Books added to Librarian, in DATA_DIR/books
│   ├── cli/                # Commands, on the files directly or over HTTP
│   ├── annotations.rs      # Annotated copies, and which PDF a book opens with
│   ├── converter.rs        # Single-flight async DJVU/EPUB/FB2/PS -> PDF conversion pipeline
│   ├── djvu_outline.rs     # DjVu NAVM outline S-expression parser and Ghostscript pdfmark renderer
│   ├── covers.rs           # Deterministic SVG cover for books without one
│   ├── metadata.rs         # Fields of a book that can be edited, as text
│   ├── markdown.rs         # Notes as safe HTML
│   ├── temp_files.rs       # Temporary files that never outlive their purpose
│   ├── time_util.rs        # Dates and sizes for display
│   ├── test_support.rs     # TestApp: the whole app on a small throwaway library
│   └── routes/
│       ├── mod.rs          # Router assembly
│       ├── pages.rs        # Askama SSR + HTMX handlers (library, facets, details, reader shell)
│       ├── annotations.rs  # Saving and discarding annotations
│       ├── metadata.rs     # Editing metadata
│       ├── notes.rs        # Adding, changing, deleting and exporting notes
│       ├── files.rs        # Range-capable PDF streamer, cover endpoint, original format downloads
│       └── api.rs          # Progress sync, bookmarks, favorites, /healthz, /api/status
├── templates/              # Askama HTML templates (base.html, index.html, partials/book_grid.html, reader.html, ...)
└── static/
    ├── css/app.css         # Clean responsive dark/light bookshelf & reader chrome
    ├── js/htmx.min.js      # Vendored HTMX (no external CDN dependency on tailnet/offline)
    ├── js/reader.js        # PDF.js eventBus integration (resume page, auto-save progress, bookmarks, dark mode)
    ├── js/loading.js       # Keeps a book loading after the connection was lost
    ├── js/annotations.js   # Saves what is highlighted, written and drawn in PDF.js
    ├── js/notes.js         # Warns before unsaved notes are lost
    ├── js/local-time.js    # Shows times in the reader's time zone
    └── pdfjs/              # Official Mozilla PDF.js prebuilt viewer (populated in Docker build / scripts/fetch-pdfjs.sh)
```

*(Note: vendoring `htmx.min.js` and serving `pdfjs/` locally means Librarian makes **zero external CDN requests** — ideal for offline/tailnet use and privacy.)*

---

## 7. Configuration Model, Docker & Monitoring Integration

### 7.0 Configuration Precedence & Parametrization

All settings are resolved in strict precedence order:
1. **CLI flags** (`librarian --calibre-dir ... --port ...` and `./start.sh --calibre-dir ... --port ...`)
2. **Environment variables** (`CALIBRE_DIR`, `DATA_DIR`, `PDF_CACHE_DIR`, `COVER_CACHE_DIR`, `STATE_DB_PATH`, `STATIC_DIR`, `PDFJS_DIR`, `BIND_HOST`, `PORT`, `LIBRARIAN_BIND_IP`, `LIBRARIAN_PORT`, `BASE_PATH`, `USE_TAILSCALE`, `TAILSCALE_PORT`, `DDJVU_BIN`, `MUTOOL_BIN`, `PS2PDF_BIN`, etc.)
3. **`.env` file** (`--env-file`, otherwise `./.env`, otherwise `~/.config/librarian/.env`), loaded by `start.sh` and `stop.sh` without clobbering existing environment variables. Docker Compose on its own only reads `./.env`, and the binary reads none
4. **Portable defaults** (`./calibre`, `./data`, `127.0.0.1:8085` on host / `0.0.0.0:8080` inside container)

When `BASE_PATH` is set (e.g. `/books`), all application and static routes mount under `BASE_PATH` while `/healthz` remains available at both `/healthz` and `${BASE_PATH}/healthz` so container healthchecks work unchanged.

### 7.1 Container Security & Runtime Model

- **Bind address & ports**: `${LIBRARIAN_BIND_IP:-127.0.0.1}:${LIBRARIAN_PORT:-8085}:${LIBRARIAN_CONTAINER_PORT:-8080}` in `docker-compose.yml`.
- **Unprivileged execution**: Runs with `user: "${PUID}:${PGID}"` (`start.sh` auto-detects `$(id -u):$(id -g)` when unset) so any `CALIBRE_DIR` is readable without root inside the container.
- **Parametrized volumes**:
  - `${CALIBRE_DIR:-./calibre}:${CONTAINER_CALIBRE_DIR:-/calibre}:ro`. If the library isn't there, such as on an unmounted drive, the container doesn't start: Docker would otherwise create an empty folder in its place.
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

Milestones 1–3 are done.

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

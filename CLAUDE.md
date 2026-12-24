# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Librarian is a self-hosted web library and PDF reader for an existing Calibre library, written in Rust (axum, askama, rusqlite) and run in Docker, usually behind Tailscale Serve.

## Project state

Milestones 1–3 are implemented:
- Read-only hot-reloading Calibre catalog (`src/calibre.rs`), Askama + HTMX library UI (`src/routes/pages.rs`, `templates/`), SVG cover fallback (`src/covers.rs`), Range-capable PDF streaming (`src/routes/files.rs`), and Mozilla PDF.js reader bridge (`static/js/reader.js`).
- Writable SQLite state store (`src/state.rs`) for reading progress, bookmarks, favorites, and LRU PDF cache tracking.
- Single-flight on-demand non-PDF → PDF converter (`src/converter.rs`) supporting `DJVU` (`ddjvu`, preserving DjVu outlines via `djvused` and `gs` in `src/djvu_outline.rs`), `EPUB`/`FB2` (`mutool`), and `PS` (`ps2pdf`).
- Annotations made in the reader, saved into copies of the books (`src/annotations.rs`, `static/js/annotations.js`).
- Markdown notes on books and pages (`src/routes/notes.rs`, `src/markdown.rs`).
- Editable metadata, laid over Calibre's (`src/metadata.rs`, `src/routes/metadata.rs`).
- Writable Librarian-managed local book store (`src/local_books.rs`, `DATA_DIR/books/<id>/`, `state.db` tables `local_books`/`local_book_formats`) merged into `CatalogSnapshot` without touching read-only Calibre.
- Full CLI (`src/cli/`) supporting direct local mode and remote HTTP mode (`--url` / `LIBRARIAN_URL`), backed by JSON REST endpoints under `/api/...` (`src/routes/api.rs`).
- `scripts/fetch-pdfjs.sh` downloads Mozilla PDF.js for native runs; `Dockerfile` bundles it automatically.

Note on configuration: bare `librarian` / `librarian serve` reads CLI flags and environment variables (and `--env-file` if explicitly passed); `start.sh`, `stop.sh`, and CLI subcommands auto-load `.env` from `--env-file`, `LIBRARIAN_ENV_FILE`, `./.env`, or `~/.config/librarian/.env` without overwriting caller env vars. Docker Compose on its own only reads `./.env`. Run natively without flags, the binary listens on `0.0.0.0:8080`.

## Commands

Run from the repo root: `./static` and `./data` resolve against the working directory.

```bash
cargo run -- --calibre-dir /path/to/calibre-library --host 127.0.0.1 --port 8085

cargo test
cargo test cli_overrides_env            # single test, by name substring
cargo clippy --all-targets
cargo fmt                               # also changes unrelated lines: not all code is formatted yet

./start.sh --no-tailscale               # build image, start container, wait for /healthz
./start.sh --no-tailscale --no-build    # reuse the existing image
./stop.sh --no-tailscale
```

- Per-request logs are hidden at the default level. Set `RUST_LOG=librarian=debug,tower_http=debug` to see them.
- With the default `USE_TAILSCALE=auto`, both scripts may run `sudo tailscale serve`, which can block on a password prompt. Hence `--no-tailscale` above.
- Use `start.sh` rather than bare `docker compose up`. It creates the data and cache directories as the current user; Docker would create missing bind-mount directories as root, and the unprivileged container user couldn't write to them.
- Tests of pages and API calls use `TestApp` (`src/test_support.rs`): the whole router on a throwaway library with one PDF and one book to convert.

## Architecture

### Overview

- **Catalog** (`src/calibre.rs`, `src/local_books.rs`): `metadata.db` is loaded into an in-memory `Arc<RwLock<CatalogSnapshot>>` merged with Librarian-managed local books (`DATA_DIR/books/<id>/`, positive IDs `>= 1_000_000`) and reloads transparently when `metadata.db`'s `(mtime, size)` or `state.db`'s `meta.catalog_revision` changes. While `metadata.db` can't be read, the last known Calibre books (and all local books) stay available and `readable` is false. Search and facet filtering run in memory on the snapshot (`filter_and_sort_books`). Its books already have the metadata that was edited in Librarian; `get_original` returns a book as it is in Calibre (or the unedited local book).
- **App state** (`src/state.rs`): progress, bookmarks, notes, edited metadata, favorites, local books and their formats, a catalog revision counter, and the converted PDF cache index live in Librarian's own SQLite database (`STATE_DB_PATH`, WAL mode with `PRAGMA synchronous = FULL`, migrated via `PRAGMA user_version`). User data is keyed by `(book_id, book_uuid)`.
- **CLI & JSON API** (`src/cli/`, `src/routes/api.rs`): bare `librarian [SERVER_FLAGS]` and `librarian serve` start the web server; CLI subcommands run either directly against `CALIBRE_DIR` + `DATA_DIR` (without sweeping server `.tmp-*` files) or remotely over HTTP via `reqwest` (`--url` / `LIBRARIAN_URL`).
- **Reading & conversion** (`src/routes/files.rs`, `src/converter.rs`): every readable format streams as `/books/{id}/file.pdf` with HTTP Range (`206 Partial Content`) support. Native PDFs stream directly from `CALIBRE_DIR`; `DJVU`, `EPUB`, `FB2`, and `PS` convert on demand into `PDF_CACHE_DIR` with per-book single-flight deduplication, `MAX_CONCURRENT_CONVERSIONS` concurrency limit, atomic temp-file rename, and LRU eviction (`MAX_PDF_CACHE_MIB`). DjVu conversions also preserve native outlines (`NAVM`) via `djvused` and Ghostscript `pdfmark` (`src/djvu_outline.rs`), falling back cleanly without outlines if those tools fail or are missing.
- **Annotations** (`src/annotations.rs`, `static/js/annotations.js`): the reader saves into `DATA_DIR/annotated/{id}-{uuid}.pdf`. PDF.js appends its changes to the file, and only that part is uploaded. It needs the whole book for that and never repeats a failed request, so `static/js/loading.js` wraps the viewer's `fetch`. `AppState::readable_pdf` decides which PDF a book opens with (annotated copy, native PDF or conversion), so use it rather than looking for the file. The PDF's version is part of its URL; that is what lets browsers cache books without ever showing an outdated one. Opt-in write-back into the Calibre library (`ANNOTATION_WRITE_BACK`, off by default) only overwrites the library's PDF when the annotated copy starts with all of it, or after backing up the library's present PDF into `DATA_DIR/library-backups/`. While it writes into the library, a note in `DATA_DIR/pending-write-backs/` names the temporary file there, so that the next start can remove it after an interruption.

### Constraints

- **The Calibre library is strictly read-only.** It may live in a cloud-synced folder (e.g. Syncthing, Nextcloud, Dropbox), so any write, including SQLite `-wal`/`-shm` files, can cause sync conflicts. Open `metadata.db` read-only with `mode=ro&immutable=1` and write only under `DATA_DIR` and the cache directories.
- **`immutable=1` disables SQLite's change detection.** Open a fresh connection for each load instead of holding one open while the file may be replaced.
- **`state.db` and `annotated/` hold the only copy of the user's work.** Write files there through a `TempPath` and a rename, never in place.
- **No front-end build step and no CDN requests.** The UI is server-rendered Askama plus HTMX and plain JS. Vendor third-party assets into `static/`.

### Configuration

`Config` in `src/config.rs` is a hand-written CLI and env parser. Precedence is flags, then environment variables, then defaults, and unset paths derive from their parent (for example, `state_db` and both caches from `data_dir`). `from_args_and_env` takes args and env as parameters, so tests don't touch the process environment.

Empty values count as unset. `docker-compose.yml` relies on this: it passes `CALIBRE_METADATA_DB`, `STATE_DB_PATH` and `PDFJS_DIR` as `""` by default so that the binary derives them.

Adding a setting means updating:

1. `src/config.rs`: the struct field, the `known` flag list (otherwise the flag is rejected as unknown), the `pick(...)` call and `help_text()`.
2. `docker-compose.yml` under `environment:`. The container only receives variables listed there, so setting one in `.env` alone has no effect in Docker.
3. `.env.example` and the parameter table in README.
4. `start.sh`, if it should also be a host-side flag.

In Docker, some variable names mean different things on each side. In `.env`, `CALIBRE_DIR`, `DATA_DIR` and the cache directories are host paths for bind mounts; Compose sets the in-container values from `CONTAINER_*` variables. As a result:

- `STATE_DB_PATH` and `CALIBRE_METADATA_DB` in `.env` do nothing in Docker. Use `CONTAINER_STATE_DB_PATH` and `CONTAINER_METADATA_DB`.
- `DDJVU_BIN`, `DJVUSED_BIN`, `GS_BIN`, `MUTOOL_BIN` and `PS2PDF_BIN` are passed through unchanged, so they must be valid paths inside the image.

### Routing and assets

- With `BASE_PATH` set, all routes nest under it; `/healthz` is also kept at the root for the container healthcheck. Templates must prefix every URL with `{{ base_path }}`, which is either empty or `/prefix` with no trailing slash.
- The home page answers at both `/prefix` and `/prefix/`, so link to it as `{{ base_path }}/`, which also works without a prefix. The test `every_link_on_every_page_works` follows every link in both modes.
- Parts of a page that HTMX replaces are macros in `templates/macros.html`. The page and the handler that answers the request render the same macro.
- Requests that change something are refused when they come from another website (`refuse_other_websites`), so handlers need no check of their own. This can't protect `GET`, so a `GET` shouldn't change anything that matters.
- Askama templates are compiled into the binary, so edits need a rebuild. `static/` is read from disk at runtime.
- The Dockerfile's builder stage copies only `Cargo.*`, `src/` and `templates/`. Any other compile-time input, such as SQL pulled in with `include_str!`, needs its own `COPY`.

### Contracts outside this code

- External dashboards/monitors rely on the container name `librarian`, `/healthz`, and the `/api/status` JSON, especially `calibre_readable`. Treat these as a stable interface.
- Keep duplicated values in sync: the `PDFJS_VERSION` default (Dockerfile, `docker-compose.yml`, `.env.example`, `scripts/fetch-pdfjs.sh`) and, in `start.sh` and `stop.sh`, the lookup of `.env` and the `load_env_defaults` function.

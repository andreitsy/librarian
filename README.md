# Librarian

Fast, self-hosted web book library and PDF reader written in **Rust**, built on top of any **Calibre** library directory and designed to run in Docker (standalone, behind any reverse proxy, or over Tailscale Serve).

See [DESIGN.md](DESIGN.md) for the full architecture, database schema, conversion pipeline, and health/telemetry API specification.

## Highlights

- **Fully parametrized & portable**: Every path (`CALIBRE_DIR`, `DATA_DIR`, `PDF_CACHE_DIR`, `COVER_CACHE_DIR`, `STATE_DB_PATH`, `STATIC_DIR`, `PDFJS_DIR`), network interface (`LIBRARIAN_BIND_IP`), host/container/Tailscale port (`LIBRARIAN_PORT`, `LIBRARIAN_CONTAINER_PORT`, `TAILSCALE_PORT`), URL subpath (`BASE_PATH`), and converter binary/limit is configurable via CLI flags, environment variables, or `.env`.
- **Read-only Calibre integration**: Mounts your Calibre folder `:ro` and reads `metadata.db` in SQLite immutable/read-only mode (safe with synced folders like Syncthing/Nextcloud/Dropbox; auto-reloads when `metadata.db` changes).
- **Full Mozilla PDF.js viewer + Native Browser Tab**: Full TOC/outline, text search, thumbnails, two-page book spreads, dark/sepia filter, mobile support, and automatic page-progress saving — plus a 1-click **Raw PDF** link that opens the current page in the browser's own viewer (`<BASE_PATH>/books/{id}/file.pdf#page=N`).
- **Annotations that leave the library alone**: Highlight, write and draw with the viewer's own tools. Changes are saved as you go (or with `Ctrl+S`) into a copy under `DATA_DIR/annotated`. The book's page lets you download the annotated PDF or go back to the original.
- **Notes**: Write Markdown notes on a book or on one of its pages, in the reader's sidebar or on the book's page. Download them, together with the bookmarks, as a Markdown file with front matter for Obsidian or similar tools.
- **Editable metadata**: Change the title, authors, tags, series, rating or description of a book. Search, filters and lists follow. Librarian keeps the changes itself, and the Calibre library is not modified.
- **Unified PDF reading for all books**: Native HTTP `Range` (`206 Partial Content`) streaming for PDFs, plus on-demand cached conversion to PDF for `DJVU` (`ddjvu`, preserving native outlines via `djvused` + `gs`), `EPUB` & `FB2` (`mutool`), and `PS` (`ps2pdf`).
- **Full CLI & JSON REST API**: Manage the library from the terminal — add/remove books (in Librarian's writable `DATA_DIR/books/` store without modifying Calibre), search/filter, download originals/PDFs/annotated copies, convert formats, edit metadata, update progress, favorites, bookmarks, notes (including Obsidian Markdown export), and annotations — in either direct local mode or remote HTTP mode (`--url` / `LIBRARIAN_URL`).
- **Pure Rust SSR + HTMX**: Single compiled binary (`Axum` + `Askama` + `rusqlite`), zero Node.js/npm build pipeline, and zero external CDN requests.

## Project Layout

```text
librarian/
├── LICENSE             # MIT
├── DESIGN.md           # Full system design & architecture spec
├── Cargo.toml          # Rust dependencies & binary configuration
├── Dockerfile          # Multi-stage Rust builder + slim Debian runtime (PDF.js, ddjvu, mutool, ps2pdf)
├── docker-compose.yml  # Fully parametrized container service definition
├── .env.example        # Complete configuration template
├── start.sh            # Launcher supporting CLI flags, env overrides, .env, and optional Tailscale Serve
├── stop.sh             # Stop container and remove optional Tailscale Serve route
├── scripts/            # fetch-pdfjs.sh, which downloads PDF.js for native runs
├── templates/          # Askama compile-time HTML templates
├── static/             # Local CSS, HTMX, reader JS, and PDF.js viewer
├── src/                # Rust source code and tests
└── tests/fixtures/     # Helper programs used by the tests
```

## Configuration & Precedence

Settings resolve in the following order (highest to lowest):

1. **CLI arguments** (both `./start.sh --port ... --calibre-dir ...` and `librarian --port ... --calibre-dir ...`)
2. **Caller environment variables** (`CALIBRE_DIR=/books LIBRARIAN_PORT=9000 ./start.sh`)
3. **`.env` file** (a copy of `.env.example`). `start.sh`, `stop.sh`, and CLI subcommands read the one given with `--env-file <path>`, otherwise `LIBRARIAN_ENV_FILE`, otherwise `./.env`, otherwise `~/.config/librarian/.env`, which keeps your settings out of the checkout. Docker Compose on its own only reads `./.env`, and the bare server binary reads `.env` only when `--env-file` is passed.
4. **Built-in portable defaults**

### Key Parameters (`.env`)

| Variable | Default | Purpose |
| --- | --- | --- |
| `LIBRARIAN_BIND_IP` | `127.0.0.1` | Host IP interface for Docker port binding (`127.0.0.1` local/tailnet, `0.0.0.0` LAN) |
| `LIBRARIAN_PORT` | `8085` | Host HTTP port |
| `LIBRARIAN_CONTAINER_PORT` | `8080` | Internal container HTTP port (`PORT` inside binary) |
| `BASE_PATH` | *(empty)* | Optional URL prefix when mounted under a subpath (e.g. `/books`) |
| `USE_TAILSCALE` | `auto` | `1` = publish via Tailscale Serve, `0` = disable, `auto` = enable when Tailscale is active |
| `TAILSCALE_PORT` | `${LIBRARIAN_PORT}` | HTTPS port published on Tailscale Serve |
| `CALIBRE_DIR` | `./calibre` | Host path to any Calibre library directory (mounted `:ro`) |
| `CALIBRE_METADATA_DB` | `<CALIBRE_DIR>/metadata.db` | Optional custom path to `metadata.db` (native mode / `CONTAINER_METADATA_DB` in Docker) |
| `DATA_DIR` | `./data` | Writable directory for `state.db`, annotated PDFs and default caches. Use a separate one for each library: books are identified by their Calibre number |
| `STATE_DB_PATH` | `<DATA_DIR>/state.db` | Writable SQLite file path (native mode / `CONTAINER_STATE_DB_PATH` in Docker) |
| `PDF_CACHE_DIR` | `<DATA_DIR>/pdf-cache` | Host/process directory for converted PDFs (can be placed on separate storage) |
| `COVER_CACHE_DIR` | `<DATA_DIR>/cover-cache` | Host/process directory for covers of your own: `{book_id}.jpg` is shown for a book without a cover in Calibre. Librarian does not write to it |
| `STATIC_DIR` | `./static` (`/app/static`) | Static web assets directory (native mode / `CONTAINER_STATIC_DIR` in Docker) |
| `PDFJS_DIR` | `<STATIC_DIR>/pdfjs` | Prebuilt Mozilla PDF.js distribution directory (native mode / `CONTAINER_PDFJS_DIR` in Docker) |
| `PUID` / `PGID` | `$(id -u)` / `$(id -g)` | Unprivileged container UID/GID matching host owner of `CALIBRE_DIR` |
| `PAGE_SIZE` | `48` | Books per page |
| `CATALOG_REFRESH_SECS` | `5` | How often to look for changes in `metadata.db`, in seconds |
| `MAX_CONCURRENT_CONVERSIONS` | `2` | Max parallel DJVU/EPUB/FB2/PS → PDF conversions |
| `CONVERSION_TIMEOUT_SECS` | `900` | Per-book conversion timeout in seconds |
| `MAX_PDF_CACHE_MIB` | `10240` | Max converted PDF cache size in MiB (`0` = unlimited) |
| `DDJVU_BIN` / `DDJVU_QUALITY` | `ddjvu` / `85` | `ddjvu` executable path and JPEG quality (`1`–`100`) |
| `DJVUSED_BIN` / `GS_BIN` | `djvused` / `gs` | `djvused` and Ghostscript executables used to preserve DjVu outlines in converted PDFs |
| `MUTOOL_BIN` / `PS2PDF_BIN` | `mutool` / `ps2pdf` | `mutool` and `ps2pdf` executable paths |
| `ANNOTATION_WRITE_BACK` | `false` | Opt-in button on book pages to write annotated PDFs back into the Calibre library (also requires mounting `CALIBRE_DIR` writable) |
| `RUST_LOG` | `librarian=info,tower_http=info` | Log levels. `librarian=debug,tower_http=debug` also logs every request |
| `LIBRARIAN_URL` | *(empty)* | Optional base URL (e.g. `http://127.0.0.1:8085`) for remote CLI mode; unset = direct local mode |

## Quickstart

### Docker (via `.env`)

```bash
mkdir -p ~/.config/librarian
cp .env.example ~/.config/librarian/.env
# Edit CALIBRE_DIR, LIBRARIAN_PORT, etc. in that file
./start.sh
```

### Docker (ad-hoc directory & port without editing `.env`)

```bash
./start.sh --calibre-dir /path/to/calibre-library --port 8085
# Or pointing at any other library and port without Tailscale:
./start.sh --calibre-dir /srv/other-calibre-lib --data-dir /var/lib/librarian --bind-ip 0.0.0.0 --port 9090 --no-tailscale
```

### Backup

Everything you add is in `DATA_DIR`. Back up `state.db*`, `books/`, `annotated/`, and (if write-back is used) `library-backups/`, ideally while Librarian is stopped. The caches are rebuilt when needed.

### CLI Usage

The same `librarian` binary runs the web server by default (`librarian` or `librarian serve [OPTIONS]`) and provides subcommands for all library operations. CLI subcommands auto-load `./.env` or `~/.config/librarian/.env` (override with `--env-file`).

- **Direct local mode (default):** operates directly on `CALIBRE_DIR` (`:ro`) and `DATA_DIR` (`state.db`, `books/`, `annotated/`, `pdf-cache/`). Changes to local books and metadata are picked up automatically by a running server.
- **Remote HTTP mode:** pass `--url <URL>` or set `LIBRARIAN_URL` to talk to a running Librarian server (e.g. inside Docker or over Tailscale). Pass `--local` to force direct local mode even when `LIBRARIAN_URL` is set.
- **Writable book store:** `librarian add <file>` stores books under `DATA_DIR/books/<id>/` and indexes them in `state.db`, merged seamlessly into the catalog and Web UI while keeping `CALIBRE_DIR` strictly read-only. `librarian remove <id>` only deletes Librarian-added local books and refuses Calibre books.
- Pass `--json` on any command for machine-readable output, or `-h` / `librarian help <cmd>` for full flags.

```bash
# Status, search, browse, inspect
librarian status
librarian search "quantum" --format PDF --sort title
librarian show 42
librarian authors "doe"
librarian tags
librarian series

# Add & remove books (stored in DATA_DIR/books/, Calibre stays read-only)
librarian add ./paper.pdf --title "Quantum Notes" --authors "Jane Doe & John Smith" --tags "Physics, Notes" --cover ./cover.jpg
librarian add ./paper.epub --book-id 1000000      # attach another format to a local book
librarian remove 1000000

# Download & convert
librarian download 42 -o ./book.pdf
librarian download 42 --pdf -o ./readable.pdf     # converts on demand if non-PDF
librarian download 42 --annotated -o ./annotated.pdf
librarian download 42 --format DJVU -o -          # stream to stdout
librarian convert 19 -o ./converted.pdf --force

# Metadata, reading progress, favorites, bookmarks, notes
librarian edit 42 --title "New Title" --tags "Physics, Favorites" --rating 5
librarian edit 42 --reset
librarian progress 42 --page 15 --total 120 --zoom page-width
librarian progress 42 --not-opened      # forget the progress
librarian favorite 42 --on
librarian bookmark add 42 --page 15 --label "Key theorem"
librarian bookmarks 42
librarian note add 42 --page 15 "Summary in **Markdown**"
librarian notes export 42 -o ./quantum-notes.md

# Annotations management
librarian annotations list
librarian annotations status 42
librarian annotations import 42 ./marked-up.pdf
librarian annotations export 42 -o ./backup-annotated.pdf
librarian annotations discard 42

# Remote mode against a running server
librarian --url http://127.0.0.1:8085 search "physics" --json
```

### Native Rust Binary (development)

```bash
./scripts/fetch-pdfjs.sh   # once; without it, books open in the browser's own PDF viewer
cargo run -- --calibre-dir /path/to/calibre-library --data-dir ./data --host 127.0.0.1 --port 8085
cargo run -- --help
cargo test
```

Converting other formats to PDF needs `ddjvu` (DjVuLibre), `mutool` (MuPDF) and `ps2pdf` (Ghostscript). The Docker image contains all three.

## License

[MIT](LICENSE). `static/js/htmx.min.js` is [htmx](https://htmx.org), under its own license (Zero-Clause BSD). PDF.js (Apache 2.0) and the converters are not part of this repository. The Docker build downloads them.

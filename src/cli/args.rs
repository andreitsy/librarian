//! Command-line argument parser for Librarian's server and CLI subcommands.
//!
//! Backwards-compatible: invoking `librarian` with no subcommand (or only server flags like
//! `--port`, `--calibre-dir`, `--host`) runs the HTTP server exactly as before.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use crate::local_books::NewLocalBook;

/// Top-level action parsed from CLI arguments.
#[derive(Debug)]
pub enum Invocation {
    /// Start the HTTP server (`librarian [FLAGS]` or `librarian serve [FLAGS]`).
    Serve {
        args: Vec<String>,
        env_file: Option<PathBuf>,
    },
    /// Execute a CLI subcommand against local storage or a remote Librarian server.
    Cli(Box<CliRequest>),
    /// Print help text and exit 0.
    Help(String),
}

#[derive(Debug)]
pub struct CliRequest {
    pub global: GlobalOpts,
    pub command: CliCommand,
}

#[derive(Debug, Default)]
pub struct GlobalOpts {
    pub url: Option<String>,
    pub force_local: bool,
    pub env_file: Option<PathBuf>,
    pub json: bool,
    /// Config flags forwarded to `Config::from_args_and_env` in local mode.
    pub config_args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FacetKind {
    Authors,
    Tags,
    Series,
}

impl FacetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FacetKind::Authors => "authors",
            FacetKind::Tags => "tags",
            FacetKind::Series => "series",
        }
    }
}

#[derive(Debug)]
pub enum CliCommand {
    Status,
    Search {
        q: String,
        author: String,
        tag: String,
        series: String,
        format: String,
        status: String,
        sort: String,
        page: usize,
        limit: usize,
    },
    Show {
        id: i64,
    },
    Facets {
        kind: FacetKind,
        q: String,
    },
    Add {
        file: PathBuf,
        book_id: Option<i64>,
        cover: Option<PathBuf>,
        meta: NewLocalBook,
    },
    Remove {
        id: i64,
    },
    Download {
        id: i64,
        format: Option<String>,
        pdf: bool,
        annotated: bool,
        output: Option<PathBuf>,
    },
    Convert {
        id: i64,
        output: Option<PathBuf>,
        force: bool,
    },
    Edit {
        id: i64,
        reset: bool,
        fields: HashMap<String, Option<String>>,
    },
    Progress {
        id: i64,
        page: Option<i64>,
        total: Option<i64>,
        zoom: Option<String>,
        finished: Option<bool>,
        not_opened: bool,
    },
    Favorite {
        id: i64,
        state: Option<bool>,
    },
    BookmarksList {
        id: i64,
    },
    BookmarkAdd {
        id: i64,
        page: i64,
        label: String,
    },
    BookmarkDelete {
        bookmark_id: i64,
    },
    NotesList {
        id: i64,
    },
    NoteAdd {
        id: i64,
        page: Option<i64>,
        body: String,
    },
    NoteEdit {
        id: i64,
        note_id: i64,
        page: Option<i64>,
        body: String,
    },
    NoteDelete {
        id: i64,
        note_id: i64,
    },
    NotesExport {
        id: i64,
        output: Option<PathBuf>,
    },
    AnnotationsList,
    AnnotationsStatus {
        id: i64,
    },
    AnnotationsExport {
        id: i64,
        output: Option<PathBuf>,
    },
    AnnotationsImport {
        id: i64,
        file: PathBuf,
    },
    AnnotationsDiscard {
        id: i64,
    },
}

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "serve",
    "status",
    "search",
    "list",
    "ls",
    "show",
    "info",
    "authors",
    "tags",
    "series",
    "add",
    "remove",
    "rm",
    "delete",
    "download",
    "dl",
    "get",
    "convert",
    "edit",
    "metadata",
    "progress",
    "favorite",
    "fav",
    "bookmarks",
    "bookmark",
    "notes",
    "note",
    "annotations",
    "annotation",
    "help",
];

/// Config flags from `Config::from_args_and_env` that take a value.
fn is_config_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--bind-addr"
            | "--host"
            | "--port"
            | "--base-path"
            | "--calibre-dir"
            | "--metadata-db"
            | "--data-dir"
            | "--state-db"
            | "--pdf-cache-dir"
            | "--cover-cache-dir"
            | "--static-dir"
            | "--pdfjs-dir"
            | "--max-conversions"
            | "--conversion-timeout-secs"
            | "--max-pdf-cache-mib"
            | "--catalog-refresh-secs"
            | "--page-size"
            | "--ddjvu-bin"
            | "--ddjvu-quality"
            | "--djvused-bin"
            | "--gs-bin"
            | "--mutool-bin"
            | "--ps2pdf-bin"
            | "--annotation-write-back"
    )
}

pub fn top_help_text() -> String {
    [
        "librarian — self-hosted Calibre web library, PDF reader, and CLI",
        "",
        "USAGE:",
        "  librarian [SERVER_OPTIONS]             Start HTTP web server (default)",
        "  librarian serve [SERVER_OPTIONS]       Start HTTP web server explicitly",
        "  librarian [GLOBAL_OPTIONS] <COMMAND> [ARGS]",
        "",
        "COMMANDS:",
        "  serve          Start the web server (default when no command is given)",
        "  status         Show library status, book counts, and PDF cache statistics",
        "  search, list   Search and filter books (by query, author, tag, series, format, status)",
        "  show, info     Show full details, progress, bookmarks, notes, and annotations for a book",
        "  authors        List authors and book counts",
        "  tags           List tags and book counts",
        "  series         List series and book counts",
        "  add            Add a new book (or format) to Librarian's writable store (DATA_DIR/books)",
        "  remove, rm     Remove a Librarian-added local book (Calibre books remain read-only)",
        "  download, dl   Download an original file, converted PDF, or annotated PDF",
        "  convert        Convert a non-PDF book (DJVU/EPUB/FB2/PS) to cached PDF",
        "  edit           Edit a book's metadata overrides (or --reset back to Calibre)",
        "  progress       View or update reading progress (page, zoom, finished state)",
        "  favorite, fav  Toggle or set favorite status (--on / --off)",
        "  bookmarks      List, add, or delete bookmarks (`bookmark add|delete`)",
        "  notes          List, add, edit, delete, or export Markdown notes (`note add|edit|delete|export`)",
        "  annotations    List, inspect, export, import, or discard annotated PDF copies",
        "  help [CMD]     Show help for a command",
        "",
        "GLOBAL CLI OPTIONS:",
        "  --url <URL>          Operate remotely against a running Librarian server [env: LIBRARIAN_URL]",
        "  --local              Force direct local filesystem/DB mode (ignore LIBRARIAN_URL)",
        "  --env-file <FILE>    Load settings from a specific .env file (default: ./.env or ~/.config/librarian/.env)",
        "  --json               Output structured JSON instead of human-readable text",
        "  --calibre-dir <DIR>  Override Calibre library directory (local mode)",
        "  --data-dir <DIR>     Override writable Librarian data directory (local mode)",
        "  -h, --help           Show help (use `librarian <command> --help` for command options)",
        "",
        "EXAMPLES:",
        "  librarian search \"quantum\" --format PDF --sort title",
        "  librarian add ./paper.pdf --title \"My Paper\" --authors \"Jane Doe\" --tags \"Physics, Notes\"",
        "  librarian download 42 --annotated -o ./annotated.pdf",
        "  librarian convert 19 -o ./converted.pdf",
        "  librarian --url http://127.0.0.1:8085 notes export 42 -o ./notes.md",
    ]
    .join("\n")
}

pub fn subcommand_help(cmd: &str) -> String {
    match cmd {
        "serve" => crate::config::Config::help_text(),
        "status" => "Usage: librarian status [--json] [--url URL]\n\nShow library health, book counts, format breakdown, and PDF cache statistics.".into(),
        "search" | "list" | "ls" => [
            "Usage: librarian search [QUERY...] [OPTIONS]",
            "",
            "Options:",
            "  --author <NAME>       Filter by exact author name",
            "  --tag <TAG>           Filter by exact tag",
            "  --series <NAME>       Filter by exact series",
            "  --format <FMT>        Filter by format (PDF, DJVU, EPUB, FB2, PS, ...)",
            "  --status <STATUS>     Filter: all | reading | finished | favorites | annotated | local",
            "  --sort <ORDER>        Sort: added | recent | title | author",
            "  --page <N>            Page number (default: 1)",
            "  --limit <N>           Results per page (default: PAGE_SIZE, max: 500)",
            "  --json                Output JSON",
        ].join("\n"),
        "show" | "info" => "Usage: librarian show <BOOK_ID> [--json]\n\nShow full metadata, formats, reading progress, bookmarks, notes, and annotation status.".into(),
        "authors" | "tags" | "series" => format!("Usage: librarian {cmd} [FILTER] [--json]\n\nList {cmd} with book counts, optionally filtered by substring."),
        "add" => [
            "Usage: librarian add <FILE> [OPTIONS]",
            "",
            "Adds a book file into Librarian's writable store (DATA_DIR/books/) without modifying Calibre.",
            "",
            "Options:",
            "  --title <TITLE>          Book title (defaults to filename stem)",
            "  --authors <AUTHORS>      Authors separated by '&' (use '&&' for literal '&')",
            "  --tags <TAGS>            Comma-separated tags",
            "  --series <NAME>          Series name",
            "  --series-index <NUM>     Number within series (default: 1)",
            "  --rating <1-5>           Star rating (1..5)",
            "  --publisher <NAME>       Publisher name",
            "  --pubdate <DATE>         Publication date / year (e.g. 2024)",
            "  --languages <LANGS>      Comma-separated language codes (e.g. eng, rus)",
            "  --description <TEXT>     Book description",
            "  --format <FMT>           Override format (inferred from file extension by default)",
            "  --cover <IMAGE_FILE>     Attach a cover image (JPEG/PNG)",
            "  --book-id <ID>           Attach this format file to an existing local book instead of creating a new one",
            "  --json                   Output JSON",
        ].join("\n"),
        "remove" | "rm" | "delete" => "Usage: librarian remove <BOOK_ID>\n\nRemove a Librarian-added local book and its files/state. Refuses read-only Calibre books.".into(),
        "download" | "dl" | "get" => [
            "Usage: librarian download <BOOK_ID> [OPTIONS]",
            "",
            "Options:",
            "  --format <FMT>        Download a specific original format (e.g. PDF, DJVU, EPUB)",
            "  --pdf                 Download the readable PDF (annotated copy, native PDF, or converted PDF)",
            "  --annotated           Download the annotated PDF copy (fails if book has no annotations)",
            "  -o, --output <PATH>   Destination file path (use '-' for stdout; defaults to sanitized filename in cwd)",
        ].join("\n"),
        "convert" => [
            "Usage: librarian convert <BOOK_ID> [OPTIONS]",
            "",
            "Convert a non-PDF book (DJVU, EPUB, FB2, PS) to PDF and store it in the cache.",
            "",
            "Options:",
            "  -o, --output <PATH>   Also write the resulting PDF to PATH",
            "  --force               Invalidate any cached PDF and re-run conversion",
            "  --json                Output JSON",
        ].join("\n"),
        "edit" | "metadata" => [
            "Usage: librarian edit <BOOK_ID> [OPTIONS]",
            "",
            "Edit a book's metadata overrides in Librarian (Calibre remains untouched).",
            "",
            "Options:",
            "  --title <TEXT>           Set title (empty resets to Calibre)",
            "  --authors <TEXT>         Set authors ('A & B')",
            "  --tags <TEXT>            Set comma-separated tags",
            "  --series <TEXT>          Set series (empty clears)",
            "  --series-index <NUM>     Set series number",
            "  --rating <1-5|empty>     Set star rating 1..5 (empty clears)",
            "  --description <TEXT>     Set description",
            "  --reset                  Discard all overrides and revert to Calibre metadata",
            "  --json                   Output JSON",
        ].join("\n"),
        "progress" => [
            "Usage: librarian progress <BOOK_ID> [OPTIONS]",
            "",
            "Show reading progress when no flags are given, or update progress.",
            "",
            "Options:",
            "  --page <N>            Set current page (>= 1)",
            "  --total <N>           Set total page count",
            "  --zoom <ZOOM>         Set viewer zoom (e.g. page-width, 1.25)",
            "  --finished            Mark book as finished",
            "  --unfinished          Mark book as still in progress",
            "  --not-opened          Forget the progress, as if the book had never been opened",
            "                        (keeps bookmarks, notes, annotations and favorites)",
            "  --json                Output JSON",
        ].join("\n"),
        "favorite" | "fav" => [
            "Usage: librarian favorite <BOOK_ID> [--on | --off] [--json]",
            "",
            "Toggle favorite status (or set explicitly with --on / --off).",
        ].join("\n"),
        "bookmarks" | "bookmark" => [
            "Usage:",
            "  librarian bookmarks <BOOK_ID> [--json]",
            "  librarian bookmark add <BOOK_ID> --page <N> [--label <TEXT>] [--json]",
            "  librarian bookmark delete <BOOKMARK_ID>",
        ].join("\n"),
        "notes" | "note" => [
            "Usage:",
            "  librarian notes <BOOK_ID> [--json]",
            "  librarian note add <BOOK_ID> [--page <N>] (<BODY...> | --file <PATH> | -)",
            "  librarian note edit <BOOK_ID> <NOTE_ID> [--page <N>] (<BODY...> | --file <PATH> | -)",
            "  librarian note delete <BOOK_ID> <NOTE_ID>",
            "  librarian notes export <BOOK_ID> [-o <PATH>]",
        ].join("\n"),
        "annotations" | "annotation" => [
            "Usage:",
            "  librarian annotations [list] [--json]",
            "  librarian annotations status <BOOK_ID> [--json]",
            "  librarian annotations export <BOOK_ID> [-o <PATH>]",
            "  librarian annotations import <BOOK_ID> <PDF_FILE> [--json]",
            "  librarian annotations discard <BOOK_ID>",
        ].join("\n"),
        _ => top_help_text(),
    }
}

/// Parse raw process arguments (without `argv[0]`).
pub fn parse_invocation(raw_args: &[String]) -> Result<Invocation> {
    if raw_args.is_empty() {
        return Ok(Invocation::Serve {
            args: Vec::new(),
            env_file: None,
        });
    }

    // Peel off leading global flags before the subcommand so both
    // `librarian --url ... search foo` and `librarian search foo --url ...` work.
    let mut global = GlobalOpts::default();
    let mut pre_server_args = Vec::new();
    let mut i = 0;

    while i < raw_args.len() {
        let arg = raw_args[i].as_str();
        if arg == "-h" || arg == "--help" {
            return Ok(Invocation::Help(top_help_text()));
        }
        if !arg.starts_with('-') {
            break;
        }
        let (flag, inline) = split_flag(arg);
        match flag {
            "--url" => {
                global.url = Some(take_val(raw_args, &mut i, inline, "--url")?);
            }
            "--local" => {
                global.force_local = true;
            }
            "--json" => {
                global.json = true;
            }
            "--env-file" => {
                global.env_file = Some(PathBuf::from(take_val(
                    raw_args,
                    &mut i,
                    inline,
                    "--env-file",
                )?));
            }
            _ if is_config_value_flag(flag) => {
                let val = take_val(raw_args, &mut i, inline, flag)?;
                global.config_args.push(flag.to_string());
                global.config_args.push(val.clone());
                pre_server_args.push(flag.to_string());
                pre_server_args.push(val);
            }
            _ => {
                // Unknown flag before any subcommand -> let server Config report its standard error.
                return Ok(Invocation::Serve {
                    args: raw_args.to_vec(),
                    env_file: global.env_file,
                });
            }
        }
        i += 1;
    }

    // No positional subcommand -> run the HTTP server (backwards-compatible default).
    if i >= raw_args.len() {
        if global.url.is_some() || global.json || global.force_local {
            bail!("missing command (run `librarian --help` for available commands)");
        }
        return Ok(Invocation::Serve {
            args: pre_server_args,
            env_file: global.env_file,
        });
    }

    let sub = raw_args[i].as_str();
    let rest = &raw_args[i + 1..];

    if sub == "help" {
        return Ok(Invocation::Help(match rest.first() {
            Some(target) => subcommand_help(target),
            None => top_help_text(),
        }));
    }

    if sub == "serve" {
        if rest.iter().any(|a| a == "-h" || a == "--help") {
            return Ok(Invocation::Help(subcommand_help("serve")));
        }
        let mut server_args = pre_server_args;
        let mut j = 0;
        while j < rest.len() {
            let (flag, inline) = split_flag(&rest[j]);
            if flag == "--env-file" {
                global.env_file = Some(PathBuf::from(take_val(rest, &mut j, inline, "--env-file")?));
            } else {
                server_args.push(rest[j].clone());
            }
            j += 1;
        }
        return Ok(Invocation::Serve {
            args: server_args,
            env_file: global.env_file,
        });
    }

    if !KNOWN_SUBCOMMANDS.contains(&sub) {
        bail!("unknown command '{sub}' (run `librarian --help` for usage)");
    }

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Invocation::Help(subcommand_help(sub)));
    }

    // Extract global/config flags appearing anywhere inside `rest` (stopping at `--`).
    let mut sub_args = Vec::new();
    let mut j = 0;
    let mut after_ddash = false;
    while j < rest.len() {
        let arg = rest[j].as_str();
        if !after_ddash && arg == "--" {
            after_ddash = true;
            sub_args.push(arg.to_string());
            j += 1;
            continue;
        }
        if !after_ddash && arg.starts_with("--") {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--url" => {
                    global.url = Some(take_val(rest, &mut j, inline, "--url")?);
                    j += 1;
                    continue;
                }
                "--local" => {
                    global.force_local = true;
                    j += 1;
                    continue;
                }
                "--json" => {
                    global.json = true;
                    j += 1;
                    continue;
                }
                "--env-file" => {
                    global.env_file =
                        Some(PathBuf::from(take_val(rest, &mut j, inline, "--env-file")?));
                    j += 1;
                    continue;
                }
                _ if is_config_value_flag(flag) => {
                    let val = take_val(rest, &mut j, inline, flag)?;
                    global.config_args.push(flag.to_string());
                    global.config_args.push(val);
                    j += 1;
                    continue;
                }
                _ => {}
            }
        }
        sub_args.push(arg.to_string());
        j += 1;
    }

    let command = parse_subcommand(sub, &sub_args)?;
    Ok(Invocation::Cli(Box::new(CliRequest { global, command })))
}

fn split_flag(arg: &str) -> (&str, Option<String>) {
    match arg.split_once('=') {
        Some((f, v)) => (f, Some(v.to_string())),
        None => (arg, None),
    }
}

fn take_val(args: &[String], idx: &mut usize, inline: Option<String>, flag: &str) -> Result<String> {
    match inline {
        Some(v) => Ok(v),
        None => {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .with_context(|| format!("missing value for '{flag}'"))
        }
    }
}

fn parse_id(raw: &str, what: &str) -> Result<i64> {
    raw.parse::<i64>()
        .with_context(|| format!("invalid {what} '{raw}' (expected integer)"))
}

fn read_text_body(pos: &[String], file_opt: Option<&PathBuf>) -> Result<String> {
    if let Some(path) = file_opt {
        if path.as_os_str() == "-" {
            use std::io::Read;
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            return Ok(s);
        }
        return std::fs::read_to_string(path)
            .with_context(|| format!("failed to read text file {}", path.display()));
    }
    if pos.len() == 1 && pos[0] == "-" {
        use std::io::Read;
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    let joined = pos.join(" ");
    if joined.trim().is_empty() {
        bail!("note body is required (pass text, --file <PATH>, or '-' for stdin)");
    }
    Ok(joined)
}

fn parse_subcommand(sub: &str, args: &[String]) -> Result<CliCommand> {
    match sub {
        "status" => {
            if !args.is_empty() {
                bail!("unexpected argument '{}' for status", args[0]);
            }
            Ok(CliCommand::Status)
        }
        "search" | "list" | "ls" => {
            let mut q_parts = Vec::new();
            let mut author = String::new();
            let mut tag = String::new();
            let mut series = String::new();
            let mut format = String::new();
            let mut status = String::new();
            let mut sort = String::new();
            let mut page = 1usize;
            let mut limit = 0usize;
            let mut i = 0;
            let mut ddash = false;
            while i < args.len() {
                let a = args[i].as_str();
                if !ddash && a == "--" {
                    ddash = true;
                    i += 1;
                    continue;
                }
                if !ddash && a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-q" | "--query" => q_parts.push(take_val(args, &mut i, inline, f)?),
                        "--author" => author = take_val(args, &mut i, inline, f)?,
                        "--tag" => tag = take_val(args, &mut i, inline, f)?,
                        "--series" => series = take_val(args, &mut i, inline, f)?,
                        "-f" | "--format" => format = take_val(args, &mut i, inline, f)?,
                        "--status" => status = take_val(args, &mut i, inline, f)?,
                        "--sort" => sort = take_val(args, &mut i, inline, f)?,
                        "--page" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            page = v.parse().with_context(|| format!("invalid --page '{v}'"))?;
                        }
                        "-n" | "--limit" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            limit = v.parse().with_context(|| format!("invalid --limit '{v}'"))?;
                        }
                        _ => bail!("unknown option '{a}' for search"),
                    }
                } else {
                    q_parts.push(a.to_string());
                }
                i += 1;
            }
            Ok(CliCommand::Search {
                q: q_parts.join(" "),
                author,
                tag,
                series,
                format,
                status,
                sort,
                page,
                limit,
            })
        }
        "show" | "info" => {
            let raw = args.first().context("usage: librarian show <BOOK_ID>")?;
            if args.len() > 1 {
                bail!("unexpected argument '{}' for show", args[1]);
            }
            Ok(CliCommand::Show {
                id: parse_id(raw, "book ID")?,
            })
        }
        "authors" | "tags" | "series" => {
            let kind = match sub {
                "authors" => FacetKind::Authors,
                "tags" => FacetKind::Tags,
                _ => FacetKind::Series,
            };
            Ok(CliCommand::Facets {
                kind,
                q: args.join(" "),
            })
        }
        "add" => {
            let mut file: Option<PathBuf> = None;
            let mut book_id: Option<i64> = None;
            let mut cover: Option<PathBuf> = None;
            let mut meta = NewLocalBook::default();
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "--title" => meta.title = Some(take_val(args, &mut i, inline, f)?),
                        "--authors" | "--author" => {
                            meta.authors = Some(take_val(args, &mut i, inline, f)?)
                        }
                        "--tags" | "--tag" => meta.tags = Some(take_val(args, &mut i, inline, f)?),
                        "--series" => meta.series = Some(take_val(args, &mut i, inline, f)?),
                        "--series-index" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            meta.series_index = Some(
                                v.parse()
                                    .with_context(|| format!("invalid --series-index '{v}'"))?,
                            );
                        }
                        "--publisher" => meta.publisher = Some(take_val(args, &mut i, inline, f)?),
                        "--pubdate" | "--year" => {
                            meta.pubdate = Some(take_val(args, &mut i, inline, f)?)
                        }
                        "--languages" | "--lang" => {
                            meta.languages = Some(take_val(args, &mut i, inline, f)?)
                        }
                        "--rating" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            meta.rating = Some(
                                v.parse()
                                    .with_context(|| format!("invalid --rating '{v}'"))?,
                            );
                        }
                        "--description" | "--desc" => {
                            meta.description = Some(take_val(args, &mut i, inline, f)?)
                        }
                        "-f" | "--format" => meta.format = Some(take_val(args, &mut i, inline, f)?),
                        "--cover" => {
                            cover = Some(PathBuf::from(take_val(args, &mut i, inline, f)?))
                        }
                        "--book-id" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            book_id = Some(parse_id(&v, "book ID")?);
                        }
                        _ => bail!("unknown option '{a}' for add"),
                    }
                } else if file.is_none() {
                    file = Some(PathBuf::from(a));
                } else {
                    bail!("unexpected positional argument '{a}' for add");
                }
                i += 1;
            }
            let file = file.context("usage: librarian add <FILE> [OPTIONS]")?;
            Ok(CliCommand::Add {
                file,
                book_id,
                cover,
                meta,
            })
        }
        "remove" | "rm" | "delete" => {
            let raw = args.first().context("usage: librarian remove <BOOK_ID>")?;
            if args.len() > 1 {
                bail!("unexpected argument '{}' for remove", args[1]);
            }
            Ok(CliCommand::Remove {
                id: parse_id(raw, "book ID")?,
            })
        }
        "download" | "dl" | "get" => {
            let mut id: Option<i64> = None;
            let mut format: Option<String> = None;
            let mut pdf = false;
            let mut annotated = false;
            let mut output: Option<PathBuf> = None;
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-f" | "--format" => format = Some(take_val(args, &mut i, inline, f)?),
                        "--pdf" => pdf = true,
                        "--annotated" => annotated = true,
                        "-o" | "--output" => {
                            output = Some(PathBuf::from(take_val(args, &mut i, inline, f)?))
                        }
                        _ => bail!("unknown option '{a}' for download"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected positional argument '{a}' for download");
                }
                i += 1;
            }
            let id = id.context("usage: librarian download <BOOK_ID> [--format FMT|--pdf|--annotated] [-o PATH]")?;
            Ok(CliCommand::Download {
                id,
                format,
                pdf,
                annotated,
                output,
            })
        }
        "convert" => {
            let mut id: Option<i64> = None;
            let mut output: Option<PathBuf> = None;
            let mut force = false;
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-o" | "--output" => {
                            output = Some(PathBuf::from(take_val(args, &mut i, inline, f)?))
                        }
                        "--force" => force = true,
                        _ => bail!("unknown option '{a}' for convert"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected positional argument '{a}' for convert");
                }
                i += 1;
            }
            let id = id.context("usage: librarian convert <BOOK_ID> [-o PATH] [--force]")?;
            Ok(CliCommand::Convert { id, output, force })
        }
        "edit" | "metadata" => {
            let mut id: Option<i64> = None;
            let mut reset = false;
            let mut fields: HashMap<String, Option<String>> = HashMap::new();
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "--reset" | "--discard" => reset = true,
                        "--title" => {
                            fields.insert("title".into(), Some(take_val(args, &mut i, inline, f)?));
                        }
                        "--authors" | "--author" => {
                            fields.insert("authors".into(), Some(take_val(args, &mut i, inline, f)?));
                        }
                        "--tags" | "--tag" => {
                            fields.insert("tags".into(), Some(take_val(args, &mut i, inline, f)?));
                        }
                        "--series" => {
                            fields.insert("series".into(), Some(take_val(args, &mut i, inline, f)?));
                        }
                        "--series-index" => {
                            fields.insert(
                                "series_index".into(),
                                Some(take_val(args, &mut i, inline, f)?),
                            );
                        }
                        "--rating" => {
                            fields.insert("rating".into(), Some(take_val(args, &mut i, inline, f)?));
                        }
                        "--description" | "--desc" => {
                            fields.insert(
                                "description".into(),
                                Some(take_val(args, &mut i, inline, f)?),
                            );
                        }
                        _ => bail!("unknown option '{a}' for edit"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected positional argument '{a}' for edit");
                }
                i += 1;
            }
            let id = id.context("usage: librarian edit <BOOK_ID> [--title ...|--reset]")?;
            if !reset && fields.is_empty() {
                bail!("pass at least one field flag (--title, --authors, --tags, --series, --series-index, --rating, --description) or --reset");
            }
            Ok(CliCommand::Edit { id, reset, fields })
        }
        "progress" => {
            let mut id: Option<i64> = None;
            let mut page: Option<i64> = None;
            let mut total: Option<i64> = None;
            let mut zoom: Option<String> = None;
            let mut finished: Option<bool> = None;
            let mut not_opened = false;
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "--page" | "-p" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            page = Some(parse_id(&v, "page")?);
                        }
                        "--total" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            total = Some(parse_id(&v, "total pages")?);
                        }
                        "--zoom" => zoom = Some(take_val(args, &mut i, inline, f)?),
                        "--finished" => finished = Some(true),
                        "--unfinished" => finished = Some(false),
                        "--not-opened" => not_opened = true,
                        _ => bail!("unknown option '{a}' for progress"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected positional argument '{a}' for progress");
                }
                i += 1;
            }
            let id = id.context("usage: librarian progress <BOOK_ID> [--page N] [--total N] [--zoom Z] [--finished|--unfinished|--not-opened]")?;
            if not_opened
                && (page.is_some() || total.is_some() || zoom.is_some() || finished.is_some())
            {
                bail!("--not-opened can't be combined with other progress options");
            }
            Ok(CliCommand::Progress {
                id,
                page,
                total,
                zoom,
                finished,
                not_opened,
            })
        }
        "favorite" | "fav" => {
            let mut id: Option<i64> = None;
            let mut state: Option<bool> = None;
            for a in args {
                match a.as_str() {
                    "--on" => state = Some(true),
                    "--off" => state = Some(false),
                    "--toggle" => state = None,
                    other if other.starts_with('-') => bail!("unknown option '{other}' for favorite"),
                    other if id.is_none() => id = Some(parse_id(other, "book ID")?),
                    other => bail!("unexpected argument '{other}' for favorite"),
                }
            }
            let id = id.context("usage: librarian favorite <BOOK_ID> [--on|--off]")?;
            Ok(CliCommand::Favorite { id, state })
        }
        "bookmarks" | "bookmark" => parse_bookmarks_sub(args),
        "notes" | "note" => parse_notes_sub(args),
        "annotations" | "annotation" => parse_annotations_sub(args),
        _ => bail!("unknown command '{sub}'"),
    }
}

fn parse_bookmarks_sub(args: &[String]) -> Result<CliCommand> {
    let first = args
        .first()
        .context("usage: librarian bookmarks <BOOK_ID> | librarian bookmark add|delete ...")?;
    match first.as_str() {
        "list" | "ls" => {
            let raw = args.get(1).context("usage: librarian bookmark list <BOOK_ID>")?;
            Ok(CliCommand::BookmarksList {
                id: parse_id(raw, "book ID")?,
            })
        }
        "add" => {
            let mut id: Option<i64> = None;
            let mut page: Option<i64> = None;
            let mut label_parts = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-p" | "--page" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            page = Some(parse_id(&v, "page")?);
                        }
                        "-l" | "--label" => label_parts.push(take_val(args, &mut i, inline, f)?),
                        _ => bail!("unknown option '{a}' for bookmark add"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else if page.is_none() {
                    page = Some(parse_id(a, "page")?);
                } else {
                    label_parts.push(a.to_string());
                }
                i += 1;
            }
            let id = id.context("usage: librarian bookmark add <BOOK_ID> --page <N> [--label TEXT]")?;
            let page = page.context("missing --page <N> for bookmark add")?;
            Ok(CliCommand::BookmarkAdd {
                id,
                page,
                label: label_parts.join(" "),
            })
        }
        "delete" | "rm" | "remove" => {
            let raw = args
                .get(1)
                .context("usage: librarian bookmark delete <BOOKMARK_ID>")?;
            Ok(CliCommand::BookmarkDelete {
                bookmark_id: parse_id(raw, "bookmark ID")?,
            })
        }
        other => Ok(CliCommand::BookmarksList {
            id: parse_id(other, "book ID")?,
        }),
    }
}

fn parse_notes_sub(args: &[String]) -> Result<CliCommand> {
    let first = args
        .first()
        .context("usage: librarian notes <BOOK_ID> | librarian note add|edit|delete|export ...")?;
    match first.as_str() {
        "list" | "ls" => {
            let raw = args.get(1).context("usage: librarian notes list <BOOK_ID>")?;
            Ok(CliCommand::NotesList {
                id: parse_id(raw, "book ID")?,
            })
        }
        "add" => {
            let mut id: Option<i64> = None;
            let mut page: Option<i64> = None;
            let mut file_opt: Option<PathBuf> = None;
            let mut text_parts = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a != "-" && a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-p" | "--page" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            page = Some(parse_id(&v, "page")?);
                        }
                        "--file" => {
                            file_opt = Some(PathBuf::from(take_val(args, &mut i, inline, f)?));
                        }
                        "--body" => text_parts.push(take_val(args, &mut i, inline, f)?),
                        _ => bail!("unknown option '{a}' for note add"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    text_parts.push(a.to_string());
                }
                i += 1;
            }
            let id = id.context("usage: librarian note add <BOOK_ID> [--page N] <BODY>")?;
            let body = read_text_body(&text_parts, file_opt.as_ref())?;
            Ok(CliCommand::NoteAdd { id, page, body })
        }
        "edit" | "update" => {
            let mut id: Option<i64> = None;
            let mut note_id: Option<i64> = None;
            let mut page: Option<i64> = None;
            let mut file_opt: Option<PathBuf> = None;
            let mut text_parts = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a != "-" && a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-p" | "--page" => {
                            let v = take_val(args, &mut i, inline, f)?;
                            page = Some(parse_id(&v, "page")?);
                        }
                        "--file" => {
                            file_opt = Some(PathBuf::from(take_val(args, &mut i, inline, f)?));
                        }
                        "--body" => text_parts.push(take_val(args, &mut i, inline, f)?),
                        _ => bail!("unknown option '{a}' for note edit"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else if note_id.is_none() {
                    note_id = Some(parse_id(a, "note ID")?);
                } else {
                    text_parts.push(a.to_string());
                }
                i += 1;
            }
            let id = id.context("usage: librarian note edit <BOOK_ID> <NOTE_ID> [--page N] <BODY>")?;
            let note_id = note_id.context("missing <NOTE_ID> for note edit")?;
            let body = read_text_body(&text_parts, file_opt.as_ref())?;
            Ok(CliCommand::NoteEdit {
                id,
                note_id,
                page,
                body,
            })
        }
        "delete" | "rm" | "remove" => {
            let raw_book = args
                .get(1)
                .context("usage: librarian note delete <BOOK_ID> <NOTE_ID>")?;
            let raw_note = args
                .get(2)
                .context("usage: librarian note delete <BOOK_ID> <NOTE_ID>")?;
            Ok(CliCommand::NoteDelete {
                id: parse_id(raw_book, "book ID")?,
                note_id: parse_id(raw_note, "note ID")?,
            })
        }
        "export" => {
            let mut id: Option<i64> = None;
            let mut output: Option<PathBuf> = None;
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-o" | "--output" => {
                            output = Some(PathBuf::from(take_val(args, &mut i, inline, f)?));
                        }
                        _ => bail!("unknown option '{a}' for notes export"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected argument '{a}' for notes export");
                }
                i += 1;
            }
            let id = id.context("usage: librarian notes export <BOOK_ID> [-o PATH]")?;
            Ok(CliCommand::NotesExport { id, output })
        }
        other => Ok(CliCommand::NotesList {
            id: parse_id(other, "book ID")?,
        }),
    }
}

fn parse_annotations_sub(args: &[String]) -> Result<CliCommand> {
    let Some(first) = args.first() else {
        return Ok(CliCommand::AnnotationsList);
    };
    match first.as_str() {
        "list" | "ls" => Ok(CliCommand::AnnotationsList),
        "status" | "show" | "info" => {
            let raw = args
                .get(1)
                .context("usage: librarian annotations status <BOOK_ID>")?;
            Ok(CliCommand::AnnotationsStatus {
                id: parse_id(raw, "book ID")?,
            })
        }
        "export" | "download" | "get" => {
            let mut id: Option<i64> = None;
            let mut output: Option<PathBuf> = None;
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a.starts_with('-') {
                    let (f, inline) = split_flag(a);
                    match f {
                        "-o" | "--output" => {
                            output = Some(PathBuf::from(take_val(args, &mut i, inline, f)?));
                        }
                        _ => bail!("unknown option '{a}' for annotations export"),
                    }
                } else if id.is_none() {
                    id = Some(parse_id(a, "book ID")?);
                } else {
                    bail!("unexpected argument '{a}' for annotations export");
                }
                i += 1;
            }
            let id = id.context("usage: librarian annotations export <BOOK_ID> [-o PATH]")?;
            Ok(CliCommand::AnnotationsExport { id, output })
        }
        "import" | "upload" | "set" => {
            let raw_id = args
                .get(1)
                .context("usage: librarian annotations import <BOOK_ID> <PDF_FILE>")?;
            let raw_file = args
                .get(2)
                .context("usage: librarian annotations import <BOOK_ID> <PDF_FILE>")?;
            Ok(CliCommand::AnnotationsImport {
                id: parse_id(raw_id, "book ID")?,
                file: PathBuf::from(raw_file),
            })
        }
        "discard" | "delete" | "rm" | "remove" => {
            let raw = args
                .get(1)
                .context("usage: librarian annotations discard <BOOK_ID>")?;
            Ok(CliCommand::AnnotationsDiscard {
                id: parse_id(raw, "book ID")?,
            })
        }
        other => Ok(CliCommand::AnnotationsStatus {
            id: parse_id(other, "book ID")?,
        }),
    }
}

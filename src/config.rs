use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

/// Complete runtime configuration for Librarian.
///
/// Precedence (highest to lowest):
///   1. CLI flags (`--port`, `--calibre-dir`, `--data-dir`, ...)
///   2. Environment variables (`LIBRARIAN_PORT` / `PORT`, `CALIBRE_DIR`, ...)
///   3. Built-in portable defaults
#[derive(Clone, Debug)]
pub struct Config {
    /// Socket address the HTTP server listens on inside the process/container.
    pub bind_addr: SocketAddr,
    /// Optional URL path prefix when mounted behind a reverse proxy (e.g. "/books"), "" for root.
    pub base_path: String,

    /// Root directory of the Calibre library (read-only).
    pub calibre_dir: PathBuf,
    /// Path to Calibre's `metadata.db` (defaults to `<calibre_dir>/metadata.db`).
    pub metadata_db: PathBuf,
    /// Minimum seconds between `metadata.db` mtime checks for hot-reloading.
    pub catalog_refresh_secs: u64,

    /// Base writable directory for Librarian state and caches.
    pub data_dir: PathBuf,
    /// Writable SQLite database for progress, bookmarks, favorites, and cache index.
    pub state_db: PathBuf,
    /// Directory storing on-demand converted PDFs.
    pub pdf_cache_dir: PathBuf,
    /// Directory storing generated cover thumbnails.
    pub cover_cache_dir: PathBuf,
    /// Maximum size of `pdf_cache_dir` in MiB (`0` = unlimited).
    pub max_pdf_cache_mib: u64,

    /// Static assets directory (`css/`, `js/`).
    pub static_dir: PathBuf,
    /// Mozilla PDF.js distribution directory (defaults to `<static_dir>/pdfjs`).
    pub pdfjs_dir: PathBuf,

    /// Default number of books per catalog page.
    pub page_size: usize,

    /// Maximum concurrent background format-to-PDF conversions.
    pub max_concurrent_conversions: usize,
    /// Per-book conversion timeout in seconds.
    pub conversion_timeout_secs: u64,
    /// Path/name of `ddjvu` binary (for DJVU -> PDF).
    pub ddjvu_bin: PathBuf,
    /// JPEG quality passed to `ddjvu -quality=<N>`.
    pub ddjvu_quality: u8,
    /// Path/name of `djvused` binary (for extracting DjVu outlines).
    pub djvused_bin: PathBuf,
    /// Path/name of `gs` (Ghostscript) binary (for injecting DjVu outlines into converted PDFs).
    pub gs_bin: PathBuf,
    /// Path/name of `mutool` binary (for EPUB/FB2 -> PDF).
    pub mutool_bin: PathBuf,
    /// Path/name of `ps2pdf` binary (for PS -> PDF).
    pub ps2pdf_bin: PathBuf,

    /// Allow writing an annotated copy back over the book's PDF in the Calibre library, on request.
    /// Off by default: the library stays strictly read-only.
    pub annotation_write_back: bool,
}

pub enum CliAction {
    Run(Config),
    Help(String),
}

impl Config {
    pub fn load() -> Result<CliAction> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let env_map: HashMap<String, String> = std::env::vars().collect();
        Self::from_args_and_env(&args, &env_map)
    }

    pub fn help_text() -> String {
        [
            "librarian — self-hosted Calibre web library and PDF reader",
            "",
            "USAGE:",
            "  librarian [OPTIONS]",
            "",
            "NETWORK OPTIONS:",
            "  --bind-addr <IP:PORT>            Full listen address [env: BIND_ADDR]",
            "  --host <IP>                      Listen IP [env: BIND_HOST, default: 0.0.0.0]",
            "  --port <PORT>                    Listen port [env: PORT / LIBRARIAN_CONTAINER_PORT, default: 8080]",
            "  --base-path <PREFIX>             URL subpath prefix, e.g. /books [env: BASE_PATH, default: \"\"]",
            "",
            "PATH OPTIONS:",
            "  --calibre-dir <DIR>              Calibre library root [env: CALIBRE_DIR, default: ./calibre]",
            "  --metadata-db <FILE>             Calibre metadata.db path [env: CALIBRE_METADATA_DB, default: <CALIBRE_DIR>/metadata.db]",
            "  --data-dir <DIR>                 Writable app data root [env: DATA_DIR, default: ./data]",
            "  --state-db <FILE>                App state SQLite path [env: STATE_DB_PATH, default: <DATA_DIR>/state.db]",
            "  --pdf-cache-dir <DIR>            Converted PDF cache dir [env: PDF_CACHE_DIR, default: <DATA_DIR>/pdf-cache]",
            "  --cover-cache-dir <DIR>          Cover cache dir [env: COVER_CACHE_DIR, default: <DATA_DIR>/cover-cache]",
            "  --static-dir <DIR>               Static web assets dir [env: STATIC_DIR, default: ./static]",
            "  --pdfjs-dir <DIR>                Mozilla PDF.js dist dir [env: PDFJS_DIR, default: <STATIC_DIR>/pdfjs]",
            "",
            "CONVERTER & TUNING OPTIONS:",
            "  --max-conversions <N>            Max parallel PDF conversions [env: MAX_CONCURRENT_CONVERSIONS, default: 2]",
            "  --conversion-timeout-secs <SEC>  Conversion subprocess timeout [env: CONVERSION_TIMEOUT_SECS, default: 900]",
            "  --max-pdf-cache-mib <MIB>        Max PDF cache size in MiB, 0=unlimited [env: MAX_PDF_CACHE_MIB, default: 10240]",
            "  --catalog-refresh-secs <SEC>     metadata.db change check interval [env: CATALOG_REFRESH_SECS, default: 5]",
            "  --page-size <N>                  Books per catalog page [env: PAGE_SIZE, default: 48]",
            "  --ddjvu-bin <PATH>               ddjvu executable [env: DDJVU_BIN, default: ddjvu]",
            "  --ddjvu-quality <1-100>          ddjvu JPEG quality [env: DDJVU_QUALITY, default: 85]",
            "  --djvused-bin <PATH>             djvused executable [env: DJVUSED_BIN, default: djvused]",
            "  --gs-bin <PATH>                  Ghostscript executable [env: GS_BIN, default: gs]",
            "  --mutool-bin <PATH>              mutool executable [env: MUTOOL_BIN, default: mutool]",
            "  --ps2pdf-bin <PATH>              ps2pdf executable [env: PS2PDF_BIN, default: ps2pdf]",
            "",
            "LIBRARY WRITE-BACK:",
            "  --annotation-write-back <BOOL>   Offer to write annotated PDFs into the Calibre library;",
            "                                   needs a writable library [env: ANNOTATION_WRITE_BACK, default: false]",
            "  -h, --help                       Print this help text",
        ]
        .join("\n")
    }

    pub fn from_args_and_env(
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<CliAction> {
        let mut cli: HashMap<&str, String> = HashMap::new();
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "-h" || arg == "--help" {
                return Ok(CliAction::Help(Self::help_text()));
            }
            let (flag, inline_val) = match arg.split_once('=') {
                Some((f, v)) => (f, Some(v.to_string())),
                None => (arg, None),
            };
            let known = matches!(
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
            );
            if !known {
                bail!("unknown argument '{arg}' (run with --help for usage)");
            }
            let val = match inline_val {
                Some(v) => v,
                None => {
                    i += 1;
                    args.get(i)
                        .cloned()
                        .with_context(|| format!("missing value for '{flag}'"))?
                }
            };
            cli.insert(flag, val);
            i += 1;
        }

        let pick = |flag: &str, env_keys: &[&str]| -> Option<String> {
            if let Some(v) = cli.get(flag) {
                if !v.is_empty() {
                    return Some(v.clone());
                }
            }
            for k in env_keys {
                if let Some(v) = env.get(*k) {
                    if !v.is_empty() {
                        return Some(v.clone());
                    }
                }
            }
            None
        };

        // Resolve bind_addr: explicit --bind-addr / BIND_ADDR wins unless --host or --port was explicitly passed on CLI.
        let host_ip: IpAddr = pick("--host", &["BIND_HOST", "HOST"])
            .map(|s| s.parse().with_context(|| format!("invalid host IP '{s}'")))
            .transpose()?
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

        let port: u16 = pick("--port", &["PORT", "LIBRARIAN_CONTAINER_PORT", "LIBRARIAN_PORT"])
            .map(|s| s.parse().with_context(|| format!("invalid port '{s}'")))
            .transpose()?
            .unwrap_or(8080);

        let bind_addr: SocketAddr = if cli.contains_key("--bind-addr") {
            let raw = &cli["--bind-addr"];
            raw.parse()
                .with_context(|| format!("invalid --bind-addr '{raw}'"))?
        } else if cli.contains_key("--host") || cli.contains_key("--port") {
            SocketAddr::new(host_ip, port)
        } else if let Some(raw) = env.get("BIND_ADDR").filter(|v| !v.is_empty()) {
            raw.parse()
                .with_context(|| format!("invalid BIND_ADDR '{raw}'"))?
        } else {
            SocketAddr::new(host_ip, port)
        };

        let base_path = normalize_base_path(
            &pick("--base-path", &["BASE_PATH", "LIBRARIAN_BASE_PATH"]).unwrap_or_default(),
        );

        let calibre_dir = PathBuf::from(
            pick("--calibre-dir", &["CALIBRE_DIR"]).unwrap_or_else(|| "./calibre".to_string()),
        );
        let metadata_db = pick("--metadata-db", &["CALIBRE_METADATA_DB"])
            .map(PathBuf::from)
            .unwrap_or_else(|| calibre_dir.join("metadata.db"));

        let data_dir = PathBuf::from(
            pick("--data-dir", &["DATA_DIR"]).unwrap_or_else(|| "./data".to_string()),
        );
        let state_db = pick("--state-db", &["STATE_DB_PATH"])
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("state.db"));
        let pdf_cache_dir = pick("--pdf-cache-dir", &["PDF_CACHE_DIR"])
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("pdf-cache"));
        let cover_cache_dir = pick("--cover-cache-dir", &["COVER_CACHE_DIR"])
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("cover-cache"));

        let static_dir = PathBuf::from(
            pick("--static-dir", &["STATIC_DIR"]).unwrap_or_else(|| "./static".to_string()),
        );
        let pdfjs_dir = pick("--pdfjs-dir", &["PDFJS_DIR"])
            .map(PathBuf::from)
            .unwrap_or_else(|| static_dir.join("pdfjs"));

        let catalog_refresh_secs = parse_num(
            pick("--catalog-refresh-secs", &["CATALOG_REFRESH_SECS"]),
            5u64,
            "CATALOG_REFRESH_SECS",
        )?;
        let max_pdf_cache_mib = parse_num(
            pick("--max-pdf-cache-mib", &["MAX_PDF_CACHE_MIB"]),
            10_240u64,
            "MAX_PDF_CACHE_MIB",
        )?;
        let page_size = parse_num(pick("--page-size", &["PAGE_SIZE"]), 48usize, "PAGE_SIZE")?.max(1);
        let max_concurrent_conversions = parse_num(
            pick("--max-conversions", &["MAX_CONCURRENT_CONVERSIONS"]),
            2usize,
            "MAX_CONCURRENT_CONVERSIONS",
        )?
        .max(1);
        let conversion_timeout_secs = parse_num(
            pick("--conversion-timeout-secs", &["CONVERSION_TIMEOUT_SECS"]),
            900u64,
            "CONVERSION_TIMEOUT_SECS",
        )?
        .max(5);
        let ddjvu_quality = parse_num(
            pick("--ddjvu-quality", &["DDJVU_QUALITY"]),
            85u8,
            "DDJVU_QUALITY",
        )?
        .clamp(1, 100);

        let ddjvu_bin = PathBuf::from(
            pick("--ddjvu-bin", &["DDJVU_BIN"]).unwrap_or_else(|| "ddjvu".to_string()),
        );
        let djvused_bin = PathBuf::from(
            pick("--djvused-bin", &["DJVUSED_BIN"]).unwrap_or_else(|| "djvused".to_string()),
        );
        let gs_bin = PathBuf::from(
            pick("--gs-bin", &["GS_BIN"]).unwrap_or_else(|| "gs".to_string()),
        );
        let mutool_bin = PathBuf::from(
            pick("--mutool-bin", &["MUTOOL_BIN"]).unwrap_or_else(|| "mutool".to_string()),
        );
        let ps2pdf_bin = PathBuf::from(
            pick("--ps2pdf-bin", &["PS2PDF_BIN"]).unwrap_or_else(|| "ps2pdf".to_string()),
        );

        let annotation_write_back = pick("--annotation-write-back", &["ANNOTATION_WRITE_BACK"])
            .map(|v| parse_bool(&v, "ANNOTATION_WRITE_BACK"))
            .transpose()?
            .unwrap_or(false);

        Ok(CliAction::Run(Self {
            bind_addr,
            base_path,
            calibre_dir,
            metadata_db,
            catalog_refresh_secs,
            data_dir,
            state_db,
            pdf_cache_dir,
            cover_cache_dir,
            max_pdf_cache_mib,
            static_dir,
            pdfjs_dir,
            page_size,
            max_concurrent_conversions,
            conversion_timeout_secs,
            ddjvu_bin,
            ddjvu_quality,
            djvused_bin,
            gs_bin,
            mutool_bin,
            ps2pdf_bin,
            annotation_write_back,
        }))
    }
}

fn parse_bool(raw: &str, name: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => bail!("invalid boolean value '{other}' for {name} (expected true or false)"),
    }
}

fn parse_num<T>(raw: Option<String>, default: T, name: &str) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match raw {
        Some(v) => v
            .parse::<T>()
            .with_context(|| format!("invalid numeric value '{v}' for {name}")),
        None => Ok(default),
    }
}

fn normalize_base_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_portable_without_hardcoded_host_paths() {
        let env = HashMap::new();
        let CliAction::Run(cfg) = Config::from_args_and_env(&[], &env).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cfg.bind_addr, "0.0.0.0:8080".parse().unwrap());
        assert_eq!(cfg.base_path, "");
        assert_eq!(cfg.calibre_dir, PathBuf::from("./calibre"));
        assert_eq!(cfg.metadata_db, PathBuf::from("./calibre/metadata.db"));
        assert_eq!(cfg.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg.state_db, PathBuf::from("./data/state.db"));
        assert_eq!(cfg.pdf_cache_dir, PathBuf::from("./data/pdf-cache"));
        assert_eq!(cfg.cover_cache_dir, PathBuf::from("./data/cover-cache"));
        assert_eq!(cfg.static_dir, PathBuf::from("./static"));
        assert_eq!(cfg.pdfjs_dir, PathBuf::from("./static/pdfjs"));
        assert!(!cfg.annotation_write_back, "the library stays read-only by default");
    }

    #[test]
    fn annotation_write_back_is_opt_in() {
        let mut env = HashMap::new();
        env.insert("ANNOTATION_WRITE_BACK".into(), "yes".into());
        let CliAction::Run(cfg) = Config::from_args_and_env(&[], &env).unwrap() else {
            panic!("expected Run");
        };
        assert!(cfg.annotation_write_back);

        let args = vec!["--annotation-write-back=false".to_string()];
        let CliAction::Run(cfg) = Config::from_args_and_env(&args, &env).unwrap() else {
            panic!("expected Run");
        };
        assert!(!cfg.annotation_write_back);

        env.insert("ANNOTATION_WRITE_BACK".into(), "maybe".into());
        assert!(Config::from_args_and_env(&[], &env).is_err());
    }

    #[test]
    fn cli_overrides_env_and_subpaths_derive_cleanly() {
        let mut env = HashMap::new();
        env.insert("CALIBRE_DIR".into(), "/env/calibre".into());
        env.insert("DATA_DIR".into(), "/env/data".into());
        env.insert("PORT".into(), "8085".into());
        env.insert("BASE_PATH".into(), "library/".into());

        let args = vec![
            "--calibre-dir".to_string(),
            "/custom/books".to_string(),
            "--port=9091".to_string(),
            "--host=127.0.0.1".to_string(),
            "--pdf-cache-dir".to_string(),
            "/fast-ssd/pdf-cache".to_string(),
        ];

        let CliAction::Run(cfg) = Config::from_args_and_env(&args, &env).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cfg.bind_addr, "127.0.0.1:9091".parse().unwrap());
        assert_eq!(cfg.base_path, "/library");
        assert_eq!(cfg.calibre_dir, PathBuf::from("/custom/books"));
        assert_eq!(cfg.metadata_db, PathBuf::from("/custom/books/metadata.db"));
        assert_eq!(cfg.data_dir, PathBuf::from("/env/data"));
        assert_eq!(cfg.state_db, PathBuf::from("/env/data/state.db"));
        assert_eq!(cfg.pdf_cache_dir, PathBuf::from("/fast-ssd/pdf-cache"));
        assert_eq!(cfg.cover_cache_dir, PathBuf::from("/env/data/cover-cache"));
    }
}

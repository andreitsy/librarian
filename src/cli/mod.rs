//! Librarian CLI entrypoint dispatching between direct local mode and remote HTTP mode.

pub mod args;
pub mod env_file;
pub mod format;
pub mod local;
pub mod remote;

use std::collections::HashMap;
use std::io::Write;

use anyhow::Result;

use crate::annotations::AnnotatedPdfs;
use crate::calibre::CatalogStore;
use crate::cli::args::CliRequest;
use crate::config::{CliAction, Config};
use crate::converter::PdfConverter;
use crate::routes::AppState;
use crate::state::StateStore;

/// Execute a parsed CLI request using the process environment and writing output to `out`.
pub async fn run_cli<W: Write>(req: &CliRequest, out: &mut W) -> Result<()> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env_file::load_env_defaults(&mut env, req.global.env_file.as_deref())?;
    run_cli_with_env(req, &env, out).await
}

/// Execute a parsed CLI request against an explicit environment map (also used by tests).
pub async fn run_cli_with_env<W: Write>(
    req: &CliRequest,
    env: &HashMap<String, String>,
    out: &mut W,
) -> Result<()> {
    let remote_url = if req.global.force_local {
        None
    } else {
        req.global
            .url
            .clone()
            .or_else(|| env.get("LIBRARIAN_URL").filter(|s| !s.is_empty()).cloned())
    };

    if let Some(url) = remote_url {
        return remote::run_remote(&url, &req.command, req.global.json, out).await;
    }

    let config = match Config::from_args_and_env(&req.global.config_args, env)? {
        CliAction::Run(cfg) => *cfg,
        CliAction::Help(text) => {
            writeln!(out, "{text}")?;
            return Ok(());
        }
    };

    let state = build_local_app_state(config)?;
    local::run_local(&state, &req.command, req.global.json, out).await
}

/// Initialize `AppState` for a short-lived local CLI run (without deleting temp files of a running server).
pub fn build_local_app_state(config: Config) -> Result<AppState> {
    std::fs::create_dir_all(&config.data_dir)?;
    std::fs::create_dir_all(&config.pdf_cache_dir)?;
    std::fs::create_dir_all(&config.cover_cache_dir)?;

    let state_store = StateStore::open(&config.state_db)?;
    let catalog = CatalogStore::new(
        config.metadata_db.clone(),
        config.data_dir.clone(),
        state_store.clone(),
        config.catalog_refresh_secs,
    );
    let converter = PdfConverter::new_without_cleanup(config.clone(), state_store.clone());
    let annotations = AnnotatedPdfs::new_without_cleanup(
        &config.data_dir,
        &config.calibre_dir,
        state_store.clone(),
    );

    Ok(AppState {
        config,
        catalog,
        state: state_store,
        converter,
        annotations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::args::{parse_invocation, Invocation};
    use crate::test_support::{TestApp, SAMPLE_PDF};

    fn args(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    async fn run_cmd(
        argv: &[&str],
        env: &HashMap<String, String>,
    ) -> anyhow::Result<Vec<u8>> {
        let parsed = parse_invocation(&args(argv))?;
        let Invocation::Cli(req) = parsed else {
            anyhow::bail!("expected Cli invocation, got {parsed:?}");
        };
        let mut buf = Vec::new();
        run_cli_with_env(&req, env, &mut buf).await?;
        Ok(buf)
    }

    async fn run_json(argv: &[&str], env: &HashMap<String, String>) -> serde_json::Value {
        let mut with_json: Vec<&str> = argv.to_vec();
        with_json.push("--json");
        let out = run_cmd(&with_json, env)
            .await
            .unwrap_or_else(|e| panic!("command {:?} failed: {e:#}", with_json));
        serde_json::from_slice(&out).unwrap_or_else(|e| {
            panic!(
                "invalid json from {:?}: {e}\nraw output:\n{}",
                with_json,
                String::from_utf8_lossy(&out)
            )
        })
    }

    #[test]
    fn invocation_parser_keeps_server_backwards_compatibility() {
        assert!(matches!(parse_invocation(&[]).unwrap(), Invocation::Serve { .. }));
        assert!(matches!(
            parse_invocation(&args(&["--port", "8085", "--calibre-dir", "/books"])).unwrap(),
            Invocation::Serve { .. }
        ));
        assert!(matches!(
            parse_invocation(&args(&["serve", "--port=9000"])).unwrap(),
            Invocation::Serve { .. }
        ));
        assert!(matches!(
            parse_invocation(&args(&["--help"])).unwrap(),
            Invocation::Help(_)
        ));
        assert!(matches!(
            parse_invocation(&args(&["search", "--help"])).unwrap(),
            Invocation::Help(_)
        ));
        assert!(matches!(
            parse_invocation(&args(&["help", "add"])).unwrap(),
            Invocation::Help(_)
        ));
        assert!(parse_invocation(&args(&["nonexistent-cmd"])).is_err());

        // Global flags accepted both before and after subcommand.
        let Invocation::Cli(req) = parse_invocation(&args(&[
            "--url",
            "http://127.0.0.1:8085",
            "search",
            "quantum",
            "--json",
        ]))
        .unwrap()
        else {
            panic!("expected Cli");
        };
        assert_eq!(req.global.url.as_deref(), Some("http://127.0.0.1:8085"));
        assert!(req.global.json);
    }

    async fn verify_full_cli_lifecycle(
        work_dir: &std::path::Path,
        env: &HashMap<String, String>,
        prefix: &[&str],
    ) {
        let with_prefix = |cmd: &[&str]| -> Vec<String> {
            prefix
                .iter()
                .chain(cmd.iter())
                .map(|s| s.to_string())
                .collect()
        };
        let exec = |cmd: &[&str]| {
            let owned = with_prefix(cmd);
            async move {
                let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
                run_cmd(&refs, env).await
            }
        };
        let exec_json = |cmd: &[&str]| {
            let owned = with_prefix(cmd);
            async move {
                let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
                run_json(&refs, env).await
            }
        };

        // 1. status (JSON + text)
        let st = exec_json(&["status"]).await;
        assert_eq!(st["books_total"], 2);
        assert_eq!(st["local_books_total"], 0);
        let st_txt = String::from_utf8(exec(&["status"]).await.unwrap()).unwrap();
        assert!(st_txt.contains("Books: 2 total"));

        // 2. search, show, authors, tags, series
        let found = exec_json(&["search", "quantum", "--format", "PDF"]).await;
        assert_eq!(found["total"], 1);
        assert_eq!(found["books"][0]["id"], 1);

        let shown = exec_json(&["show", "1"]).await;
        assert_eq!(shown["title"], "Quantum Notes");
        let authors = exec_json(&["authors", "jane"]).await;
        assert_eq!(authors.as_array().unwrap().len(), 1);
        let tags = exec_json(&["tags"]).await;
        assert_eq!(tags[0]["name"], "Physics");

        // 3. add local book + cover + second format
        let incoming = work_dir.join("cli-book.pdf");
        let incoming_epub = work_dir.join("cli-book.epub");
        let cover = work_dir.join("cli-cover.jpg");
        std::fs::write(&incoming, SAMPLE_PDF).unwrap();
        std::fs::write(&incoming_epub, b"PK\x03\x04cli-epub").unwrap();
        std::fs::write(&cover, b"\xff\xd8\xff\xd9").unwrap();

        // A wrong cover is noticed before anything is added.
        let (book, missing) = (incoming.to_str().unwrap(), "/nonexistent/cover.jpg");
        assert!(exec(&["add", book, "--cover", missing]).await.is_err());
        assert_eq!(exec_json(&["status"]).await["local_books_total"], 0);

        let added = exec_json(&[
            "add",
            incoming.to_str().unwrap(),
            "--title",
            "CLI Added Book",
            "--authors",
            "Emmy Noether",
            "--tags",
            "Algebra, Physics",
            "--series",
            "Collected Works",
            "--series-index",
            "3",
            "--rating",
            "5",
            "--cover",
            cover.to_str().unwrap(),
        ])
        .await;
        let new_id = added["id"].as_i64().unwrap();
        let new_id_s = new_id.to_string();
        assert_eq!(added["title"], "CLI Added Book");
        assert_eq!(added["source_origin"], "local");
        assert_eq!(added["has_cover"], true);

        let epub = incoming_epub.to_str().unwrap();
        let wrong = ["add", epub, "--book-id", &new_id_s, "--cover", missing];
        assert!(exec(&wrong).await.is_err());
        let unchanged = exec_json(&["show", &new_id_s]).await;
        assert_eq!(unchanged["formats"].as_array().unwrap().len(), 1);

        let added_fmt = exec_json(&[
            "add",
            incoming_epub.to_str().unwrap(),
            "--book-id",
            &new_id_s,
        ])
        .await;
        assert_eq!(added_fmt["formats"].as_array().unwrap().len(), 2);

        let locals = exec_json(&["search", "--status", "local"]).await;
        assert_eq!(locals["total"], 1);
        assert_eq!(locals["books"][0]["id"], new_id);

        // 4. edit metadata & reset
        let edited = exec_json(&[
            "edit",
            &new_id_s,
            "--title",
            "Edited CLI Title",
            "--tags",
            "Math",
        ])
        .await;
        assert_eq!(edited["title"], "Edited CLI Title");
        assert_eq!(edited["metadata_overridden"], true);
        let reset = exec_json(&["edit", &new_id_s, "--reset"]).await;
        assert_eq!(reset["title"], "CLI Added Book");
        assert_eq!(reset["metadata_overridden"], false);

        // 5. progress
        assert!(exec_json(&["progress", "1"]).await.is_null());
        let p = exec_json(&[
            "progress",
            "1",
            "--page",
            "5",
            "--total",
            "10",
            "--zoom",
            "1.25",
        ])
        .await;
        assert_eq!(p["current_page"], 5);
        assert_eq!(p["total_pages"], 10);
        assert_eq!(p["is_finished"], false);
        let p_fin = exec_json(&["progress", "1", "--finished"]).await;
        assert_eq!(p_fin["current_page"], 5);
        assert_eq!(p_fin["is_finished"], true);
        assert!(exec_json(&["progress", "1", "--not-opened"]).await.is_null());
        assert!(exec_json(&["progress", "1"]).await.is_null());

        // 6. favorite
        assert_eq!(exec_json(&["favorite", "1", "--on"]).await["favorite"], true);
        assert_eq!(exec_json(&["favorite", "1", "--off"]).await["favorite"], false);
        assert_eq!(exec_json(&["favorite", "1"]).await["favorite"], true);

        // 7. bookmarks
        let bm = exec_json(&["bookmark", "add", "1", "--page", "4", "--label", "Intro"]).await;
        let bm_id = bm["id"].as_i64().unwrap().to_string();
        let bms = exec_json(&["bookmarks", "1"]).await;
        assert_eq!(bms.as_array().unwrap().len(), 1);
        exec_json(&["bookmark", "delete", &bm_id]).await;
        assert!(exec_json(&["bookmarks", "1"]).await.as_array().unwrap().is_empty());

        // 8. notes CRUD + Obsidian Markdown export
        let note = exec_json(&["note", "add", "1", "--page", "3", "Hello", "**world**"]).await;
        let note_id = note["id"].as_i64().unwrap().to_string();
        assert_eq!(note["page"], 3);
        let edited_note =
            exec_json(&["note", "edit", "1", &note_id, "Updated note text"]).await;
        assert_eq!(edited_note["page"], 3, "omitting --page preserves existing page");
        assert_eq!(edited_note["body"], "Updated note text");

        let exported_md =
            String::from_utf8(exec(&["notes", "export", "1"]).await.unwrap()).unwrap();
        assert!(exported_md.contains("title: \"Quantum Notes\""));
        assert!(exported_md.contains("Updated note text"));
        let md_file = work_dir.join("exported-notes.md");
        exec(&["notes", "export", "1", "-o", md_file.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&md_file).unwrap(), exported_md);

        exec_json(&["note", "delete", "1", &note_id]).await;
        assert!(exec_json(&["notes", "1"]).await.as_array().unwrap().is_empty());

        // 9. convert book 2 (PS -> PDF)
        let conv_out = work_dir.join("converted-book2.pdf");
        let conv = exec_json(&["convert", "2", "-o", conv_out.to_str().unwrap()]).await;
        assert_eq!(conv["status"], "ready");
        assert_eq!(std::fs::read(&conv_out).unwrap(), SAMPLE_PDF);

        // 10. download (original to file, original to stdout, converted --pdf)
        let dl_file = work_dir.join("dl-book1.pdf");
        exec(&["download", "1", "-o", dl_file.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dl_file).unwrap(), SAMPLE_PDF);

        let dl_stdout = exec(&["download", "1", "--format", "PDF", "-o", "-"])
            .await
            .unwrap();
        assert_eq!(dl_stdout, SAMPLE_PDF);

        let dl_pdf2 = work_dir.join("dl-book2.pdf");
        exec(&["download", "2", "--pdf", "-o", dl_pdf2.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dl_pdf2).unwrap(), SAMPLE_PDF);

        // 11. annotations (status, import, list, export, download --annotated, discard)
        assert_eq!(exec_json(&["annotations", "status", "1"]).await["annotated"], false);
        let annot_src = work_dir.join("annotated-input.pdf");
        let annot_bytes = [SAMPLE_PDF, b"% cli-annotation\n%%EOF\n"].concat();
        std::fs::write(&annot_src, &annot_bytes).unwrap();

        let imp = exec_json(&["annotations", "import", "1", annot_src.to_str().unwrap()]).await;
        assert_eq!(imp["annotated"], true);

        let alist = exec_json(&["annotations", "list"]).await;
        assert_eq!(alist.as_array().unwrap().len(), 1);
        assert_eq!(alist[0]["book_id"], 1);

        let aexp = work_dir.join("exported-annot.pdf");
        exec(&["annotations", "export", "1", "-o", aexp.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&aexp).unwrap(), annot_bytes);

        let adl = work_dir.join("dl-annot.pdf");
        exec(&["download", "1", "--annotated", "-o", adl.to_str().unwrap()])
            .await
            .unwrap();
        assert_eq!(std::fs::read(&adl).unwrap(), annot_bytes);

        exec_json(&["annotations", "discard", "1"]).await;
        assert_eq!(exec_json(&["annotations", "status", "1"]).await["annotated"], false);

        // 12. remove (Calibre book refused, local book succeeds)
        assert!(exec(&["remove", "1"]).await.is_err());
        exec_json(&["remove", &new_id_s]).await;
        assert!(exec(&["show", &new_id_s]).await.is_err());
    }

    #[tokio::test]
    async fn cli_full_lifecycle_in_direct_local_mode() {
        let app = TestApp::new(&[]);
        let env: HashMap<String, String> = HashMap::from([
            (
                "CALIBRE_DIR".into(),
                app.state.config.calibre_dir.to_string_lossy().into_owned(),
            ),
            (
                "DATA_DIR".into(),
                app.state.config.data_dir.to_string_lossy().into_owned(),
            ),
            (
                "PDFJS_DIR".into(),
                app.state.config.pdfjs_dir.to_string_lossy().into_owned(),
            ),
            ("PS2PDF_BIN".into(), "cp".into()),
            // Ensure LIBRARIAN_URL is ignored when --local is passed.
            ("LIBRARIAN_URL".into(), "http://127.0.0.1:1".into()),
        ]);
        let work = app.dir.join("work-local");
        std::fs::create_dir_all(&work).unwrap();
        verify_full_cli_lifecycle(&work, &env, &["--local"]).await;
    }

    #[tokio::test]
    async fn cli_full_lifecycle_in_remote_http_mode() {
        let app = TestApp::new(&[]);
        let (base_url, handle) = app.start_http_server().await;
        let env = HashMap::new();
        let work = app.dir.join("work-remote");
        std::fs::create_dir_all(&work).unwrap();
        verify_full_cli_lifecycle(&work, &env, &["--url", &base_url]).await;

        // Also test LIBRARIAN_URL picked up from environment without --url flag.
        let env_url = HashMap::from([("LIBRARIAN_URL".into(), base_url)]);
        let st = run_json(&["status"], &env_url).await;
        assert_eq!(st["books_total"], 2);
        handle.abort();
    }

    #[tokio::test]
    async fn cli_loads_settings_from_explicit_env_file() {
        let app = TestApp::new(&[]);
        let env_path = app.dir.join("custom.env");
        std::fs::write(
            &env_path,
            format!(
                "CALIBRE_DIR={}\nDATA_DIR={}\nPDFJS_DIR={}\n",
                app.state.config.calibre_dir.display(),
                app.state.config.data_dir.display(),
                app.state.config.pdfjs_dir.display(),
            ),
        )
        .unwrap();

        let mut env = HashMap::new();
        env_file::load_env_defaults(&mut env, Some(&env_path)).unwrap();
        let st = run_json(&["status"], &env).await;
        assert_eq!(st["books_total"], 2);
    }
}

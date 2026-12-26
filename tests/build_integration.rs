//! Integration tests for the static site builder.

mod common;

use common::TestRepo;
use std::fs;
use std::path::Path;

/// Helper to run a build and return the output directory
async fn build_site(repo: &TestRepo) -> std::path::PathBuf {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    builder.build().await.expect("Build failed");

    output_dir
}

/// Reads a fragment file from the Pagefind index
fn read_pagefind_fragment(pagefind_dir: &Path, filename: &str) -> Option<serde_json::Value> {
    let fragment_path = pagefind_dir.join("fragment").join(filename);
    if !fragment_path.exists() {
        return None;
    }

    let data = fs::read(&fragment_path).ok()?;

    // Decompress gzip
    use std::io::Read;
    let mut decoder = flate2::read::GzDecoder::new(&data[..]);
    let mut decompressed = Vec::new();
    decoder.read_to_end(&mut decompressed).ok()?;

    // Parse JSON (skip signature prefix if present)
    let text = String::from_utf8_lossy(&decompressed);
    let json_start = text.find('{')?;
    serde_json::from_str(&text[json_start..]).ok()
}

/// Get all indexed URLs from Pagefind fragments
fn get_indexed_urls(pagefind_dir: &Path) -> Vec<String> {
    let fragment_dir = pagefind_dir.join("fragment");
    if !fragment_dir.exists() {
        return Vec::new();
    }

    let mut urls = Vec::new();
    for entry in fs::read_dir(&fragment_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|e| e == "pf_fragment")
            && let Some(json) =
                read_pagefind_fragment(pagefind_dir, entry.file_name().to_str().unwrap())
            && let Some(url) = json.get("url").and_then(|v| v.as_str())
        {
            urls.push(url.to_string());
        }
    }
    urls.sort();
    urls
}

// ============================================================================
// Build output tests
// ============================================================================

#[tokio::test]
async fn test_build_creates_html_for_markdown() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World\n\nThis is a test.");

    let output = build_site(&repo).await;

    // Should create readme/index.html
    let html_path = output.join("readme").join("index.html");
    assert!(html_path.exists(), "Expected {:?} to exist", html_path);

    let html = fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("<h1 id=\"hello-world\">Hello World</h1>"));
    assert!(html.contains("This is a test."));
}

/// A static build renders a data fence (```csv, …) as a table.
/// "Update charts and tables" belongs to the app window: a published report
/// never shows it, whatever the note's frontmatter calls itself.
#[tokio::test]
async fn test_build_never_offers_report_updates() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "july.md",
        "---\ntype: report\nserver_mode: true\ngui_mode: true\nreport_update: true\n---\n\n\
         # July\n\n```ledgeline-report\nbal expenses\n```\n",
    );
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("july/index.html")).unwrap();
    assert!(html.contains("\"reportUpdate\": false,"), "{html}");
}

#[tokio::test]
async fn test_build_renders_data_fences_as_tables() {
    let repo = TestRepo::new();
    repo.create_markdown("data.md", "# Data\n\n```psv\nname|qty\npen|1,200\n```\n");

    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("data").join("index.html")).unwrap();
    assert!(html.contains("<table class=\"mbr-data-table\">"), "{html}");
    assert!(
        html.contains("<tr><td>pen</td><td class=\"mbr-num\">1,200</td></tr>"),
        "{html}"
    );
    assert!(!html.contains("language-psv"), "{html}");
}

/// `.markdown` notes are built by default, at the same trailing-slash URL a
/// `.md` note gets, and link to each other through it.
#[tokio::test]
async fn test_build_renders_markdown_extension_notes() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/guide.markdown",
        "# Guide\n\nSee [the other](other.markdown).\n",
    );
    repo.create_markdown("notes/other.markdown", "# Other\n");

    let output = build_site(&repo).await;

    let html = fs::read_to_string(output.join("notes/guide/index.html")).unwrap();
    assert!(html.contains("<h1 id=\"guide\">Guide</h1>"), "{html}");
    assert!(html.contains("href=\"../other/\""), "{html}");
    assert!(output.join("notes/other/index.html").exists());
    assert!(
        !output.join("notes/guide.markdown").exists(),
        "a note is a page, not a copied asset"
    );
}

/// `foo.md` and `foo.markdown` share `/foo/`: the build writes the `.md` one
/// (the first configured extension, which the server serves too), and
/// `site.json` lists one page for the URL.
#[tokio::test]
async fn test_build_same_url_siblings_prefer_md() {
    let repo = TestRepo::new();
    repo.create_markdown("foo.md", "# From md\n");
    repo.create_markdown("foo.markdown", "# From markdown\n");

    let output = build_site(&repo).await;

    let html = fs::read_to_string(output.join("foo/index.html")).unwrap();
    assert!(html.contains("From md"), "{html}");
    assert!(!html.contains("From markdown"), "{html}");
    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr/site.json")).unwrap()).unwrap();
    let foo_pages: Vec<&serde_json::Value> = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|file| file["url_path"] == "/foo/")
        .collect();
    assert_eq!(foo_pages.len(), 1, "{foo_pages:?}");
    assert_eq!(foo_pages[0]["raw_path"], "foo.md");
}

#[tokio::test]
async fn test_build_embeds_bare_giphy_url_without_network() {
    // Regression: no-network embeds (Giphy) must render in static builds even at
    // the build-default oembed timeout of 0 (which skips network fetches). The
    // bare URL should become a giphy-embed figure, not a plain <a> hotlink.
    let repo = TestRepo::new();
    repo.create_markdown(
        "index.md",
        "# Gallery\n\nhttps://giphy.com/gifs/cat-funny-CAxbo8KC2A0y4\n",
    );

    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        oembed_timeout_ms: 0, // build default: network fetches disabled
        ..Default::default()
    };
    let output_dir = repo.path().join("build");
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    // index.md at the root renders to build/index.html
    let html = fs::read_to_string(output_dir.join("index.html")).unwrap();
    assert!(
        html.contains("giphy-embed"),
        "expected a giphy embed, got:\n{html}"
    );
    assert!(
        !html.contains(r#"<a href="https://giphy.com"#),
        "bare giphy URL should not remain a plain hotlink, got:\n{html}"
    );
}

/// Section pages list subfolders in the sidebar's order (index title else
/// name, case-insensitive). They used to come straight out of a `HashSet`, so
/// the order changed from one build of an unchanged repo to the next.
#[tokio::test]
async fn test_build_section_pages_sort_subfolders_like_the_sidebar() {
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
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("lib").join("index.html")).unwrap();
    let listed: Vec<&str> = html
        .split("<h2>Folders</h2>")
        .nth(1)
        .and_then(|s| s.split("</section>").next())
        .unwrap_or_default()
        .split("<strong>")
        .skip(1)
        .filter_map(|s| s.split("</strong>").next())
        .collect();
    assert_eq!(listed, ["zoo", "Alpha", "beta", "delta", "Gamma"]);
}

#[tokio::test]
async fn test_build_creates_section_pages() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_markdown("docs/tutorial.md", "# Tutorial");

    let output = build_site(&repo).await;

    // Should create docs/index.html (section page)
    let section_path = output.join("docs").join("index.html");
    assert!(
        section_path.exists(),
        "Expected section page at {:?}",
        section_path
    );

    let html = fs::read_to_string(&section_path).unwrap();
    assert!(html.contains("guide") || html.contains("Guide"));
    assert!(html.contains("tutorial") || html.contains("Tutorial"));
}

#[tokio::test]
async fn test_build_sets_static_mode() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // Should have serverMode: false
    assert!(
        html.contains("\"serverMode\": false"),
        "Expected serverMode: false in output"
    );
    assert!(
        !html.contains("\"serverMode\": true"),
        "Should not have serverMode: true"
    );
}

#[tokio::test]
async fn test_build_omits_find_bar() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // The find bar is GUI-only. Builds never set gui_mode, so the
    // `{% if gui_mode %}` gate in _footer.html must keep it out of every
    // static page -- otherwise it ships to every site mbr builds.
    assert!(
        !html.contains("mbr-find-bar"),
        "Static builds must not ship the GUI-only find bar"
    );
    assert!(
        html.contains("\"guiMode\": false"),
        "Expected guiMode: false in output"
    );
}

#[tokio::test]
async fn test_build_omits_external_link_handler() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test\n\n[out](https://example.com/)");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // `<mbr-link-enhancement>` intercepts link clicks and asks the host process
    // to hand the URL to the operating system. A built site is read in an
    // ordinary browser that already does that, and the site may be published
    // anywhere, so the element must not ship. `_display_enhancements.html`
    // mounted it ungated on every markdown page until this was closed.
    assert!(
        !html.contains("mbr-link-enhancement"),
        "Static builds must not ship the GUI-only external-link handler"
    );
}

#[tokio::test]
async fn test_build_head_includes_graph_depth() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // The default graph_depth flows into the __MBR_CONFIG__ head script.
    assert!(
        html.contains("\"graphDepth\": 2"),
        "Expected graphDepth: 2 in built HTML"
    );
}

/// The flashcard options apply to static builds too: Concentric runs
/// session-only there and the indicators read history already in the page.
#[tokio::test]
async fn test_build_head_includes_flashcard_options() {
    let repo = TestRepo::new();
    repo.create_markdown("deck.md", "---\ntype: flashcard\n---\n# Deck\n\nQ\n: A\n");

    let output = build_site(&repo).await;

    let html = fs::read_to_string(output.join("deck").join("index.html")).unwrap();
    assert!(html.contains("\"flashcardsConcentricThreshold\": 0.7,"));
    assert!(html.contains("\"flashcardsProgressIndicators\": true,"));
}

/// Deck backgrounds in a static build are relative to the page, so a
/// published site works under any path prefix: the note's own value is
/// resolved against the note, the config's against the site root.
#[tokio::test]
async fn test_build_head_resolves_slide_backgrounds_relative_to_the_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "talks/2026/deck.md",
        "---\ntype: slides\nslides:\n  background_image: img/bg.png\n---\n\n# One\n",
    );
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        slides: mbr::slides::SlideSettings {
            background_image: Some("/images/default.jpg".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let output = repo.path().join("build");
    mbr::build::Builder::new(config, output.clone())
        .expect("Failed to create builder")
        .build()
        .await
        .expect("Build failed");

    let html = fs::read_to_string(
        output
            .join("talks")
            .join("2026")
            .join("deck")
            .join("index.html"),
    )
    .unwrap();
    // `/talks/2026/deck/` is three levels deep.
    assert!(
        html.contains(r#""slides": {"background_image":"../../../images/default.jpg"},"#),
        "config background not relativized"
    );
    assert!(
        html.contains(r#""slidesPage": {"background_image":"../img/bg.png"},"#),
        "note background not resolved against the note"
    );
}

/// The task browser is server/GUI only: its index is built by reading live
/// files, which a published static site does not have. Every page kind must
/// therefore advertise `tasksEnabled: false`, no matter what the config says.
#[tokio::test]
async fn test_build_head_disables_tasks() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");
    repo.create_markdown("docs/guide.md", "# Guide");

    let output = build_site(&repo).await;

    for page in [
        output.join("index.html"),              // home
        output.join("test").join("index.html"), // markdown page
        output.join("docs").join("index.html"), // section page
        output.join("docs").join("guide").join("index.html"),
    ] {
        let html = fs::read_to_string(&page).unwrap();
        assert!(
            html.contains("\"tasksEnabled\": false"),
            "Expected tasksEnabled: false in {}",
            page.display()
        );
    }
}

#[tokio::test]
async fn test_build_no_incomplete_spans_by_default() {
    // Static builds default mark_incomplete=false; published sites must not
    // contain mbr-incomplete spans unless the user explicitly opts in.
    let repo = TestRepo::new();
    repo.create_markdown(
        "drafts.md",
        "# Drafts\n\nTK rewrite this paragraph.\n\n- TODO finish item\n",
    );

    let output = build_site(&repo).await;

    let html_path = output.join("drafts").join("index.html");
    let html = fs::read_to_string(&html_path).expect("rendered html");
    assert!(
        !html.contains("mbr-incomplete"),
        "Default build should not include mbr-incomplete spans: {html}"
    );
}

#[tokio::test]
async fn test_build_incomplete_spans_when_opted_in() {
    // When mark_incomplete is forced on (e.g., via CLI/config), the build
    // should emit the spans.
    let repo = TestRepo::new();
    repo.create_markdown(
        "drafts.md",
        "# Drafts\n\nTK rewrite this paragraph.\n\nNormal paragraph.",
    );

    let mut config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    config.mark_incomplete = Some(true);

    let output_dir = repo.path().join("build");
    let builder = mbr::build::Builder::new(config, output_dir.clone()).expect("builder");
    builder.build().await.expect("build");

    let html_path = output_dir.join("drafts").join("index.html");
    let html = fs::read_to_string(&html_path).expect("rendered html");
    assert!(
        html.contains(r#"<span class="mbr-incomplete""#),
        "Opted-in build should include mbr-incomplete spans: {html}"
    );
    // The wrapper doubles as the deep-link target the task browser points at;
    // `TK rewrite this paragraph.` is on line 3 of the fixture.
    assert!(
        html.contains(r#"id="mbr-marker-3""#),
        "Opted-in build should anchor the marker to its source line: {html}"
    );
}

// ============================================================================
// Pagefind indexing tests
// ============================================================================

#[tokio::test]
async fn test_pagefind_index_created() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test Page");

    let output = build_site(&repo).await;

    // Should create pagefind directory
    let pagefind_dir = output.join(".mbr").join("pagefind");
    assert!(
        pagefind_dir.exists(),
        "Expected Pagefind directory at {:?}",
        pagefind_dir
    );

    // Should have entry file
    let entry_file = pagefind_dir.join("pagefind-entry.json");
    assert!(entry_file.exists(), "Expected pagefind-entry.json");

    // Should have pagefind.js
    let js_file = pagefind_dir.join("pagefind.js");
    assert!(js_file.exists(), "Expected pagefind.js");
}

#[tokio::test]
async fn test_pagefind_indexes_markdown_pages() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# README\n\nProject documentation.");
    repo.create_markdown("guide.md", "# Guide\n\nHow to use.");

    let output = build_site(&repo).await;

    let pagefind_dir = output.join(".mbr").join("pagefind");
    let urls = get_indexed_urls(&pagefind_dir);

    assert!(
        urls.iter().any(|u| u.contains("readme")),
        "Expected readme to be indexed: {:?}",
        urls
    );
    assert!(
        urls.iter().any(|u| u.contains("guide")),
        "Expected guide to be indexed: {:?}",
        urls
    );
}

#[tokio::test]
async fn test_pagefind_excludes_mbr_directory() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");
    // The .mbr directory is created automatically by TestRepo

    let output = build_site(&repo).await;

    let pagefind_dir = output.join(".mbr").join("pagefind");
    let urls = get_indexed_urls(&pagefind_dir);

    // No URL should contain .mbr
    for url in &urls {
        assert!(
            !url.contains(".mbr"),
            "Unexpected .mbr URL in index: {}",
            url
        );
    }
}

#[tokio::test]
async fn test_pagefind_page_count_matches() {
    let repo = TestRepo::new();
    repo.create_markdown("one.md", "# One");
    repo.create_markdown("two.md", "# Two");
    repo.create_markdown("three.md", "# Three");

    let output = build_site(&repo).await;

    let entry_path = output
        .join(".mbr")
        .join("pagefind")
        .join("pagefind-entry.json");
    let entry: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&entry_path).unwrap()).unwrap();

    // Should have at least 4 pages (3 markdown + 1 home page)
    let page_count = entry["languages"]["en"]["page_count"].as_i64().unwrap();
    assert!(
        page_count >= 4,
        "Expected at least 4 pages, got {}",
        page_count
    );
}

// ============================================================================
// KaTeX asset tests
// ============================================================================

/// Regression test: KaTeX renders in server/GUI mode because
/// serve_default_file() also serves KATEX_FILES, but the static build's
/// `.mbr` step only mirrored DEFAULT_FILES. That gap meant the CSS, JS, and
/// WOFF2 fonts were never written, so <mbr-katex>'s fetch of
/// `.mbr/katex.min.css` (and the CSS's relative `fonts/…` urls) 404'd and math
/// never rendered. The build must write these assets, including the nested
/// `fonts/` subdirectory.
#[tokio::test]
async fn test_build_writes_katex_assets() {
    let repo = TestRepo::new();
    repo.create_markdown("math.md", "# Math\n\n$$E = mc^2$$");

    let output = build_site(&repo).await;

    let css = output.join(".mbr").join("katex.min.css");
    let js = output.join(".mbr").join("katex.min.js");
    let font = output
        .join(".mbr")
        .join("fonts")
        .join("KaTeX_Main-Regular.woff2");

    assert!(css.exists(), "Expected KaTeX CSS at {:?}", css);
    assert!(js.exists(), "Expected KaTeX JS at {:?}", js);
    assert!(font.exists(), "Expected KaTeX font at {:?}", font);
}

/// The AsciiMath converter `<mbr-katex>` loads for ```` ```asciimath ````
/// fences must be in a static site's `.mbr/`, beside KaTeX, and the page must
/// carry the display-math div it converts.
#[tokio::test]
async fn test_build_writes_asciimath2tex_asset() {
    let repo = TestRepo::new();
    repo.create_markdown("math.md", "# Math\n\n```asciimath\nx^2\n```\n");

    let output = build_site(&repo).await;

    let js = output.join(".mbr").join("asciimath2tex.min.js");
    assert!(js.exists(), "Expected asciimath2tex at {:?}", js);
    let page = fs::read_to_string(output.join("math").join("index.html")).unwrap();
    assert!(
        page.contains("<div class=\"math math-display math-asciimath\">x^2\n</div>"),
        "{page}"
    );
}

// ============================================================================
// Directory exclusion tests
// ============================================================================

#[tokio::test]
async fn test_build_excludes_node_modules() {
    let repo = TestRepo::new();
    repo.create_dir("node_modules");
    repo.create_markdown("node_modules/package.md", "# Package");
    repo.create_markdown("readme.md", "# README");

    let output = build_site(&repo).await;

    // node_modules should not be in output
    assert!(
        !output.join("node_modules").exists(),
        "node_modules should be excluded"
    );

    // But readme should exist
    assert!(output.join("readme").join("index.html").exists());
}

#[tokio::test]
async fn test_build_excludes_hidden_directories() {
    let repo = TestRepo::new();
    repo.create_dir(".hidden");
    repo.create_markdown(".hidden/secret.md", "# Secret");
    repo.create_markdown("public.md", "# Public");

    let output = build_site(&repo).await;

    // .hidden should not be indexed (already skipped in scanning)
    let pagefind_dir = output.join(".mbr").join("pagefind");
    let urls = get_indexed_urls(&pagefind_dir);

    for url in &urls {
        assert!(
            !url.contains("hidden"),
            "Hidden directories should be excluded: {}",
            url
        );
        assert!(
            !url.contains("secret"),
            "Hidden files should be excluded: {}",
            url
        );
    }
}

// ============================================================================
// Static Mode Configuration Tests
// ============================================================================

#[tokio::test]
async fn test_build_includes_components() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // Should include the components script
    assert!(
        html.contains("mbr-components.min.js"),
        "Expected mbr-components.min.js script reference in HTML"
    );
}

#[tokio::test]
async fn test_build_creates_site_json() {
    let repo = TestRepo::new();
    repo.create_markdown("one.md", "# One");
    repo.create_markdown("two.md", "# Two");

    let output = build_site(&repo).await;

    // Should create site.json in .mbr directory
    let site_json_path = output.join(".mbr").join("site.json");
    assert!(
        site_json_path.exists(),
        "Expected site.json at {:?}",
        site_json_path
    );

    let content = fs::read_to_string(&site_json_path).unwrap();
    let body: serde_json::Value = serde_json::from_str(&content).unwrap();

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
}

#[tokio::test]
async fn test_build_site_json_includes_frontmatter() {
    let repo = TestRepo::new();

    // Create file with frontmatter - use direct file creation to avoid HashMap key issues
    let content = r#"---
title: My Title
tags: rust, web
---

Content here."#;
    std::fs::write(repo.path().join("tagged.md"), content).unwrap();

    let output = build_site(&repo).await;

    let site_json_path = output.join(".mbr").join("site.json");
    let content = fs::read_to_string(&site_json_path).unwrap();
    let body: serde_json::Value = serde_json::from_str(&content).unwrap();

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

// ============================================================================
// Pagefind metadata tests
// ============================================================================

#[tokio::test]
async fn test_html_contains_pagefind_body_attribute() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test Page\n\nSome content here.");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // Main content should have data-pagefind-body
    assert!(
        html.contains("data-pagefind-body"),
        "Expected data-pagefind-body in output"
    );
}

#[tokio::test]
async fn test_html_contains_pagefind_ignore_on_navigation() {
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test Page");

    let output = build_site(&repo).await;

    let html_path = output.join("test").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    // Header and footer should be ignored
    assert!(
        html.contains("data-pagefind-ignore"),
        "Expected data-pagefind-ignore in output"
    );
}

// ============================================================================
// Error page tests
// ============================================================================

#[tokio::test]
async fn test_build_generates_404_html() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    // Should create 404.html at root
    let error_page_path = output.join("404.html");
    assert!(
        error_page_path.exists(),
        "Expected 404.html to be generated at {:?}",
        error_page_path
    );
}

#[tokio::test]
async fn test_build_404_html_contains_error_structure() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("404.html")).unwrap();

    // Should contain error page structure
    assert!(
        html.contains("404"),
        "404.html should contain error code. Got: {}",
        &html[..500.min(html.len())]
    );
    assert!(
        html.contains("Not Found"),
        "404.html should contain 'Not Found' text"
    );
}

/// Reads a built page.
fn read_page(path: &std::path::Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Builds `repo` with `base_url` set (`None` keeps the default).
async fn build_site_with_base_url(repo: &TestRepo, base_url: Option<&str>) -> std::path::PathBuf {
    let mut config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    if let Some(base_url) = base_url {
        config.base_url = base_url.to_string();
    }
    let output_dir = repo.path().join("build");
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");
    output_dir
}

/// A host serves 404.html at the missing URL (`/a/b/c/`), so a depth-relative
/// `.mbr/` would name `/a/b/c/.mbr/` and the page would load nothing. Its
/// assets, site root and home link are anchored at `base_url` instead.
#[tokio::test]
async fn test_build_404_html_anchors_assets_at_the_site_root() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;
    let html = read_page(&output.join("404.html"));

    assert!(
        html.contains(r#"href="/.mbr/theme.css""#),
        "404.html should load theme.css from /.mbr/. Got: {html}"
    );
    assert!(
        html.contains(r#"src="/.mbr/components/mbr-components.min.js""#),
        "404.html should load the components from /.mbr/"
    );
    assert!(
        html.contains(r#""basePath": "/","#),
        "404.html's basePath should be the site root"
    );
    assert!(
        !html.contains(r#""./.mbr/"#)
            && !html.contains(r#""../.mbr/"#)
            && !html.contains(r#"".mbr/"#),
        "404.html should carry no depth-relative asset URL"
    );
    assert!(
        html.contains(r#"<a href="/" role="button" class="outline">Home</a>"#),
        "404.html's Home link should be the site root"
    );
    assert!(
        html.contains("\"serverMode\": false"),
        "404.html should have serverMode: false for static builds"
    );
}

#[tokio::test]
async fn test_build_404_html_honours_base_url() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    // Normalized: no leading or trailing slash is needed.
    let output = build_site_with_base_url(&repo, Some("my-repo")).await;
    let html = read_page(&output.join("404.html"));

    assert!(html.contains(r#"href="/my-repo/.mbr/theme.css""#));
    assert!(html.contains(r#"src="/my-repo/.mbr/components/mbr-components.min.js""#));
    assert!(html.contains(r#""basePath": "/my-repo/","#));
    assert!(html.contains(r#"<a href="/my-repo/" role="button" class="outline">Home</a>"#));
    assert!(
        !html.contains(r#""/.mbr/"#),
        "no asset URL should escape the deployment prefix"
    );

    // Every other page stays depth-relative, so it works under any prefix.
    let readme = read_page(&output.join("readme").join("index.html"));
    assert!(readme.contains(r#"href="../.mbr/theme.css""#));
    assert!(!readme.contains("/my-repo/"));
}

/// Regression: 404.html anchors its links at `base_url` (`/my-repo/`), and the
/// link check resolved `/my-repo/` against the output folder itself, so every
/// build with a `base_url` reported the 404 page's Home link as broken (fatal
/// under `--fail-on-broken-links`). The output is served at `base_url`, so a
/// root-relative link outside it would 404 once deployed: the tag pages' back
/// buttons were `/tags/` and `/`, and now go through `relative_root`.
#[tokio::test]
async fn test_build_link_check_honours_base_url() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "readme.md",
        "---\ntags: [demo]\n---\n# Hello World\n\n[Guide](docs/guide.md)",
    );
    repo.create_markdown("docs/guide.md", "# Guide");

    let mut config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    config.base_url = "/my-repo/".to_string();
    let output_dir = repo.path().join("build");
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    let stats = builder.build().await.expect("Build failed");

    let html = read_page(&output_dir.join("404.html"));
    assert!(html.contains(r#"<a href="/my-repo/" role="button" class="outline">Home</a>"#));
    let tag_page = read_page(&output_dir.join("tags").join("demo").join("index.html"));
    assert!(tag_page.contains(r#"<a href="../../tags/" role="button""#));
    let tag_index = read_page(&output_dir.join("tags").join("index.html"));
    assert!(tag_index.contains(r#"<a href="../" role="button""#));
    assert_eq!(
        stats.broken_links, 0,
        "links must resolve under base_url, got {}",
        stats.broken_links
    );
}

#[tokio::test]
async fn test_build_refuses_an_invalid_base_url() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        base_url: "https://example.com/my-repo/".to_string(),
        ..Default::default()
    };
    let builder = mbr::build::Builder::new(config, repo.path().join("build"))
        .expect("Failed to create builder");
    let err = builder
        .build()
        .await
        .expect_err("an invalid base_url must fail the build");
    assert!(format!("{err:?}").contains("InvalidBaseUrl"), "{err:?}");
}

#[tokio::test]
async fn test_build_404_html_has_not_found_suggestions() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("404.html")).unwrap();
    assert!(
        html.contains("<mbr-not-found-suggestions"),
        "404.html should carry the suggestions element"
    );
    // Its chunk ships with the site.
    assert!(output.join(".mbr/components/mbr-not-found.min.js").exists());
}

#[tokio::test]
async fn test_build_404_html_includes_navigation() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("404.html")).unwrap();

    // Should have navigation elements
    assert!(
        html.contains("Go Back") || html.contains("history.back"),
        "404.html should have a back button"
    );
    assert!(html.contains("Home"), "404.html should have a home link");
    // Should include search component or search tip
    assert!(
        html.contains("mbr-search") || html.contains("search"),
        "404.html should include search functionality"
    );
}

// ============================================================================
// Theme tests
// ============================================================================

/// Helper to run a build with a specific theme
async fn build_site_with_theme(repo: &TestRepo, theme: &str) -> std::path::PathBuf {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        theme: theme.to_string(),
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    builder.build().await.expect("Build failed");

    output_dir
}

#[tokio::test]
async fn test_build_uses_default_theme() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    // Check that pico.min.css exists
    let pico_path = output.join(".mbr").join("pico.min.css");
    assert!(pico_path.exists(), "pico.min.css should be created");

    // Should have substantial content
    let pico_css = fs::read_to_string(&pico_path).unwrap();
    assert!(
        pico_css.len() > 1000,
        "pico.min.css should have substantial content"
    );
}

#[tokio::test]
async fn test_build_uses_color_theme() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site_with_theme(&repo, "amber").await;

    let pico_path = output.join(".mbr").join("pico.min.css");
    assert!(pico_path.exists(), "pico.min.css should be created");

    let pico_css = fs::read_to_string(&pico_path).unwrap();
    assert!(pico_css.len() > 1000, "amber theme should have content");
}

#[tokio::test]
async fn test_build_uses_fluid_theme() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site_with_theme(&repo, "fluid.jade").await;

    let pico_path = output.join(".mbr").join("pico.min.css");
    assert!(pico_path.exists(), "pico.min.css should be created");

    let pico_css = fs::read_to_string(&pico_path).unwrap();
    assert!(
        pico_css.len() > 1000,
        "fluid.jade theme should have content"
    );
}

#[tokio::test]
async fn test_build_invalid_theme_falls_back_to_default() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    // Invalid theme should fall back to default (with warning)
    let output = build_site_with_theme(&repo, "invalid-theme").await;

    let pico_path = output.join(".mbr").join("pico.min.css");
    assert!(
        pico_path.exists(),
        "pico.min.css should be created even with invalid theme"
    );

    let pico_css = fs::read_to_string(&pico_path).unwrap();
    assert!(
        pico_css.len() > 1000,
        "fallback theme should have valid content"
    );
}

// ============================================================================
// Link tracking tests (links.json file generation)
// ============================================================================

#[tokio::test]
async fn test_build_creates_links_json_files() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Page\n\n[Link to Other](other/)");
    repo.create_markdown("other.md", "# Other Page");

    let output = build_site(&repo).await;

    // Should create links.json for each page
    let page_links = output.join("page").join("links.json");
    assert!(
        page_links.exists(),
        "Expected links.json at {:?}",
        page_links
    );

    let other_links = output.join("other").join("links.json");
    assert!(
        other_links.exists(),
        "Expected links.json at {:?}",
        other_links
    );
}

#[tokio::test]
async fn test_build_links_json_contains_outbound_links() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "source.md",
        "# Source\n\n[Internal](target/)\n\n[External](https://example.com)",
    );
    repo.create_markdown("target.md", "# Target");

    let output = build_site(&repo).await;

    let links_path = output.join("source").join("links.json");
    let content = fs::read_to_string(&links_path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&content).unwrap();

    let outbound = json["outbound"].as_array().unwrap();

    // Should have internal link
    let has_internal = outbound
        .iter()
        .any(|l| l["to"].as_str().unwrap().contains("target"));
    assert!(
        has_internal,
        "Should have internal link to target: {:?}",
        outbound
    );

    // Should have external link
    let has_external = outbound
        .iter()
        .any(|l| l["to"].as_str().unwrap().contains("example.com"));
    assert!(has_external, "Should have external link: {:?}", outbound);
}

/// Regression: the static build published each outbound link's *raw*,
/// file-relative destination (`editing-frontmatter/` on `/modes/editing/`),
/// while every client reads `to` as a site-absolute page URL — so from any page
/// below the root the info panel, the fuzzy-nav "links out" list and the link
/// graph pointed at the wrong page. `to` must be what the server publishes.
#[tokio::test]
async fn test_build_links_json_outbound_targets_are_site_absolute() {
    let repo = TestRepo::new();
    let expected = common::create_link_resolution_fixture(&repo);

    let output = build_site(&repo).await;

    for (page, targets) in expected {
        let file = output.join(page.trim_start_matches('/')).join("links.json");
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            common::outbound_targets(&json),
            targets,
            "outbound targets of {page}"
        );
    }

    // Backlinks are inverted from the same resolved targets.
    let editing: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join("modes/editing/links.json")).unwrap())
            .unwrap();
    let mut from: Vec<&str> = editing["inbound"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["from"].as_str().unwrap())
        .collect();
    from.sort_unstable();
    assert_eq!(from, ["/", "/modes/"]);
}

#[tokio::test]
async fn test_build_links_json_contains_inbound_links() {
    let repo = TestRepo::new();
    // Create source that links to target
    repo.create_markdown("source.md", "# Source\n\n[Go to Target](target/)");
    repo.create_markdown("target.md", "# Target Page");

    let output = build_site(&repo).await;

    // Check target's links.json for inbound link from source
    let links_path = output.join("target").join("links.json");
    let content = fs::read_to_string(&links_path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&content).unwrap();

    let inbound = json["inbound"].as_array().unwrap();

    let has_inbound = inbound
        .iter()
        .any(|l| l["from"].as_str().unwrap().contains("source"));
    assert!(
        has_inbound,
        "Target should have inbound link from source: {:?}",
        inbound
    );
}

#[tokio::test]
async fn test_build_links_json_bidirectional() {
    let repo = TestRepo::new();
    // Create two pages that link to each other
    repo.create_markdown("alpha.md", "# Alpha\n\n[Go to Beta](beta/)");
    repo.create_markdown("beta.md", "# Beta\n\n[Go to Alpha](alpha/)");

    let output = build_site(&repo).await;

    // Check alpha's links
    let alpha_links_path = output.join("alpha").join("links.json");
    let alpha_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&alpha_links_path).unwrap()).unwrap();

    // Alpha should have outbound to beta
    let alpha_outbound = alpha_json["outbound"].as_array().unwrap();
    assert!(
        alpha_outbound
            .iter()
            .any(|l| l["to"].as_str().unwrap().contains("beta")),
        "Alpha should have outbound link to beta"
    );

    // Alpha should have inbound from beta
    let alpha_inbound = alpha_json["inbound"].as_array().unwrap();
    assert!(
        alpha_inbound
            .iter()
            .any(|l| l["from"].as_str().unwrap().contains("beta")),
        "Alpha should have inbound link from beta"
    );
}

#[tokio::test]
async fn test_build_links_json_includes_anchors() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "page.md",
        "# Page\n\n[Section Link](other/#important-section)",
    );
    repo.create_markdown("other.md", "# Other\n\n## Important Section");

    let output = build_site(&repo).await;

    let links_path = output.join("page").join("links.json");
    let content = fs::read_to_string(&links_path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&content).unwrap();

    let outbound = json["outbound"].as_array().unwrap();
    let link = outbound
        .iter()
        .find(|l| l["to"].as_str().unwrap().contains("other"));
    assert!(link.is_some(), "Should have link to other");

    let anchor = link.unwrap()["anchor"].as_str();
    assert!(
        anchor.is_some() && anchor.unwrap().contains("important"),
        "Link should preserve anchor: {:?}",
        link
    );
}

/// Helper to run a build with link tracking disabled
async fn build_site_no_link_tracking(repo: &TestRepo) -> std::path::PathBuf {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        link_tracking: false, // Disabled
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    builder.build().await.expect("Build failed");

    output_dir
}

#[tokio::test]
async fn test_build_no_links_json_when_disabled() {
    let repo = TestRepo::new();
    repo.create_markdown("page.md", "# Page\n\n[Link](other/)");
    repo.create_markdown("other.md", "# Other");

    let output = build_site_no_link_tracking(&repo).await;

    // Should NOT create links.json files when tracking is disabled
    let page_links = output.join("page").join("links.json");
    assert!(
        !page_links.exists(),
        "links.json should not exist when link tracking is disabled"
    );

    let other_links = output.join("other").join("links.json");
    assert!(
        !other_links.exists(),
        "links.json should not exist when link tracking is disabled"
    );
}

// ============================================================================
// Broken link detection tests
// ============================================================================

/// Helper to run a build and return both output directory and stats
async fn build_site_with_stats(repo: &TestRepo) -> (std::path::PathBuf, mbr::BuildStats) {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    let stats = builder.build().await.expect("Build failed");

    (output_dir, stats)
}

#[tokio::test]
async fn test_build_detects_broken_internal_links() {
    let repo = TestRepo::new();
    // Create a page with a broken link to a non-existent page (absolute path)
    repo.create_markdown("page.md", "# Page\n\n[Broken link](/missing/)");

    let (_output, stats) = build_site_with_stats(&repo).await;

    // Should detect the broken link
    assert_eq!(
        stats.broken_links, 1,
        "Expected 1 broken link, got {}",
        stats.broken_links
    );
}

/// Static output has no server to redirect a non-canonical URL, so the
/// trailing slash has to be right at render time. An extension-less markdown
/// target must get it; an extension-less *static* file must not.
#[tokio::test]
async fn test_build_extensionless_link_targets_are_distinguished() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n[Page](../folder/file)\n\n[License](../LICENSE)\n\n[Makefile](Makefile)",
    );
    repo.create_markdown("folder/file.md", "# File\n\n[Sibling](sibling.md)");
    repo.create_markdown("folder/sibling.md", "# Sibling");
    repo.create_static_file("LICENSE", b"MIT");
    repo.create_static_file("docs/Makefile", b"all:");

    let (output, stats) = build_site_with_stats(&repo).await;

    let guide = fs::read_to_string(output.join("docs/guide/index.html")).unwrap();
    assert!(
        guide.contains(r#"href="../../folder/file/""#),
        "extension-less markdown target must carry its trailing slash:\n{guide}"
    );
    assert!(
        guide.contains(r#"href="../../LICENSE""#) && !guide.contains(r#"href="../../LICENSE/""#),
        "an extension-less static file must not gain a trailing slash:\n{guide}"
    );
    assert!(
        guide.contains(r#"href="../Makefile""#) && !guide.contains(r#"href="../Makefile/""#),
        "a sibling static file must not gain a trailing slash:\n{guide}"
    );

    // The cascade: the page the link lands on emits its own relative link, and
    // that one only resolves because the first hop was canonical.
    let file = fs::read_to_string(output.join("folder/file/index.html")).unwrap();
    assert!(
        file.contains(r#"href="../sibling/""#),
        "the landed page's sibling link:\n{file}"
    );

    assert_eq!(
        stats.broken_links, 0,
        "a correctly transformed site has no broken links"
    );
}

/// Every spelling of a page or folder link builds with zero broken links and
/// slash-terminated hrefs. `[](/abc)` used to be relativized slashless
/// (`../../abc`, indistinguishable from the authored `[](../abc)`) and reported
/// "points at a page but has no trailing slash"; a folder without an index note
/// was reported the same way, although the server's `errors.json` accepts it.
#[tokio::test]
async fn test_build_every_page_link_spelling_is_canonical_and_clean() {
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
    repo.create_markdown("rooted.md", "# Rooted\n\n[abc](/abc)\n");

    let (output, stats) = build_site_with_stats(&repo).await;

    let page = fs::read_to_string(output.join("notes/page/index.html")).unwrap();
    for href in [
        r#"href="../../abc/""#,
        r#"href="../../abc/#part""#,
        r#"href="../../abc/?x=1#part""#,
        r#"href="../../withindex/""#,
        r#"href="../../noindex/""#,
        r#"href="../../LICENSE""#,
    ] {
        assert!(page.contains(href), "missing {href}:\n{page}");
    }
    for slashless in [
        r#"href="../../abc""#,
        r#"href="../../withindex""#,
        r#"href="../../noindex""#,
        r#"href="../../LICENSE/""#,
    ] {
        assert!(!page.contains(slashless), "found {slashless}:\n{page}");
    }
    let rooted = fs::read_to_string(output.join("rooted/index.html")).unwrap();
    assert!(rooted.contains(r#"href="../abc/""#), "{rooted}");

    assert_eq!(
        stats.broken_links, 0,
        "every spelling is a working link, got {}",
        stats.broken_links
    );

    // The build's backlinks see the root-relative-only link too.
    let links: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join("abc/links.json")).unwrap()).unwrap();
    let sources: Vec<&str> = links["inbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["from"].as_str())
        .collect();
    assert!(
        sources.contains(&"/rooted/") && sources.contains(&"/notes/page/"),
        "/abc/ backlinks: {sources:?}"
    );
}

/// A slashless href to a section listing (a folder without an index note)
/// that the transform did not write — an unquoted raw-HTML value — is not a
/// broken link: the listing links root-anchored, so nothing breaks. The
/// server's `errors.json` judges it the same way.
#[tokio::test]
async fn test_build_accepts_slashless_listing_link() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n<a href=../../noindex>listing</a>\n",
    );
    repo.create_markdown("noindex/one.md", "# One");

    let (_output, stats) = build_site_with_stats(&repo).await;

    assert_eq!(stats.broken_links, 0, "got {}", stats.broken_links);
}

/// The build's own checker must see the defect too. `<dir>/index.html` exists,
/// so an existence-only check waves a slashless page link through — and static
/// hosting has no redirect to repair it.
#[tokio::test]
async fn test_build_detects_page_link_without_trailing_slash() {
    let repo = TestRepo::new();
    // An unquoted raw-HTML value bypasses the link transform, which is how a
    // hand-authored non-canonical URL reaches the output. (A quoted one would
    // be transformed — and, written page-relative like this, gain a third
    // `../` and be reported as escaping the root instead.)
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n<a href=../../folder/file>no slash</a>\n",
    );
    repo.create_markdown("folder/file.md", "# File");

    let (output, stats) = build_site_with_stats(&repo).await;
    let guide = fs::read_to_string(output.join("docs/guide/index.html")).unwrap();
    assert!(guide.contains("href=../../folder/file>"), "{guide}");

    assert_eq!(
        stats.broken_links, 1,
        "a page link with no trailing slash must be reported, got {}",
        stats.broken_links
    );
}

/// mbr's own `?path=`-driven viewer routes are addressed by query, not by a
/// file, so the build's checker must leave them alone the way the server's
/// `errors.json` checker does. The slashless spelling is the one a hand author
/// writes, and it used to be reported (it lands on the generated
/// `.mbr/videos/` directory without its trailing slash). The genuinely missing
/// sibling pins that ordinary validation still runs on the same page.
#[tokio::test]
async fn test_build_skips_mbr_viewer_query_routes() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        "# Guide\n\n\
         <a href=\"/.mbr/videos?path=%2Fvideos%2Fdemo.mp4\">slashless viewer</a>\n\
         <a href=\"/.mbr/videos/?path=%2Fvideos%2Fdemo.mp4\">canonical viewer</a>\n\
         <a href=\"../../.mbr/pdfs?path=%2Fdocs%2Freport.pdf\">relative viewer</a>\n\
         <a href=\"/.mbr/audio?t=3&path=%2Fmusic%2Ftrack.mp3\">audio viewer</a>\n\n\
         [Watch](/.mbr/videos?path=%2Fvideos%2Fdemo.mp4)\n\n\
         [Broken](/missing/)\n",
    );

    let (_output, stats) = build_site_with_stats(&repo).await;

    assert_eq!(
        stats.broken_links, 1,
        "only the genuinely missing page may be reported, got {}",
        stats.broken_links
    );
}

/// Links out of the repository (`~/…`, a `../` chain above the root) point at
/// the shipped `.mbr/outside/` page, relativized, and are not broken links;
/// the page's own file is written; no absolute local path reaches the output.
#[tokio::test]
async fn test_build_points_outside_links_at_the_shipped_page() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "notes/projects.md",
        "# Projects\n\n[todo](~/src/ledgeline/TODO.md)\n\n[above](../../elsewhere/x.md)\n\n\
         [Broken](/missing/)\n",
    );

    let (output, stats) = build_site_with_stats(&repo).await;
    let page = fs::read_to_string(output.join("notes/projects/index.html")).unwrap();
    assert!(
        page.contains(r#"href="../../.mbr/outside/?path=~/src/ledgeline/TODO.md""#),
        "{page}"
    );
    assert!(
        page.contains(r#"href="../../.mbr/outside/?path=../elsewhere/x.md""#),
        "a build names a `../` escape relative to the root, never absolutely:\n{page}"
    );
    let root = repo.path().canonicalize().unwrap();
    assert!(
        !page.contains(&*root.parent().unwrap().to_string_lossy()),
        "no local absolute path in a published page"
    );
    let viewer = fs::read_to_string(output.join(".mbr/outside/index.html")).unwrap();
    assert!(viewer.contains("<mbr-outside-link>"), "{viewer}");
    assert_eq!(
        stats.broken_links, 1,
        "only the genuinely missing page is broken, got {}",
        stats.broken_links
    );
}

/// A `..` chain that climbs out of the output directory produced no diagnostic
/// while the resolver silently clamped it.
#[tokio::test]
async fn test_build_detects_link_escaping_the_site_root() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "docs/guide.md",
        // Unquoted, so it reaches the output as written: a quoted one is an
        // outside link, pointed at `.mbr/outside/` and not reported.
        "# Guide\n\n<a href=../../../../escape/target/>out</a>\n",
    );

    let (_output, stats) = build_site_with_stats(&repo).await;

    assert_eq!(
        stats.broken_links, 1,
        "a link escaping the site root must be reported, got {}",
        stats.broken_links
    );
}

/// Regression for the double-compensated backlink target: `docs/beta.md` is
/// served at `/docs/beta/`, so resolving its already-transformed `../alpha/`
/// with the page's own `is_index_file` strips the last URL segment twice and
/// files the backlink on `/alpha/`. Deliberately one folder deep — at the
/// repository root the clamp on an above-root `..` cancels the extra hop and
/// the bug disappears.
#[tokio::test]
async fn test_build_backlinks_resolve_inside_a_subfolder() {
    let repo = TestRepo::new();
    repo.create_markdown("docs/alpha.md", "# Alpha");
    repo.create_markdown("docs/beta.md", "# Beta\n\n[Alpha](alpha.md)");

    let output = build_site(&repo).await;

    let links: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join("docs/alpha/links.json")).expect("links.json for alpha"),
    )
    .unwrap();
    let sources: Vec<&str> = links["inbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["from"].as_str())
        .collect();
    assert_eq!(
        sources,
        vec!["/docs/beta/"],
        "docs/beta.md links to docs/alpha.md, so the backlink belongs on \
         /docs/alpha/: {links:?}"
    );

    // `/alpha/` is where the bug filed it, and no such page exists.
    assert!(
        !output.join("alpha").join("index.html").exists(),
        "/alpha/ is not a page; a backlink filed there is unreachable"
    );
}

#[tokio::test]
async fn test_build_no_false_positives_for_valid_links() {
    let repo = TestRepo::new();
    // Create pages with valid internal links
    repo.create_markdown("page.md", "# Page\n\n[Valid link](other/)");
    repo.create_markdown("other.md", "# Other");

    let (_, stats) = build_site_with_stats(&repo).await;

    // Should not report broken links for valid links
    assert_eq!(
        stats.broken_links, 0,
        "Expected 0 broken links, got {}",
        stats.broken_links
    );
}

#[tokio::test]
async fn test_build_ignores_external_links() {
    let repo = TestRepo::new();
    // Create a page with external links (should be ignored in validation)
    repo.create_markdown(
        "page.md",
        r#"# Page

[External HTTPS](https://example.com)
[External HTTP](http://example.com)
[Email](mailto:test@example.com)
[Phone](tel:+1234567890)
"#,
    );

    let (_, stats) = build_site_with_stats(&repo).await;

    // External links should be ignored (not counted as broken)
    assert_eq!(
        stats.broken_links, 0,
        "Expected 0 broken links for external links, got {}",
        stats.broken_links
    );
}

#[tokio::test]
async fn test_build_validates_relative_links() {
    let repo = TestRepo::new();
    repo.create_dir("docs");
    // Create a page with relative links (one valid, one broken)
    repo.create_markdown(
        "docs/page.md",
        "# Page\n\n[Valid](../readme/)\n[Broken](../missing/)",
    );
    repo.create_markdown("readme.md", "# Readme");

    let (_, stats) = build_site_with_stats(&repo).await;

    // Should detect the one broken relative link
    assert_eq!(
        stats.broken_links, 1,
        "Expected 1 broken link, got {}",
        stats.broken_links
    );
}

#[tokio::test]
async fn test_build_skip_link_checks() {
    let repo = TestRepo::new();
    // Create a page with broken links
    repo.create_markdown("page.md", "# Page\n\n[Broken](missing/)");

    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        skip_link_checks: true, // Skip link validation
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    let stats = builder.build().await.expect("Build failed");

    // When skip_link_checks is true, no links should be checked
    assert_eq!(
        stats.broken_links, 0,
        "Expected 0 broken links when skipping checks, got {}",
        stats.broken_links
    );
}

#[tokio::test]
async fn test_build_validates_symlinked_assets() {
    let repo = TestRepo::new();

    // Create a static folder with an asset
    repo.create_dir("static/images");
    repo.create_static_file("static/images/logo.png", b"fake image data");

    // Create a page linking to the symlinked asset
    repo.create_markdown("page.md", "# Page\n\n![Logo](/images/logo.png)");

    let (_, stats) = build_site_with_stats(&repo).await;

    // The symlinked asset should be valid
    assert_eq!(
        stats.broken_links, 0,
        "Expected 0 broken links for symlinked assets, got {}",
        stats.broken_links
    );
}

// ============================================================================
// Media viewer page tests
// ============================================================================

#[tokio::test]
async fn test_build_generates_media_viewer_pages() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    // Should create media viewer pages under .mbr
    let videos_page = output.join(".mbr/videos/index.html");
    assert!(
        videos_page.exists(),
        "Expected videos viewer page at {:?}",
        videos_page
    );

    let pdfs_page = output.join(".mbr/pdfs/index.html");
    assert!(
        pdfs_page.exists(),
        "Expected PDFs viewer page at {:?}",
        pdfs_page
    );

    let audio_page = output.join(".mbr/audio/index.html");
    assert!(
        audio_page.exists(),
        "Expected audio viewer page at {:?}",
        audio_page
    );
}

#[tokio::test]
async fn test_build_media_viewer_pages_have_correct_media_type() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    // Check videos page has video media type
    let videos_html = fs::read_to_string(output.join(".mbr/videos/index.html")).unwrap();
    assert!(
        videos_html.contains("mediaType: \"video\"")
            || videos_html.contains("media-type=\"video\""),
        "Videos page should have video media type"
    );

    // Check PDFs page has pdf media type
    let pdfs_html = fs::read_to_string(output.join(".mbr/pdfs/index.html")).unwrap();
    assert!(
        pdfs_html.contains("mediaType: \"pdf\"") || pdfs_html.contains("media-type=\"pdf\""),
        "PDFs page should have pdf media type"
    );

    // Check audio page has audio media type
    let audio_html = fs::read_to_string(output.join(".mbr/audio/index.html")).unwrap();
    assert!(
        audio_html.contains("mediaType: \"audio\"") || audio_html.contains("media-type=\"audio\""),
        "Audio page should have audio media type"
    );
}

#[tokio::test]
async fn test_build_media_viewer_pages_use_relative_paths() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    let videos_html = fs::read_to_string(output.join(".mbr/videos/index.html")).unwrap();

    // Should use relative paths to .mbr/ assets from depth 2
    // The page is at .mbr/videos/index.html, so it needs ../../.mbr/ to reach root
    assert!(
        videos_html.contains("../../.mbr/") || videos_html.contains("../.mbr/"),
        "Media viewer page should use relative paths to assets"
    );

    // Should have serverMode: false for static build
    assert!(
        videos_html.contains("\"serverMode\": false")
            || videos_html.contains("\"serverMode\":false"),
        "Media viewer page should have serverMode: false for static builds"
    );
}

#[tokio::test]
async fn test_build_media_viewer_pages_include_navigation() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello World");

    let output = build_site(&repo).await;

    let videos_html = fs::read_to_string(output.join(".mbr/videos/index.html")).unwrap();

    // Should have back navigation (parent_path)
    assert!(
        videos_html.contains("Back") || videos_html.contains("Home"),
        "Media viewer page should have navigation"
    );

    // Should have breadcrumbs
    assert!(
        videos_html.contains("breadcrumb") || videos_html.contains("Home"),
        "Media viewer page should have breadcrumbs"
    );
}

// ============================================================================
// Tag page path traversal tests
// ============================================================================

/// Helper to run a build with tag pages enabled and return the output directory
async fn build_site_with_tags(repo: &TestRepo) -> std::path::PathBuf {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        build_tag_pages: true,
        tag_sources: vec![mbr::config::TagSource {
            field: "tags".to_string(),
            label: None,
            label_plural: None,
        }],
        ..Default::default()
    };
    let output_dir = repo.path().join("build");

    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    builder.build().await.expect("Build failed");

    output_dir
}

#[tokio::test]
async fn test_tag_with_leading_slash_does_not_escape_output_dir() {
    let repo = TestRepo::new();

    // Create a markdown file with a tag that starts with /
    // This previously caused path traversal: output_dir.join("/pol/_phenomena")
    // would replace the base path entirely on Unix
    repo.create_markdown(
        "article.md",
        "---\ntitle: Test Article\ntags:\n  - /pol/_phenomena\n---\n\nSome content.",
    );

    let output = build_site_with_tags(&repo).await;

    // The tag page should be created INSIDE the output directory (sanitized)
    // not at the root filesystem path
    let safe_tag_path = output
        .join("tags")
        .join("pol/_phenomena")
        .join("index.html");

    // The important thing is that no file was created outside the output dir
    // Check that /pol/_phenomena/index.html does NOT exist at filesystem root
    assert!(
        !Path::new("/pol/_phenomena/index.html").exists(),
        "Tag page should NOT be written to root filesystem"
    );

    // The sanitized path should exist inside output dir
    // (after stripping leading slash, /pol/_phenomena becomes pol/_phenomena)
    if safe_tag_path.exists() {
        let content = fs::read_to_string(&safe_tag_path).unwrap();
        assert!(
            content.contains("html"),
            "Tag page should contain valid HTML"
        );
    }
}

#[tokio::test]
async fn test_tag_with_dotdot_does_not_escape_output_dir() {
    let repo = TestRepo::new();

    // A tag with .. path components should not escape the output directory
    repo.create_markdown(
        "article.md",
        "---\ntitle: Test\ntags:\n  - ../../etc/shadow\n---\n\nContent.",
    );

    let output = build_site_with_tags(&repo).await;

    // The tag value after sanitization: ../../etc/shadow -> etc/shadow
    // So the path should be output/tags/etc/shadow/index.html
    assert!(
        !Path::new("/etc/shadow/index.html").exists(),
        "Tag page should NOT escape to /etc/"
    );

    // Should stay within output dir
    let safe_path = output.join("tags").join("etc/shadow").join("index.html");
    // If it exists, it should be inside the output dir
    if safe_path.exists() {
        assert!(
            safe_path.starts_with(&output),
            "Tag page must be inside output directory"
        );
    }
}

#[tokio::test]
async fn test_normal_tags_still_generate_pages() {
    let repo = TestRepo::new();

    repo.create_markdown(
        "article.md",
        "---\ntitle: Test\ntags:\n  - rust\n  - programming\n---\n\nContent.",
    );

    let output = build_site_with_tags(&repo).await;

    // Normal tag pages should still be generated
    let rust_tag = output.join("tags").join("rust").join("index.html");
    assert!(rust_tag.exists(), "Tag page for 'rust' should exist");

    let prog_tag = output.join("tags").join("programming").join("index.html");
    assert!(prog_tag.exists(), "Tag page for 'programming' should exist");

    // Tag source index should exist
    let tags_index = output.join("tags").join("index.html");
    assert!(tags_index.exists(), "Tags index page should exist");
}

// ============================================================================
// Link tracking + static file symlink tests
// ============================================================================

#[tokio::test]
async fn test_static_file_not_shadowed_by_link_tracking() {
    let repo = TestRepo::new();

    // Create a PDF file in pdfs/ directory
    repo.create_static_file("pdfs/example.pdf", b"%PDF-1.4 fake pdf content");

    // Create a markdown file that links to the PDF
    repo.create_markdown(
        "page.md",
        "# My Page\n\nCheck out [this PDF](/pdfs/example.pdf).",
    );

    // Build with link tracking enabled (default)
    let output = build_site(&repo).await;

    // The PDF should be symlinked, not turned into a directory
    let pdf_path = output.join("pdfs").join("example.pdf");
    assert!(pdf_path.exists(), "PDF file should exist in build output");
    assert!(
        !pdf_path.is_dir(),
        "PDF path should be a file (symlink), not a directory created by link tracking"
    );

    // No links.json should exist for the static file
    let links_json = output.join("pdfs").join("example.pdf").join("links.json");
    assert!(
        !links_json.exists(),
        "links.json should not be created for static files"
    );
}

// ============================================================================
// Tag page generation + manual link tests
// ============================================================================

#[tokio::test]
async fn test_tag_page_exists_when_linked_manually() {
    let repo = TestRepo::new();

    // Page A has a tag in frontmatter
    repo.create_markdown(
        "article.md",
        "---\ntitle: Article\ntags:\n  - mytag\n---\n\nSome content.",
    );

    // Page B manually links to the tag page
    repo.create_markdown(
        "index.md",
        "# Home\n\nSee articles tagged [mytag](/tags/mytag/).",
    );

    let output = build_site_with_tags(&repo).await;

    // The tag page should exist
    let tag_page = output.join("tags").join("mytag").join("index.html");
    assert!(
        tag_page.exists(),
        "Tag page for 'mytag' should be generated"
    );

    // The tag index page should exist
    let tag_index = output.join("tags").join("index.html");
    assert!(tag_index.exists(), "Tags index page should exist");
}

// ============================================================================
// Readability Scores (window.extendedMeta)
// ============================================================================

#[tokio::test]
async fn test_build_injects_readability_scores() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "article.md",
        "# Article\n\nThis is a simple test. It has several short sentences. \
         The quick brown fox jumps over the lazy dog. Another sentence follows.\n",
    );

    let output = build_site(&repo).await;

    let html_path = output.join("article").join("index.html");
    assert!(html_path.exists(), "Expected {:?} to exist", html_path);
    let html = fs::read_to_string(&html_path).unwrap();

    assert!(
        html.contains("\"fleschReadingEase\":"),
        "Static build should include fleschReadingEase in extendedMeta"
    );
    assert!(
        html.contains("\"fleschKincaidGrade\":"),
        "Static build should include fleschKincaidGrade in extendedMeta"
    );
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
async fn test_build_readability_scores_null_for_code_only() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "code-only.md",
        "```rust\nfn main() { println!(\"hello\"); }\n```\n",
    );

    let output = build_site(&repo).await;

    let html_path = output.join("code-only").join("index.html");
    let html = fs::read_to_string(&html_path).unwrap();

    assert!(
        html.contains("\"fleschReadingEase\": null"),
        "FRE should render as null for a code-only document"
    );
    assert!(
        html.contains("\"fleschKincaidGrade\": null"),
        "FKGL should render as null for a code-only document"
    );
}

// ============================================================================
// Static build guarantee: per-page error surface must never leak into output
// ============================================================================

/// Recursively collect every regular file under `root`.
fn walk_all_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Follow into directories only (don't chase symlinks to foreign trees).
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if meta.file_type().is_file() {
                out.push(path);
            }
        }
    }
    out
}

#[tokio::test]
async fn test_build_output_contains_no_errors_json_files() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "readme.md",
        "# Hello\n\n[link](./other/)\n\n![img](./img.png)",
    );
    repo.create_markdown("other.md", "# Other");

    let output = build_site(&repo).await;

    let all_files = walk_all_files(&output);
    let errors_json_files: Vec<_> = all_files
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| f == "errors.json")
        })
        .collect();

    assert!(
        errors_json_files.is_empty(),
        "static build must not emit errors.json files (found {:?})",
        errors_json_files
    );
}

#[tokio::test]
async fn test_build_output_does_not_reference_mbr_page_errors() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello");
    repo.create_markdown("docs/page.md", "# Doc page");

    let output = build_site(&repo).await;

    for file in walk_all_files(&output) {
        // Only inspect HTML files; .mbr/ built assets contain the compiled JS
        // which legitimately defines the custom element class.
        let Some(ext) = file.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext != "html" {
            continue;
        }

        let content = fs::read_to_string(&file).unwrap_or_default();
        assert!(
            !content.contains("<mbr-page-errors"),
            "built HTML at {:?} must not contain <mbr-page-errors>, found: {}",
            file,
            content
                .lines()
                .find(|l| l.contains("<mbr-page-errors"))
                .unwrap_or("")
        );
    }
}

#[tokio::test]
async fn test_build_counts_frontmatter_parse_errors() {
    let repo = TestRepo::new();
    // Valid page (no error) plus a page with invalid YAML frontmatter
    // (`*` list markers with TAB indentation).
    repo.create_markdown("good.md", "# Good\n\nFine.");
    repo.create_markdown(
        "bad.md",
        "---\ntitle: Bad\nstyle: slides\ntags:\n\t* presentation\n\t* ai\n---\n# Bad\n",
    );

    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    let output_dir = repo.path().join("build");
    let builder = mbr::build::Builder::new(config, output_dir).expect("Failed to create builder");
    let stats = builder.build().await.expect("Build failed");

    assert!(
        stats.frontmatter_errors >= 1,
        "expected at least one frontmatter parse error, got {}",
        stats.frontmatter_errors
    );
}

// ============================================================================
// Typed relationships (genealogy fixture)
// ============================================================================

/// Absolute path to the committed genealogy fixture.
fn genealogy_fixture_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/genealogy")
}

/// Build the genealogy fixture into a fresh temp output dir. The `TempDir`
/// guard is returned so it outlives the assertions.
async fn build_genealogy() -> (tempfile::TempDir, std::path::PathBuf) {
    let out = tempfile::TempDir::new().expect("temp output dir");
    let output_dir = out.path().join("build");
    let config = mbr::Config {
        root_dir: genealogy_fixture_path(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");
    (out, output_dir)
}

#[tokio::test]
async fn test_build_writes_relationships_into_links_json() {
    let (_guard, output) = build_genealogy().await;

    let links_path = output.join("people").join("john").join("links.json");
    let body: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&links_path).expect("john links.json")).unwrap();

    let rels = body["relationships"]
        .as_array()
        .expect("relationships array");
    assert!(
        rels.iter()
            .any(|r| r["neighbor"] == "/people/george/" && r["predicate"] == "parent"),
        "John's build links.json should include parent George"
    );
    let mary = rels
        .iter()
        .find(|r| r["neighbor"] == "/people/mary/")
        .expect("mary edge");
    assert_eq!(mary["predicate"], "spouse");
    assert_eq!(mary["attributes"]["married"], "1948-06-01");
}

#[tokio::test]
async fn test_build_site_json_has_relationships() {
    let (_guard, output) = build_genealogy().await;

    let site_path = output.join(".mbr").join("site.json");
    let body: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&site_path).expect("site.json")).unwrap();

    // relationship_types registry present.
    let types = body["relationship_types"]
        .as_array()
        .expect("relationship_types");
    assert!(
        types
            .iter()
            .any(|t| t["name"] == "spouse" && t["symmetric"] == true)
    );

    // Per-note relationships attached.
    let files = body["markdown_files"].as_array().expect("markdown_files");
    let alice = files
        .iter()
        .find(|f| f["url_path"] == "/people/alice/")
        .expect("alice entry");
    let alice_rels = alice["relationships"].as_array().expect("alice rels");
    // Alice's parents (John, Mary) are derived from edges declared elsewhere.
    assert!(
        alice_rels
            .iter()
            .any(|r| r["predicate"] == "parent" && r["neighbor"] == "/people/john/"),
        "Alice should have derived parent John in site.json"
    );
}

#[tokio::test]
async fn test_build_person_infobox_and_aliases() {
    let (_guard, output) = build_genealogy().await;

    // Mary's page renders the contact card (portrait / birthplace / aliases).
    // The card lives inside `data-pagefind-body` so its text is also indexed
    // for static search.
    let mary_html = fs::read_to_string(output.join("people").join("mary").join("index.html"))
        .expect("mary index.html");
    // The root-relative portrait is relativized for the static page's depth,
    // like every other link on it (`/` is entity-escaped by Tera).
    assert!(
        mary_html.contains(r#"<img class="mbr-contact-card-avatar" src="../../people/mary.jpg""#),
        "Mary's page should render the portrait img element: {mary_html}"
    );
    assert!(
        mary_html.contains("Cheyenne, WY"),
        "Mary's page should show her birthplace"
    );
    assert!(
        mary_html.contains("<span>aka Mary Doe</span>"),
        "Mary's page should list her alias (maiden/married name)"
    );
    // Static builds leave the backlink count to the browser.
    assert!(mary_html.contains("<mbr-contact-backlinks></mbr-contact-backlinks>"));

    // Mary's site.json frontmatter carries the `aliases` array verbatim.
    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr").join("site.json")).unwrap())
            .unwrap();
    let files = site["markdown_files"].as_array().expect("markdown_files");
    let mary = files
        .iter()
        .find(|f| f["url_path"] == "/people/mary/")
        .expect("mary entry");
    let aliases = mary["frontmatter"]["aliases"]
        .as_array()
        .expect("aliases array in Mary's frontmatter");
    assert!(
        aliases.iter().any(|a| a == "Mary Doe"),
        "Mary's frontmatter aliases should include 'Mary Doe'"
    );
}

/// The static `site.json` is published with the site, so contact details must
/// never reach it — while the page that owns them still shows them.
#[tokio::test]
async fn test_build_site_json_omits_contact_details() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        concat!(
            "---\n",
            "type: person\n",
            "title: Jane Doe\n",
            "died: 2010-08-05\n",
            "emails:\n",
            "  work: jane@abc.example\n",
            "phones:\n",
            "  - mobile: \"+1 303 555 0100\"\n",
            "addresses: \"1 Main St\"\n",
            "---\n",
            "Notes.\n",
        ),
    );
    let output = build_site(&repo).await;

    let site_text = fs::read_to_string(output.join(".mbr").join("site.json")).unwrap();
    for secret in [
        "jane@abc.example",
        "555 0100",
        "1 Main St",
        "\"emails",
        "\"phones",
    ] {
        assert!(
            !site_text.contains(secret),
            "{secret} leaked into site.json"
        );
    }
    let site: serde_json::Value = serde_json::from_str(&site_text).unwrap();
    let jane = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/people/jane/")
        .expect("jane");
    assert_eq!(jane["frontmatter"]["dates.death"], "2010-08-05");
    assert_eq!(jane["frontmatter"]["died"], "2010-08-05", "legacy key kept");

    let html = fs::read_to_string(output.join("people").join("jane").join("index.html")).unwrap();
    assert!(html.contains("jane@abc.example"));
}

/// A relative `image` is written relative to the note's folder, but the page
/// is served one level deeper (`/people/jane/`); the card must rewrite it the
/// way body images are, or the portrait 404s. Also: a wikilinked company links
/// to the organization note with a page-relative URL.
#[tokio::test]
async fn test_build_contact_card_relative_image_and_company_link() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        "---\ntype: person\ntitle: Jane\nimage: images/jane.jpg\ncompany: \"[[Acme Corp]]\"\n---\nHi.\n",
    );
    repo.create_markdown(
        "orgs/acme.md",
        "---\ntype: organization\ntitle: Acme Corp\n---\nCo.\n",
    );
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("people").join("jane").join("index.html")).unwrap();
    assert!(
        html.contains(r#"src="../images/jane.jpg""#),
        "portrait must resolve from /people/jane/: {html}"
    );
    assert!(
        html.contains(r#"<a href="../../orgs/acme/">Acme Corp</a>"#),
        "company link: {html}"
    );

    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr").join("site.json")).unwrap())
            .unwrap();
    let files = site["markdown_files"].as_array().unwrap();
    let jane = files
        .iter()
        .find(|f| f["url_path"] == "/people/jane/")
        .unwrap();
    let employer = jane["relationships"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["predicate"] == "employer")
        .expect("implied employer edge in site.json");
    assert_eq!(employer["neighbor"], "/orgs/acme/");
    assert_eq!(employer["derived"], true);
}

/// The card's Relationships section in a static build: the same index rows as
/// the server, with page-relative links that land on a built page.
#[tokio::test]
async fn test_build_contact_card_relationships_section() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        "---\ntype: person\ntitle: Jane Doe\nrelationships:\n  - {type: spouse, to: \"[[John Doe]]\"}\n---\nHi.\n",
    );
    repo.create_markdown(
        "people/john.md",
        "---\ntype: person\ntitle: John Doe\n---\n",
    );
    repo.create_markdown(
        "family/george.md",
        "---\ntype: person\ntitle: George\nrelationships:\n  - {type: parent, to: \"[[Jane Doe]]\"}\n---\n",
    );
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("people").join("jane").join("index.html")).unwrap();
    assert!(
        html.contains(concat!(
            r#"<span class="mbr-contact-card-label">Child</span>"#,
            r#"<span class="mbr-contact-card-relation"><a href="../../family/george/">George</a></span>"#,
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<a href="../../people/john/">John Doe</a>"#),
        "{html}"
    );
    // `../../family/george/` from `/people/jane/` is the built page.
    assert!(
        output
            .join("family")
            .join("george")
            .join("index.html")
            .is_file()
    );
}

/// Regression: the organization declares `employee` and its URL
/// (`/people/acme/`) sorts before the person's, so the aggregated edge keeps
/// the org's direction and endpoint text — the card must still link the
/// person's wikilinked `company`. The person's `type` also carries stray
/// whitespace, which must gate the charts the same way it gates the card.
#[tokio::test]
async fn test_build_company_link_when_org_declares_employee_and_type_has_whitespace() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "people/jane.md",
        "---\ntype: \" person \"\ntitle: Jane Doe\ncompany: \"[[acme]]\"\n---\nHi.\n",
    );
    repo.create_markdown(
        "people/acme.md",
        "---\ntype: organization\ntitle: Acme\nrelationships:\n  - type: employee\n    to: \"[[Jane Doe]]\"\n---\nCo.\n",
    );
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("people").join("jane").join("index.html")).unwrap();
    assert!(
        html.contains(r#"<a href="../../people/acme/">acme</a>"#),
        "company link: {html}"
    );
    assert!(
        html.contains("<mbr-genealogy></mbr-genealogy>"),
        "whitespace around `type` must not hide the charts: {html}"
    );
    assert!(html.contains(r#"<body class="person">"#), "{html}");

    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr").join("site.json")).unwrap())
            .unwrap();
    let jane = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/people/jane/")
        .unwrap();
    assert_eq!(
        jane["frontmatter"]["type"], "person",
        "site.json carries the trimmed type"
    );
}

#[tokio::test]
async fn test_build_person_page_has_genealogy_element() {
    let (_guard, output) = build_genealogy().await;

    // Person pages get the d3 genealogy chart element, not the removed
    // mermaid relationships element.
    let john_html = fs::read_to_string(output.join("people").join("john").join("index.html"))
        .expect("john index.html");
    assert!(
        john_html.contains("<mbr-genealogy"),
        "Built person page should contain <mbr-genealogy>: {john_html}"
    );
    assert!(
        !john_html.contains("<mbr-relationships"),
        "Built person page must not contain the removed <mbr-relationships> element"
    );
}

#[tokio::test]
async fn test_build_nonperson_typed_page_has_no_graph_element() {
    // Typed non-person notes lost the inline graph entirely. Uses a fresh
    // TestRepo so the shared genealogy fixture stays untouched.
    let repo = TestRepo::new();
    repo.create_markdown(
        "gandalf.md",
        "---\ntype: character\ntitle: Gandalf\n---\n\n# Gandalf\n\nA wizard.\n",
    );

    let output = build_site(&repo).await;

    let html =
        fs::read_to_string(output.join("gandalf").join("index.html")).expect("gandalf index.html");
    assert!(
        !html.contains("<mbr-genealogy"),
        "Typed non-person page must not contain <mbr-genealogy>: {html}"
    );
    assert!(
        !html.contains("<mbr-relationships"),
        "Typed non-person page must not contain the removed <mbr-relationships> element"
    );
}

#[tokio::test]
async fn test_build_writes_graph_chunks() {
    // Static builds ship the lazy-loaded chunks via DEFAULT_FILES.
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test");

    let output = build_site(&repo).await;

    for chunk in [
        "mbr-graph.min.js",
        "mbr-genealogy.min.js",
        "mbr-flashcards.min.js",
        "mbr-flashcards-reading.min.js",
        "mbr-calendar.min.js",
        "mbr-not-found.min.js",
    ] {
        let path = output.join(".mbr").join("components").join(chunk);
        assert!(path.exists(), "Expected chunk at {}", path.display());
        let size = fs::metadata(&path).expect("chunk metadata").len();
        assert!(size > 0, "{} should be non-empty", path.display());
    }
}

#[tokio::test]
async fn test_build_omits_the_tasks_chunk_and_the_tasks_trigger() {
    // Tasks are held out of static builds entirely (TASKS_SPEC.md
    // "Applicability"): the index is built by reading live files and
    // `POST /.mbr/tasks` only exists in server/GUI mode. The generic
    // DEFAULT_FILES loop would otherwise ship the chunk into every generated
    // site as an unreachable payload.
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test\n\n- [ ] a task\n");

    let output = build_site(&repo).await;

    let chunk = output
        .join(".mbr")
        .join("components")
        .join("mbr-tasks.min.js");
    assert!(
        !chunk.exists(),
        "the tasks chunk must not be written to a static build: {}",
        chunk.display()
    );

    let html = fs::read_to_string(output.join("test").join("index.html")).expect("test index.html");
    assert!(
        !html.contains("<mbr-tasks"),
        "a built page must not carry the tasks trigger: {html}"
    );
}

#[tokio::test]
async fn test_build_omits_the_review_chunk_and_the_review_trigger() {
    // Review notes anchor to `data-mbr-line`, which a static build never emits
    // (build.rs renders with `ReviewLines::Omit`, unconditionally — see
    // `build_emits_no_data_mbr_line_even_when_config_enables_review`). So there
    // is nothing here for a note to anchor to, `<mbr-review>` never renders,
    // and the generic DEFAULT_FILES loop would otherwise ship the chunk into
    // every generated site as an unreachable payload.
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test\n\nSome prose to annotate.\n");

    let output = build_site(&repo).await;

    let chunk = output
        .join(".mbr")
        .join("components")
        .join("mbr-review.min.js");
    assert!(
        !chunk.exists(),
        "the review chunk must not be written to a static build: {}",
        chunk.display()
    );

    let html = fs::read_to_string(output.join("test").join("index.html")).expect("test index.html");
    assert!(
        !html.contains("<mbr-review"),
        "a built page must not carry the review trigger: {html}"
    );
}

#[tokio::test]
async fn test_build_omits_the_search_extras_chunk() {
    // The folder picker and note-type list serve search controls that render
    // only in server/GUI mode (static search is Pagefind, with no facets or
    // folders), so the chunk would be an unreachable payload in a static site.
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test\n\nBody.\n");

    let output = build_site(&repo).await;

    let chunk = output
        .join(".mbr")
        .join("components")
        .join("mbr-search-extras.min.js");
    assert!(
        !chunk.exists(),
        "the search-extras chunk must not be written to a static build: {}",
        chunk.display()
    );
}

#[tokio::test]
async fn test_build_omits_the_markdown_field_bundle() {
    // `<mbr-markdown-field>` is for host apps serving mbr's router; no built
    // page loads it, and a static site has nowhere to save what it edits.
    let repo = TestRepo::new();
    repo.create_markdown("test.md", "# Test\n\nBody.\n");

    let output = build_site(&repo).await;

    let components = output.join(".mbr").join("components");
    assert!(
        components.join("mbr-components.min.js").exists(),
        "the main bundle is still written"
    );
    let bundle = components.join("mbr-markdown-field.min.js");
    assert!(
        !bundle.exists(),
        "the markdown-field bundle must not be written to a static build: {}",
        bundle.display()
    );
}

#[tokio::test]
async fn test_build_body_wikilink_resolves_globally() {
    let repo = TestRepo::new();
    // Target file in one folder; referencing page in a *different* folder.
    repo.create_markdown("Walsh/Patrick Walsh.md", "# Patrick Walsh\n\nBio.");
    repo.create_markdown(
        "Notes/family.md",
        "# Family\n\nSee [[Patrick Walsh]] and [[Totally Missing]].",
    );

    let (output, stats) = build_site_with_stats(&repo).await;

    // The target page was emitted, so the globally-resolved link points at a
    // real file in the output tree.
    let target = output
        .join("Walsh")
        .join("Patrick Walsh")
        .join("index.html");
    assert!(
        target.exists(),
        "target page should be emitted at {}",
        target.display()
    );

    // The referencing page links (relatively) to the target's URL — the build
    // relativizes the absolute URL and percent-encodes the space.
    let family_html = fs::read_to_string(output.join("Notes").join("family").join("index.html"))
        .expect("family page html");
    assert!(
        family_html.contains("Walsh/Patrick%20Walsh/"),
        "family page should link to the Patrick Walsh page, got:\n{family_html}"
    );

    // Exactly one broken link: `[[Totally Missing]]`. The resolved
    // `[[Patrick Walsh]]` contributes zero broken links.
    assert_eq!(
        stats.broken_links, 1,
        "only [[Totally Missing]] should be broken, got {}",
        stats.broken_links
    );
}

/// A published static site must not contain the absolute path of the machine
/// that built it. This is the end-to-end guard: it scans **every** generated
/// file, so it covers `site.json`, `media.json` and any HTML/JS output at once.
///
/// The fixture deliberately includes non-markdown assets — with a markdown-only
/// repo `other_files` is empty and the whole `StaticFileMetadata` surface goes
/// unchecked, which is how an absolute `metadata.path` shipped undetected.
#[tokio::test]
async fn test_built_site_contains_no_absolute_host_paths() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_markdown("docs/guide.md", "# Guide");
    repo.create_static_file("images/pic.png", b"\x89PNG\r\n\x1a\nfake");
    repo.create_static_file("docs/report.pdf", b"%PDF-1.4 fake");
    repo.create_static_file("videos/clip.mp4", b"\x00\x00\x00\x18ftypmp42");
    repo.create_static_file("data/notes.txt", b"some text");

    let output = build_site(&repo).await;
    let root_str = repo.path().to_string_lossy().to_string();

    // Sanity: the fixture must really have produced media entries, otherwise a
    // clean scan would prove nothing.
    let media: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join(".mbr").join("media.json")).expect("media.json"),
    )
    .expect("valid media.json");
    assert!(
        !media["other_files"]
            .as_array()
            .expect("other_files")
            .is_empty(),
        "fixture must produce other_files for this test to be meaningful"
    );

    // Walk the output tree without following symlinks (assets are symlinked
    // back into the source repo on Unix, and we only care about generated
    // text output, not the originals).
    let mut offenders = Vec::new();
    let mut stack = vec![output.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if let Ok(content) = fs::read_to_string(&path)
                && content.contains(&root_str)
            {
                offenders.push(path.display().to_string());
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "built site leaked the absolute repo root {root_str} in:\n  {}",
        offenders.join("\n  ")
    );
}

/// A non-canonical `root_dir` must still produce short, repo-relative URLs.
///
/// Regression guard for a canonicalization asymmetry: `scan_folder` walked from
/// `root_dir.canonicalize()` while paths were relativized against the raw
/// `root_dir`. When the two differ, `diff_paths` finds no common prefix and
/// every `url_path` embeds the whole filesystem path — which then makes the
/// build emit one "section" per markdown file instead of one per directory.
///
/// Reproducible on Unix because the temp dir is reached via a symlink
/// (`/tmp` -> `/private/tmp` on macOS), so the raw and canonical roots differ
/// exactly the way `D:\...` and `\\?\D:\...` do on Windows.
#[tokio::test]
async fn test_build_with_non_canonical_root_dir() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    // Deliberately NOT canonicalized - this is the whole point of the test.
    let root = tmp.path().to_path_buf();

    std::fs::create_dir_all(root.join("people")).expect("create people dir");
    std::fs::write(root.join("index.md"), "# Home").expect("write index");
    std::fs::write(root.join("people/john.md"), "# John").expect("write john");
    std::fs::write(root.join("people/jane.md"), "# Jane").expect("write jane");

    // Sanity: the test is only meaningful if the root really is non-canonical.
    let canonical = root.canonicalize().expect("canonicalize root");
    if canonical == root {
        eprintln!("skipping: temp dir is already canonical on this platform");
        return;
    }

    let output_dir = tmp.path().join("out");
    let config = mbr::Config {
        root_dir: root.clone(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    let stats = builder.build().await.expect("Build failed");

    // Exactly one section page per directory: the root and `people`.
    assert_eq!(
        stats.section_pages, 2,
        "expected one section per directory (root + people), got {}",
        stats.section_pages
    );

    // Pages land at their short relative URLs, not at a mirror of the
    // filesystem layout.
    assert!(
        output_dir
            .join("people")
            .join("john")
            .join("index.html")
            .exists(),
        "expected people/john/index.html; output tree: {:?}",
        std::fs::read_dir(&output_dir).map(|d| d
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect::<Vec<_>>())
    );
    assert!(
        output_dir
            .join("people")
            .join("jane")
            .join("index.html")
            .exists(),
        "expected people/jane/index.html"
    );

    // And the recorded URLs are short and relative.
    let site: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join(".mbr").join("site.json")).expect("site.json"),
    )
    .expect("valid site.json");
    let mut urls: Vec<String> = site["markdown_files"]
        .as_array()
        .expect("markdown_files")
        .iter()
        .map(|f| f["url_path"].as_str().unwrap_or("").to_string())
        .collect();
    urls.sort();
    assert_eq!(
        urls,
        vec!["/", "/people/jane/", "/people/john/"],
        "url_path values must be short and repo-relative"
    );
}

// ============================================================================
// Build output containment / cleanliness / determinism
// ============================================================================

/// Collects every path under `dir` (not following symlinks).
#[cfg(unix)]
fn walk_paths_shallow_of_symlinks(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(path.clone());
            }
            found.push(path);
        }
    }
    found
}

/// A directory symlink pointing outside the repository root makes
/// `repo::scan_folder` canonicalize the target, `pathdiff` produce `../…`, and
/// `url_path::path_to_url` keep the `..`. Joining that onto `--output` used to
/// write pages, links.json and assets outside the requested output directory.
#[cfg(unix)]
#[tokio::test]
async fn test_build_does_not_write_outside_output_dir_for_escaping_url_paths() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let base = tmp.path().canonicalize().expect("canonicalize");

    // Content that lives outside the repository root.
    let outside = base.join("outside").join("docs");
    fs::create_dir_all(&outside).expect("outside dir");
    fs::write(outside.join("a.md"), "# Escaped\n\n[home](/)\n").expect("write a.md");
    fs::write(outside.join("pic.png"), b"\x89PNG\r\n\x1a\nfake").expect("write pic.png");

    // Repository root with a directory symlink pointing at it.
    let root = base.join("repo");
    fs::create_dir_all(root.join(".mbr")).expect("repo/.mbr");
    fs::write(root.join("index.md"), "# Home").expect("write index.md");
    std::os::unix::fs::symlink(&outside, root.join("work")).expect("symlink work");

    // Output nested two levels deep so a `../..` escape has room to land.
    let output_dir = base.join("deep").join("out");

    let config = mbr::Config {
        root_dir: root.clone(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");

    // The build must still succeed: escaping entries are skipped, not fatal.
    builder.build().await.expect("Build failed");

    // Nothing may have been written next to (rather than inside) the output.
    let deep = base.join("deep");
    let stray: Vec<String> = walk_paths_shallow_of_symlinks(&deep)
        .into_iter()
        .filter(|p| !p.starts_with(&output_dir))
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        stray.is_empty(),
        "build wrote outside {}:\n  {}",
        output_dir.display(),
        stray.join("\n  ")
    );

    // And the ordinary page still built.
    assert!(
        output_dir.join("index.html").exists(),
        "the in-root home page must still be generated"
    );
}

/// Build mode for the `repo/content` + `repo/static` layout: the peer overlay's
/// assets must land *inside* the output directory at their served URLs, and the
/// build must write nothing beside it.
///
/// This is the build-mode half of the peer-overlay regression. Once the scanner
/// started indexing the overlay, two passes placed the same files —
/// `place_assets` from `other_files` and `handle_static_folder` from its own
/// walk — so this also pins that they cooperate instead of colliding.
#[cfg(unix)]
#[tokio::test]
async fn test_build_places_peer_static_folder_assets_inside_output() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let base = tmp.path().canonicalize().expect("canonicalize");

    let content = base.join("project").join("content");
    fs::create_dir_all(content.join(".mbr")).expect("content/.mbr");
    fs::write(content.join("index.md"), "# Home").expect("write index.md");

    let static_dir = base.join("project").join("static");
    fs::create_dir_all(static_dir.join("videos")).expect("static/videos");
    let video_bytes: &[u8] = b"\x00\x00\x00\x20ftypisom fake mp4";
    fs::write(static_dir.join("videos/demo.mp4"), video_bytes).expect("write video");
    fs::write(static_dir.join("pic.png"), b"\x89PNG\r\n\x1a\nfake").expect("write pic");

    // Nested so a `../..` escape would have somewhere visible to land.
    let output_dir = base.join("deep").join("out");

    let config = mbr::Config {
        root_dir: content.clone(),
        static_folder: "../static".to_string(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    // The assets landed at their served URLs, inside the output, and readable —
    // reading through the placed entry proves a symlink actually resolves.
    let video = output_dir.join("videos/demo.mp4");
    assert!(
        video.exists(),
        "the peer static folder's video must be placed at videos/demo.mp4"
    );
    assert_eq!(
        fs::read(&video).expect("read placed video"),
        video_bytes,
        "the placed asset must resolve to the original bytes"
    );
    assert!(
        output_dir.join("pic.png").exists(),
        "the peer static folder's image must be placed at pic.png"
    );

    // Nothing beside the output directory.
    let deep = base.join("deep");
    let stray: Vec<String> = walk_paths_shallow_of_symlinks(&deep)
        .into_iter()
        .filter(|p| !p.starts_with(&output_dir))
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        stray.is_empty(),
        "build wrote outside {}:\n  {}",
        output_dir.display(),
        stray.join("\n  ")
    );

    // And nothing was written back into the source project either.
    assert!(
        !base.join("project").join("content").join("videos").exists(),
        "the build must not write assets back into the markdown root"
    );

    // site.json must not carry an escaping URL for anything.
    let site_json = fs::read_to_string(output_dir.join(".mbr/site.json")).expect("read site.json");
    assert!(
        !site_json.contains("\"../"),
        "site.json must not contain an escaping path"
    );
}

/// The build-mode half of the two-level overlay. Depth is the whole point: the
/// URL each asset is placed at comes from stripping a *two*-component overlay
/// prefix, which a peer fixture cannot tell apart from stripping one.
#[cfg(unix)]
#[tokio::test]
async fn test_build_places_two_deep_static_folder_assets_inside_output() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let base = tmp.path().canonicalize().expect("canonicalize");

    let routes = base.join("project").join("src").join("routes");
    fs::create_dir_all(routes.join(".mbr")).expect("routes/.mbr");
    fs::write(routes.join("index.md"), "# Home").expect("write index.md");

    let static_dir = base.join("project").join("static");
    fs::create_dir_all(static_dir.join("images")).expect("static/images");
    let logo_bytes: &[u8] = b"\x89PNG\r\n\x1a\nfake";
    fs::write(static_dir.join("images/logo.png"), logo_bytes).expect("write logo");
    fs::write(static_dir.join("favicon.ico"), b"ICO bytes").expect("write favicon");

    // Nested so a `../../..` escape would have somewhere visible to land.
    let output_dir = base.join("deep").join("out");

    let config = mbr::Config {
        root_dir: routes.clone(),
        static_folder: "../../static".to_string(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    let logo = output_dir.join("images/logo.png");
    assert!(
        logo.exists(),
        "the two-level static folder's image must be placed at images/logo.png"
    );
    assert_eq!(
        fs::read(&logo).expect("read placed logo"),
        logo_bytes,
        "the placed asset must resolve to the original bytes"
    );
    assert!(
        output_dir.join("favicon.ico").exists(),
        "the two-level static folder's favicon must be placed at favicon.ico"
    );

    // Nothing beside the output directory.
    let deep = base.join("deep");
    let stray: Vec<String> = walk_paths_shallow_of_symlinks(&deep)
        .into_iter()
        .filter(|p| !p.starts_with(&output_dir))
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        stray.is_empty(),
        "build wrote outside {}:\n  {}",
        output_dir.display(),
        stray.join("\n  ")
    );

    // And nothing was written back into the source project either.
    assert!(
        !routes.join("images").exists(),
        "the build must not write assets back into the markdown root"
    );

    let site_json = fs::read_to_string(output_dir.join(".mbr/site.json")).expect("read site.json");
    assert!(
        !site_json.contains("\"../"),
        "site.json must not contain an escaping path"
    );
}

/// A markdown file inside an external static overlay is skipped, so the build
/// never gets a `../static/…` URL to join onto `--output`.
#[cfg(unix)]
#[tokio::test]
async fn test_build_skips_markdown_in_peer_static_folder() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let base = tmp.path().canonicalize().expect("canonicalize");

    let content = base.join("project").join("content");
    fs::create_dir_all(content.join(".mbr")).expect("content/.mbr");
    fs::write(content.join("index.md"), "# Home").expect("write index.md");

    let static_dir = base.join("project").join("static");
    fs::create_dir_all(&static_dir).expect("static dir");
    fs::write(static_dir.join("stray.md"), "# Stray").expect("write stray.md");
    fs::write(static_dir.join("pic.png"), b"\x89PNG\r\n\x1a\nfake").expect("write pic");

    let output_dir = base.join("deep").join("out");

    let config = mbr::Config {
        root_dir: content.clone(),
        static_folder: "../static".to_string(),
        oembed_timeout_ms: 0,
        ..Default::default()
    };
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    assert!(
        !output_dir.join("stray").exists(),
        "markdown in the external static overlay must not be rendered"
    );
    let stray: Vec<String> = walk_paths_shallow_of_symlinks(&base.join("deep"))
        .into_iter()
        .filter(|p| !p.starts_with(&output_dir))
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        stray.is_empty(),
        "build wrote outside {}:\n  {}",
        output_dir.display(),
        stray.join("\n  ")
    );
    assert!(
        output_dir.join("pic.png").exists(),
        "the assets alongside it must still be placed"
    );
}

/// A leftover "old output" directory from an interrupted run must be swept
/// before the repository scan, otherwise its contents are indexed as real
/// content (every asset listed twice) and recreated inside the new output.
#[tokio::test]
async fn test_build_sweeps_orphaned_old_output_directory() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_static_file("images/pic.png", b"\x89PNG\r\n\x1a\nfake");

    // Leftover from a previous (interrupted) build, in the legacy PID shape.
    let orphan = repo.path().join("build.old.88888");
    fs::create_dir_all(orphan.join("images")).expect("orphan dir");
    fs::write(orphan.join("images/pic.png"), b"\x89PNG\r\n\x1a\nfake").expect("orphan asset");

    let output = build_site(&repo).await;

    assert!(
        !orphan.exists(),
        "orphaned {} should have been swept before scanning",
        orphan.display()
    );

    let site = fs::read_to_string(output.join(".mbr").join("site.json")).expect("site.json");
    let media = fs::read_to_string(output.join(".mbr").join("media.json")).expect("media.json");
    assert!(
        !site.contains("build.old."),
        "site.json must not index the orphaned build directory"
    );
    assert!(
        !media.contains("build.old."),
        "media.json must not index the orphaned build directory"
    );

    // The orphan must not be recreated inside the new output either.
    assert!(
        !output.join("build.old.88888").exists(),
        "place_assets must not recreate the orphan inside the output"
    );

    // The real asset is still there exactly once.
    let media_json: serde_json::Value = serde_json::from_str(&media).expect("valid media.json");
    let urls: Vec<&str> = media_json["other_files"]
        .as_array()
        .expect("other_files")
        .iter()
        .filter_map(|f| f["url_path"].as_str())
        .collect();
    assert_eq!(
        urls.iter().filter(|u| u.ends_with("pic.png")).count(),
        1,
        "pic.png should be indexed once, got {urls:?}"
    );
}

/// A completed build must not leave its own "old output" directory behind.
#[tokio::test]
async fn test_rebuild_leaves_no_old_output_directory() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");

    build_site(&repo).await;
    build_site(&repo).await;

    let leftovers: Vec<String> = fs::read_dir(repo.path())
        .expect("read repo dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".mbr-old") || n.contains("build.old."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a normal rebuild must clean up after itself, found: {leftovers:?}"
    );
}

/// Every way of writing an internal link must produce a backlink.
///
/// `OutboundLink.to` holds the raw markdown destination, so inverting it
/// directly turned `[beta](beta.md)` into a backlink on `/beta.md/` — a URL no
/// page has — and the link vanished from the target's `links.json`. Only the
/// trailing-slash and `[[wikilink]]` spellings survived, which made the bug
/// easy to miss: the two forms this project's own docs favour both worked,
/// while the plainest markdown link, the one every other renderer accepts,
/// silently did not.
#[tokio::test]
async fn test_build_backlinks_cover_every_internal_link_style() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "alpha.md",
        "---\ntitle: Alpha\n---\n\nExtension [b1](beta.md), slash [b2](beta/), wiki [[Beta]].\n",
    );
    repo.create_markdown("beta.md", "---\ntitle: Beta\n---\n\nTarget.\n");

    let output = build_site(&repo).await;

    let links: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join("beta").join("links.json")).expect("beta links.json"),
    )
    .expect("valid links.json");

    let texts: Vec<&str> = links["inbound"]
        .as_array()
        .expect("inbound array")
        .iter()
        .map(|l| l["text"].as_str().expect("link text"))
        .collect();

    assert!(
        texts.contains(&"b1"),
        "an extension-style [text](beta.md) link must produce a backlink: {texts:?}"
    );
    assert!(
        texts.contains(&"b2"),
        "a trailing-slash link must produce a backlink: {texts:?}"
    );
    assert!(
        texts.contains(&"Beta"),
        "a [[wikilink]] must produce a backlink: {texts:?}"
    );
    for link in links["inbound"].as_array().expect("inbound array") {
        assert_eq!(
            link["from"].as_str(),
            Some("/alpha/"),
            "every backlink here comes from /alpha/"
        );
    }
}

/// `site.json` must not carry the media catalog: it ships in `media.json`, and
/// duplicating it makes site.json overwhelmingly media on asset-heavy repos.
/// Mirrors the server-mode assertion in `tests/server_integration.rs`.
#[tokio::test]
async fn test_build_site_json_excludes_other_files() {
    let repo = TestRepo::new();
    repo.create_markdown("note.md", "# Note");
    repo.create_static_file("images/pic.png", b"\x89PNG\r\n\x1a\nfake");
    repo.create_static_file("docs/report.pdf", b"%PDF-1.4 fake");

    let output = build_site(&repo).await;

    let site: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join(".mbr").join("site.json")).expect("site.json"),
    )
    .expect("valid site.json");
    assert!(
        site["other_files"].is_null(),
        "site.json should NOT contain other_files in build mode"
    );
    assert!(
        site["markdown_files"].is_array(),
        "site.json must still list markdown_files"
    );

    // media.json remains the media catalog.
    let media: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join(".mbr").join("media.json")).expect("media.json"),
    )
    .expect("valid media.json");
    let entries = media["other_files"].as_array().expect("other_files");
    assert_eq!(
        entries.len(),
        2,
        "media.json should still list both assets, got {entries:?}"
    );
}

/// Two builds of an identical repository must produce identical JSON, so
/// committed output does not churn in `git diff` and content-hash caches are
/// not invalidated by a no-op rebuild.
///
/// Every map that reaches the generated JSON used to be hash-ordered, and
/// tera's `preserve_order` feature makes serde_json object key order equal
/// *insertion* order — so a randomly-seeded `HashMap` reshuffled the output on
/// each run. Four sources had to be fixed, and this test covers all four:
///   * `MarkdownFiles`/`OtherFiles` (`src/repo.rs`) serialized by iterating a
///     randomly-seeded `papaya::HashMap`; they now sort by `url_path`.
///   * `tags_data` (`src/build.rs`) was a std `HashMap`; it is now a `BTreeMap`.
///   * `SimpleMetadata` (`src/markdown.rs`) was a std `HashMap`, so each page's
///     `frontmatter` object reordered its keys per build; it is now a
///     `BTreeMap`.
///   * every page's `links.json` `inbound` list (`src/build.rs`
///     `write_link_files`) was built by inverting the papaya `build_link_index`;
///     it is now run through `link_index::sort_inbound_links`.
///
/// The fixture therefore needs *several* files, *several* assets, *several*
/// frontmatter keys and a page with *several distinct backlink sources* — with
/// one of anything there is no order to get wrong. Byte equality across two runs
/// is on its own a weak test for randomness (two draws can coincide), so the
/// sortedness of each key sequence is asserted explicitly as well: that is
/// deterministic by construction rather than by luck.
#[tokio::test]
async fn test_build_is_byte_deterministic() {
    fn assert_sorted<T: Ord + Clone + std::fmt::Debug>(label: &str, keys: Vec<T>) {
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "{label} must be emitted in sorted order");
    }

    let tag_fields = ["topics", "people", "places", "projects", "sources", "tags"];

    let repo = TestRepo::new();
    let tag_frontmatter: String = tag_fields
        .iter()
        .map(|f| format!("{f}:\n  - alpha\n  - beta\n"))
        .collect();
    // Frontmatter keys are deliberately not written in alphabetical order.
    repo.create_markdown(
        "note.md",
        &format!(
            "---\ntitle: Note\ntype: reference\ndate: 2026-07-25\n\
             description: A note with several frontmatter keys\n\
             {tag_frontmatter}---\n\nBody text.\n"
        ),
    );
    // Three distinct pages link to note.md, so its backlink list has an order
    // to get wrong. Links use the trailing-slash directory form, which is what
    // `resolve_relative_url` resolves against the page URL.
    repo.create_markdown(
        "zeta.md",
        "---\ntitle: Zeta\ntype: note\n---\n\n[The Note](note/)\n",
    );
    repo.create_markdown(
        "docs/alpha.md",
        "---\ntitle: Alpha\ntags:\n  - alpha\n---\n\n[Note From Alpha](../note/)\n",
    );
    // Beta also links to a sibling *inside* `docs/`. A repo-root target alone
    // cannot detect a double-compensated backlink URL: resolving the extra hop
    // hits the site root, where an above-root `..` is clamped and the mistake
    // cancels out. Only a non-root target shows `/alpha/` instead of
    // `/docs/alpha/`.
    repo.create_markdown(
        "docs/beta.md",
        "---\ntitle: Beta\ntags:\n  - beta\n---\n\n[Note From Beta](../note/)\n\n\
         [Alpha From Beta](alpha.md)\n",
    );
    repo.create_static_file("images/pic.png", b"\x89PNG\r\n\x1a\nfake");
    repo.create_static_file("images/other.png", b"\x89PNG\r\n\x1a\nfake2");
    repo.create_static_file("docs/report.pdf", b"%PDF-1.4 fake");

    // Build outside the repository so the first output is not scanned by the second.
    let out_dir = tempfile::TempDir::new().expect("temp output dir");

    let build_once = async |name: &str| -> std::path::PathBuf {
        let output_dir = out_dir.path().join(name);
        let config = mbr::Config {
            root_dir: repo.path().to_path_buf(),
            oembed_timeout_ms: 0,
            build_tag_pages: true,
            tag_sources: tag_fields
                .iter()
                .map(|f| mbr::config::TagSource {
                    field: f.to_string(),
                    label: None,
                    label_plural: None,
                })
                .collect(),
            ..Default::default()
        };
        let builder =
            mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
        builder.build().await.expect("Build failed");
        output_dir
    };

    let dir_a = build_once("a").await;
    let dir_b = build_once("b").await;

    let read_mbr = |dir: &Path, name: &str| {
        fs::read(dir.join(".mbr").join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    };
    let (site_a, site_b) = (read_mbr(&dir_a, "site.json"), read_mbr(&dir_b, "site.json"));
    let (media_a, media_b) = (
        read_mbr(&dir_a, "media.json"),
        read_mbr(&dir_b, "media.json"),
    );

    let assert_same_bytes = |label: &str, a: &[u8], b: &[u8]| {
        assert!(
            a == b,
            "{label} must be byte-identical across two builds of the same repo\n\
             build a:\n{}\n\nbuild b:\n{}",
            String::from_utf8_lossy(a),
            String::from_utf8_lossy(b),
        );
    };
    assert_same_bytes("site.json", &site_a, &site_b);
    assert_same_bytes("media.json", &media_a, &media_b);

    // Every generated links.json, not just the two .mbr files: the backlink
    // lists live there, one file per page.
    let links_a = collect_links_files(&dir_a);
    let links_b = collect_links_files(&dir_b);
    assert!(
        !links_a.is_empty(),
        "the fixture must generate links.json files"
    );
    assert_eq!(
        links_a.keys().collect::<Vec<_>>(),
        links_b.keys().collect::<Vec<_>>(),
        "both builds must generate the same set of links.json files"
    );
    for (rel, bytes_a) in &links_a {
        assert_same_bytes(rel, bytes_a, &links_b[rel]);
    }

    let site: serde_json::Value = serde_json::from_slice(&site_a).expect("valid site.json");

    // Sortedness is what makes the equality above deterministic rather than
    // lucky. Assert it for each formerly hash-ordered sequence.

    // 1. tag_sources object keys (src/build.rs `tags_data`).
    let tag_source_keys: Vec<&str> = site["tag_sources"]
        .as_object()
        .expect("tag_sources object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(tag_source_keys.len(), tag_fields.len());
    assert_sorted("tag_sources keys", tag_source_keys);

    // 2. markdown_files order (src/repo.rs `MarkdownFiles::serialize`).
    let markdown_files = site["markdown_files"]
        .as_array()
        .expect("markdown_files array");
    assert_eq!(
        markdown_files.len(),
        4,
        "expected the four fixture markdown files, got {markdown_files:?}"
    );
    assert_sorted(
        "markdown_files url_paths",
        markdown_files
            .iter()
            .map(|f| f["url_path"].as_str().expect("url_path"))
            .collect(),
    );

    // 3. Per-page frontmatter keys (src/markdown.rs `SimpleMetadata`).
    let note = markdown_files
        .iter()
        .find(|f| f["url_path"] == "/note/")
        .expect("note.md in site.json");
    let frontmatter_keys: Vec<&str> = note["frontmatter"]
        .as_object()
        .expect("note frontmatter object")
        .keys()
        .map(String::as_str)
        .collect();
    // title/type/date/description plus one key per tag field.
    assert_eq!(
        frontmatter_keys.len(),
        4 + tag_fields.len(),
        "unexpected frontmatter keys: {frontmatter_keys:?}"
    );
    assert_sorted("frontmatter keys", frontmatter_keys);

    // media.json lists the assets, also in sorted order.
    let media: serde_json::Value = serde_json::from_slice(&media_a).expect("valid media.json");
    let other_files = media["other_files"].as_array().expect("other_files array");
    assert_eq!(
        other_files.len(),
        3,
        "expected the three fixture assets, got {other_files:?}"
    );
    assert_sorted(
        "other_files url_paths",
        other_files
            .iter()
            .map(|f| f["url_path"].as_str().expect("url_path"))
            .collect(),
    );

    // 4. Per-page inbound backlinks (src/build.rs `write_link_files`).
    let note_links: serde_json::Value = serde_json::from_slice(
        links_a
            .get("note/links.json")
            .expect("note/links.json in build output"),
    )
    .expect("valid note links.json");
    let inbound = note_links["inbound"].as_array().expect("inbound array");
    // Guard the fixture: with one backlink there is no order to get wrong, so
    // the byte comparison above would prove nothing about backlink ordering.
    // Note each source contributes exactly one entry — `finalize_render`
    // dedups outbound links by target, so a page cannot backlink twice.
    let distinct_sources: std::collections::BTreeSet<&str> = inbound
        .iter()
        .map(|l| l["from"].as_str().expect("from"))
        .collect();
    assert_eq!(
        distinct_sources.len(),
        3,
        "fixture must give /note/ three distinct inbound sources, got {inbound:?}"
    );
    assert_sorted(
        "note inbound backlinks",
        inbound
            .iter()
            .map(|l| {
                (
                    l["from"].as_str().expect("from"),
                    l["text"].as_str().expect("text"),
                    l["anchor"].as_str(),
                )
            })
            .collect(),
    );
}

/// Collects every generated `links.json` under `output_dir`, keyed by its path
/// relative to that root (with `/` separators so the key is the same on
/// Windows).
///
/// Symlinks are skipped: the builder symlinks asset directories on Unix, and
/// those point outside the output tree.
fn collect_links_files(output_dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let file_type = entry.file_type().expect("file type");
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                walk(&path, root, out);
            } else if entry.file_name() == "links.json" {
                let rel = path
                    .strip_prefix(root)
                    .expect("path under output root")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&path).expect("read links.json"));
            }
        }
    }

    let mut out = std::collections::BTreeMap::new();
    walk(output_dir, output_dir, &mut out);
    out
}

/// `mbr -b .scratch` has the same blindness the server did, and the same fix:
/// the builder shares `Repo::init_from_config`, so the exemption `Config::read`
/// derives from the CLI target is what makes the pages exist at all.
#[tokio::test]
async fn build_renders_an_explicitly_named_hidden_dir() {
    let repo = TestRepo::new();
    repo.create_markdown(".scratch/alpha.md", "# Alpha");
    // Nested inside the named directory, so still tooling state, still skipped.
    repo.create_markdown(".scratch/.obsidian/workspace.md", "# Tooling");
    // A hidden sibling nobody named.
    repo.create_markdown(".private/secret.md", "# Secret");

    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        explicit_hidden_dirs: vec![std::path::PathBuf::from(".scratch")],
        ..Default::default()
    };

    let output_dir = repo.path().join("build");
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    assert!(
        output_dir.join(".scratch/alpha/index.html").exists(),
        "the named hidden directory must be built"
    );
    assert!(
        !output_dir
            .join(".scratch/.obsidian/workspace/index.html")
            .exists(),
        "a dot directory nested inside the named one must stay ignored"
    );
    assert!(
        !output_dir.join(".private/secret/index.html").exists(),
        "an unnamed sibling hidden directory must stay ignored"
    );
}

// ============================================================================
// data-mbr-line (review anchors) — never present in a static build
// ============================================================================

/// Every `index.html` under `dir`, recursively.
fn all_generated_pages(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut pages = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).expect("readable output dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "index.html") {
                pages.push(path);
            }
        }
    }
    pages
}

/// A repository exercising every tag that can carry the attribute.
fn review_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "index.md",
        "# Home\n\nIntro paragraph.\n\n- item\n\n> quote\n",
    );
    repo.create_markdown(
        "docs/guide.md",
        concat!(
            "# Guide\n\n",
            "Body text.\n\n",
            "```rust\nfn main() {}\n```\n\n",
            "| A | B |\n|---|---|\n| 1 | 2 |\n\n",
            "- [ ] a task\n\n",
            "TODO finish this.\n",
        ),
    );
    repo
}

/// `mbr -b` passes `ReviewLines::Omit` unconditionally, so no built page can
/// carry a source-line anchor: it would point at a file the built site has no
/// way to reach.
#[tokio::test]
async fn build_emits_no_data_mbr_line() {
    let repo = review_repo();
    let output_dir = build_site(&repo).await;

    let pages = all_generated_pages(&output_dir);
    assert!(!pages.is_empty(), "the build produced pages to check");
    for page in &pages {
        let html = fs::read_to_string(page).expect("readable page");
        assert!(
            !html.contains("data-mbr-line=\""),
            "{} must carry no review anchors",
            page.display()
        );
        assert!(
            html.contains("\"reviewEnabled\": false"),
            "{} must report the feature off",
            page.display()
        );
    }
}

/// The same, with `review_enabled` forced **on** in the config. This is what
/// proves the build hardcodes `ReviewLines::Omit` rather than merely inheriting
/// a default that happens to be off.
#[tokio::test]
async fn build_emits_no_data_mbr_line_even_when_config_enables_review() {
    let repo = review_repo();
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        review_enabled: true,
        mark_incomplete: Some(true),
        ..Default::default()
    };
    assert!(config.review_enabled, "the flag really is on");

    let output_dir = repo.path().join("build");
    let builder =
        mbr::build::Builder::new(config, output_dir.clone()).expect("Failed to create builder");
    builder.build().await.expect("Build failed");

    let pages = all_generated_pages(&output_dir);
    assert!(!pages.is_empty(), "the build produced pages to check");
    for page in &pages {
        let html = fs::read_to_string(page).expect("readable page");
        assert!(
            !html.contains("data-mbr-line=\""),
            "{} must carry no review anchors even with review_enabled = true",
            page.display()
        );
    }
}

#[tokio::test]
async fn test_build_renders_chat_blocks() {
    let repo = TestRepo::new();
    repo.create_markdown("notes/other.md", "# Other\n");
    repo.create_markdown(
        "notes/chat.md",
        "# Chat\n\n```chat\n{{Alice|See [the other note](other.md)|9:00}}\n...\n# later\n```\n",
    );

    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("notes/chat/index.html")).unwrap();

    assert!(html.contains("<div class=\"mbr-chat\""), "{html}");
    assert!(html.contains("<div class=\"mbr-chat-delim\""), "{html}");
    assert!(html.contains("<div class=\"mbr-chat-comment\">"), "{html}");
    assert!(
        html.contains("<a href=\"../other/\">the other note</a>"),
        "relative link in a bubble is transformed: {html}"
    );
}

// ============================================================================
// Peer static folder: `site/content` + `site/static` (regression suite)
// ============================================================================

/// Builds [`common::PeerStaticSite`] with the configuration its own
/// `.mbr/config.toml` produces, into `site/out`.
async fn build_peer_site(site: &common::PeerStaticSite) -> (std::path::PathBuf, mbr::BuildStats) {
    let output_dir = site.site.join("out");
    let builder = mbr::build::Builder::new(site.config(), output_dir.clone())
        .expect("Failed to create builder");
    let stats = builder.build().await.expect("Build failed");
    (output_dir, stats)
}

/// What `--fail-on-broken-links` checks: `main.rs` exits non-zero exactly when
/// `stats.broken_links > 0`.
fn assert_no_broken_links(stats: &mbr::BuildStats) {
    assert_eq!(
        stats.broken_links, 0,
        "--fail-on-broken-links would fail this build: {} broken link(s)",
        stats.broken_links
    );
}

/// The static build of a content root with a peer static folder: it succeeds
/// with no broken links (the pages link the overlay's image and PDF), writes
/// both pages, and places the overlay's files at their served URLs with their
/// contents — as a symlink or a copy, per `AssetPlacement`.
#[tokio::test]
async fn test_build_peer_static_site_places_overlay_assets() {
    let site = common::PeerStaticSite::new();
    let (output, stats) = build_peer_site(&site).await;
    assert_no_broken_links(&stats);

    for page in ["index.html", "notes/guide/index.html"] {
        assert!(output.join(page).is_file(), "{page} was not generated");
    }

    let placement = mbr::build::AssetPlacement::for_current_platform();
    for (rel, bytes) in [
        ("images/logo.png", common::PEER_LOGO_BYTES),
        ("pdfs/doc.pdf", common::PEER_PDF_BYTES),
    ] {
        let placed = output.join(rel);
        assert_eq!(
            fs::read(&placed).unwrap_or_else(|e| panic!("{rel}: {e}")),
            bytes,
            "{rel} must resolve to the overlay's bytes"
        );
        let is_link = fs::symlink_metadata(&placed)
            .expect("lstat placed asset")
            .file_type()
            .is_symlink();
        assert_eq!(
            is_link,
            placement == mbr::build::AssetPlacement::Symlink,
            "{rel} placed contrary to {placement:?}"
        );
    }
}

/// The user's layout built statically: `static/videos -> <elsewhere>` is a
/// read-only mount, placed in the output exactly like the overlay's own files
/// (a symlink or a copy, per `AssetPlacement`) — and the hidden files inside
/// it are not. Server and build agree (see
/// `test_peer_static_site_serves_a_symlink_mount` in server_integration.rs).
///
/// Was pinned as "places a symlink out of the site" while the server refused
/// it; the build kept placing it, and now does so because it is a mount.
#[cfg(unix)]
#[tokio::test]
async fn test_build_peer_static_site_places_a_symlink_mount() {
    let site = common::PeerStaticSite::new();
    let elsewhere = common::visible_tempdir();
    fs::create_dir(elsewhere.path().join(".secret")).unwrap();
    fs::write(elsewhere.path().join("clip.mp4"), b"outside clip").unwrap();
    fs::write(elsewhere.path().join(".secret/key"), b"key").unwrap();
    fs::write(elsewhere.path().join(".dotfile"), b"dot").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), site.static_dir.join("videos")).unwrap();
    fs::write(
        site.content.join("index.md"),
        "# Home\n\n![logo](/images/logo.png)\n\n![clip](/videos/clip.mp4)\n\n[guide](notes/guide.md)\n",
    )
    .unwrap();

    let (output, stats) = build_peer_site(&site).await;
    assert_no_broken_links(&stats);

    assert_eq!(
        fs::read(output.join("videos/clip.mp4")).expect("videos/clip.mp4 is placed"),
        b"outside clip"
    );
    for hidden in ["videos/.secret", "videos/.secret/key", "videos/.dotfile"] {
        assert!(
            output.join(hidden).symlink_metadata().is_err(),
            "{hidden} must not be published"
        );
    }
    assert_eq!(
        fs::read(output.join("images/logo.png")).unwrap(),
        common::PEER_LOGO_BYTES
    );
}

/// Links to refused targets — `/`, an ancestor of the root, a hidden
/// directory — are skipped by the build exactly as the server 404s them.
#[cfg(unix)]
#[tokio::test]
async fn test_build_skips_symlinks_to_refused_targets() {
    use std::os::unix::fs::symlink;
    let site = common::PeerStaticSite::new();
    let outside = common::visible_tempdir();
    fs::create_dir(outside.path().join(".hidden")).unwrap();
    fs::write(outside.path().join(".hidden/key"), b"key").unwrap();
    symlink("/", site.static_dir.join("fsroot")).unwrap();
    symlink(&site.site, site.static_dir.join("ancestor")).unwrap();
    symlink(
        outside.path().join(".hidden"),
        site.static_dir.join("hidden"),
    )
    .unwrap();
    symlink(&site.site, site.content.join("up")).unwrap();

    let (output, stats) = build_peer_site(&site).await;
    assert_no_broken_links(&stats);
    for refused in ["fsroot", "ancestor", "hidden", "up"] {
        assert!(
            output.join(refused).symlink_metadata().is_err(),
            "{refused} must not be built"
        );
    }
    assert!(output.join("images/logo.png").exists());
}

/// Hidden files are never published by a build, from the root or the static
/// folder, with RFC 8615's `.well-known` as the one exception. The old
/// static-folder pass walked the raw filesystem and published `static/.env`.
#[tokio::test]
async fn test_build_never_publishes_hidden_files() {
    let repo = TestRepo::new();
    repo.create_markdown("index.md", "# Home");
    repo.create_static_file(".env", b"SECRET=1");
    repo.create_markdown(".obsidian/plan.md", "# Plan");
    repo.create_static_file("static/.env", b"SECRET=2");
    repo.create_static_file("static/.git/config", b"[core]");
    repo.create_static_file("static/images/.DS_Store", b"junk");
    repo.create_static_file("static/images/logo.png", b"png");
    repo.create_static_file("static/.well-known/security.txt", b"Contact: x");

    let output = build_site(&repo).await;
    for hidden in [
        ".env",
        ".git",
        "images/.DS_Store",
        ".obsidian",
        "static/.env",
    ] {
        assert!(
            output.join(hidden).symlink_metadata().is_err(),
            "{hidden} must not be published"
        );
    }
    assert_eq!(fs::read(output.join("images/logo.png")).unwrap(), b"png");
    assert_eq!(
        fs::read(output.join(".well-known/security.txt")).unwrap(),
        b"Contact: x"
    );
}

/// Markdown in a mount of the repository itself is a page: rendered at the
/// link's URL, linkable, and counted by the link check.
#[cfg(unix)]
#[tokio::test]
async fn test_build_renders_markdown_inside_a_symlink_mount() {
    let repo = TestRepo::new();
    repo.create_markdown("index.md", "# Home\n\n[shared](ext/shared.md)\n");
    let outside = common::visible_tempdir();
    fs::write(
        outside.path().join("shared.md"),
        "# Shared\n\n[home](../index.md)\n",
    )
    .unwrap();
    fs::write(outside.path().join(".private.md"), "# Private").unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("ext")).unwrap();

    let output_dir = repo.path().join("build");
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    let stats = mbr::build::Builder::new(config, output_dir.clone())
        .expect("builder")
        .build()
        .await
        .expect("build");
    assert_no_broken_links(&stats);
    let page = fs::read_to_string(output_dir.join("ext/shared/index.html"))
        .expect("the mounted note is rendered at the link's URL");
    assert!(page.contains("Shared"));
    assert!(
        output_dir
            .join("ext/.private/index.html")
            .symlink_metadata()
            .is_err()
    );
}

/// With the kill switch on (`Config::no_symlink_mounts`, set by
/// `--no-symlink-mounts` / `MBR_NO_SYMLINK_MOUNTS`), the build refuses the
/// mount exactly as the server does.
#[cfg(unix)]
#[tokio::test]
async fn test_build_with_symlink_mounts_switched_off_skips_the_link() {
    let site = common::PeerStaticSite::new();
    let elsewhere = common::visible_tempdir();
    fs::write(elsewhere.path().join("clip.mp4"), b"outside clip").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), site.static_dir.join("videos")).unwrap();

    let output_dir = site.site.join("out");
    let config = mbr::Config {
        no_symlink_mounts: true,
        ..site.config()
    };
    let stats = mbr::build::Builder::new(config, output_dir.clone())
        .expect("builder")
        .build()
        .await
        .expect("build");
    assert_no_broken_links(&stats);
    assert!(output_dir.join("videos").symlink_metadata().is_err());
    assert!(output_dir.join("images/logo.png").exists());
}

// ==================== Periodic notes (calendar) ====================

#[tokio::test]
async fn test_build_periodic_note_has_relative_calendar_nav() {
    let repo = TestRepo::new();
    repo.create_markdown("daily/2026-10-30.md", "# Friday\n");
    repo.create_markdown("daily/2026-10-31.md", "# Saturday\n");
    repo.create_markdown("daily/2026-11-02.md", "# Monday\n");
    repo.create_markdown("weekly/2026-W44.md", "# Week 44\n");
    repo.create_markdown("plain.md", "# Undated\n");

    let output = build_site(&repo).await;

    let html = fs::read_to_string(output.join("daily/2026-10-31/index.html")).unwrap();
    assert!(html.contains(r#"class="mbr-calendar-nav""#), "{html}");
    assert!(
        html.contains(r#"rel="prev" href="../../daily/2026-10-30/""#),
        "prev must be page-relative: {html}"
    );
    assert!(
        html.contains(r#"rel="next" href="../../daily/2026-11-02/""#),
        "next skips the gap: {html}"
    );
    assert!(html.contains(r#"href="../../weekly/2026-W44/""#), "{html}");
    assert!(html.contains(r#""calendar": {"enabled":true"#), "{html}");

    // The day note reserves the companion column; the week note does not.
    assert!(
        html.contains(r#"<body class="mbr-has-companion">"#),
        "{html}"
    );
    assert!(html.contains("<mbr-calendar></mbr-calendar>"), "{html}");
    let week = fs::read_to_string(output.join("weekly/2026-W44/index.html")).unwrap();
    assert!(!week.contains("mbr-has-companion"), "{week}");

    let plain = fs::read_to_string(output.join("plain/index.html")).unwrap();
    assert!(!plain.contains(r#"class="mbr-calendar-nav""#));
    assert!(!plain.contains("mbr-has-companion"));

    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr/site.json")).unwrap()).unwrap();
    let entry = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/daily/2026-10-31/")
        .unwrap();
    assert_eq!(
        entry["calendar"],
        serde_json::json!({"date": "2026-10-31", "source": "filename", "period": "2026-10-31"})
    );
}

#[tokio::test]
async fn test_build_ships_the_calendar_overlay_on_every_page() {
    // design/calendar.md §5.7: the overlay works in a static build from
    // site.json alone. Its trigger (which owns `c`) is on every page, listings
    // included, the chunk carries the overlay and its grids, and each note in
    // site.json has the dates it plots by.
    let repo = TestRepo::new();
    repo.create_markdown("daily/2026-10-31.md", "# Saturday\n");
    repo.create_markdown("notes/plain.md", "# Plain\n");

    let output = build_site(&repo).await;

    for page in ["index.html", "notes/index.html", "notes/plain/index.html"] {
        let html = fs::read_to_string(output.join(page)).unwrap();
        assert!(
            html.contains("<mbr-calendar></mbr-calendar>"),
            "{page}: {html}"
        );
    }
    let chunk = fs::read_to_string(output.join(".mbr/components/mbr-calendar.min.js")).unwrap();
    for element in [
        "mbr-calendar-overlay",
        "mbr-calendar-month-grid",
        "mbr-calendar-week-grid",
    ] {
        assert!(chunk.contains(element), "chunk lacks {element}");
    }
    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr/site.json")).unwrap()).unwrap();
    for entry in site["markdown_files"].as_array().unwrap() {
        assert!(
            entry["created"].is_u64() && entry["modified"].is_u64(),
            "{entry}"
        );
        assert!(entry["raw_path"].is_string(), "{entry}");
    }
}

// ---------------------- per-note page templates ----------------------

/// Builds `repo` and returns the result instead of panicking on failure.
async fn try_build_site(repo: &TestRepo) -> Result<std::path::PathBuf, mbr::errors::BuildError> {
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        ..Default::default()
    };
    let output_dir = repo.path().join("build");
    let builder = mbr::build::Builder::new(config, output_dir.clone())?;
    builder.build().await?;
    Ok(output_dir)
}

/// An invoice two folders down, rendered through a template beside it.
fn page_template_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.create_markdown(
        "clients/acme/2026-001.md",
        concat!(
            "---\n",
            "title: Invoice 2026-001\n",
            "template: invoice.html\n",
            "items:\n",
            "  - {desc: Design, qty: 2, rate: 150.5}\n",
            "---\n\nThanks.\n",
        ),
    );
    repo.create_static_file(
        "clients/acme/invoice.html",
        concat!(
            "<html><head>{% include \"/.mbr/_head.html\" %}</head><body>",
            "<img id=\"a\" src=\"{{ url(path=\"/images/logo.png\") }}\">",
            "<img id=\"b\" src=\"{{ relative_root | default(value=\"/\") | safe }}images/logo.png\">",
            "{% include \"row.html\" %}{{ markdown | safe }}</body></html>",
        )
        .as_bytes(),
    );
    repo.create_static_file(
        "clients/acme/row.html",
        b"{% for i in frontmatter.items %}<p class=\"row\">{{ i.desc }} {{ i.qty * i.rate }}</p>{% endfor %}",
    );
    repo.create_static_file("images/logo.png", b"png");
    repo
}

#[tokio::test]
async fn test_build_renders_a_page_template_with_urls_relative_to_depth() {
    let repo = page_template_repo();
    let output = build_site(&repo).await;
    let html = fs::read_to_string(output.join("clients/acme/2026-001/index.html")).unwrap();
    assert!(html.contains("<p class=\"row\">Design 301.0</p>"), "{html}");
    assert!(html.contains("Thanks."), "{html}");
    // `url()` and the idiom agree, relative to the page three levels down.
    assert!(
        html.contains("<img id=\"a\" src=\"../../../images/logo.png\">"),
        "{html}"
    );
    assert!(
        html.contains("<img id=\"b\" src=\"../../../images/logo.png\">"),
        "{html}"
    );
    // mbr's head, with the static build's relative asset base.
    assert!(html.contains("../../../.mbr/pico.min.css"), "{html}");
    assert!(output.join("images/logo.png").exists());
}

#[tokio::test]
async fn test_build_does_not_publish_page_templates() {
    let repo = page_template_repo();
    let output = build_site(&repo).await;
    assert!(
        fs::symlink_metadata(output.join("clients/acme/invoice.html")).is_err(),
        "the template is not published"
    );
    // A sibling no note names is an ordinary file.
    assert!(fs::symlink_metadata(output.join("clients/acme/row.html")).is_ok());
    let media = fs::read_to_string(output.join(".mbr/media.json")).unwrap();
    assert!(!media.contains("invoice.html"), "{media}");
    assert!(media.contains("row.html"), "{media}");
}

#[tokio::test]
async fn test_build_fails_listing_every_broken_page_template() {
    let repo = TestRepo::new();
    repo.create_markdown("a.md", "---\ntemplate: missing.html\n---\n\nA\n");
    repo.create_markdown("b/c.md", "---\ntemplate: t.html\n---\n\nC\n");
    repo.create_static_file("b/t.html", b"{{ nope.nope }}");
    repo.create_markdown("fine.md", "# Fine\n");
    let error = try_build_site(&repo).await.expect_err("the build fails");
    let message = error.to_string();
    assert!(message.contains("2 page template problem(s)"), "{message}");
    assert!(
        message.contains("a.md: template `missing.html` was not found"),
        "{message}"
    );
    assert!(
        message.contains("b/c.md: template `t.html` failed to render"),
        "{message}"
    );
    assert!(message.contains("nope"), "{message}");
}

#[tokio::test]
async fn test_build_publishes_frontmatter_links() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "customers/acme.md",
        "---\ntitle: Acme Corp\n---\nCustomer.\n",
    );
    repo.create_static_file("customers/msa.pdf", b"%PDF-1.4\n%%EOF\n");
    repo.create_markdown(
        "invoices/deep/inv-1.md",
        concat!(
            "---\n",
            "customer: \"[[Acme Corp]]\"\n",
            "contracts: [\"/customers/msa.pdf\"]\n",
            "template: /invoices/tpl.html\n",
            "---\nBody.\n"
        ),
    );
    repo.create_markdown(
        "invoices/tpl.html",
        "<a id=\"c\" href=\"{{ frontmatter_links.customer.url | safe }}\">{{ frontmatter_links.customer.title }}</a><a id=\"m\" href=\"{{ frontmatter_links.contracts[0].url | safe }}\">pdf</a>",
    );
    let output = build_site(&repo).await;

    // The customer's backlinks include the invoice, with its origin.
    let links: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output.join("customers/acme/links.json")).unwrap(),
    )
    .unwrap();
    let inbound = links["inbound"].as_array().unwrap();
    assert!(
        inbound.iter().any(|l| l["from"] == "/invoices/deep/inv-1/"
            && l["kind"] == "frontmatter"
            && l["key"] == "customer"),
        "{inbound:?}"
    );

    // site.json: resolved, site-absolute.
    let site: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output.join(".mbr/site.json")).unwrap()).unwrap();
    let invoice = site["markdown_files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["url_path"] == "/invoices/deep/inv-1/")
        .unwrap();
    assert_eq!(
        invoice["frontmatter_links"]["customer"]["url"],
        "/customers/acme/"
    );
    assert_eq!(
        invoice["frontmatter_links"]["contracts"][0]["resolved"],
        true
    );

    // The page template gets URLs relative to the page, as every static link is.
    let page = fs::read_to_string(output.join("invoices/deep/inv-1/index.html")).unwrap();
    assert!(
        page.contains(r#"<a id="c" href="../../../customers/acme/">Acme Corp</a>"#),
        "{page}"
    );
    assert!(
        page.contains(r#"<a id="m" href="../../../customers/msa.pdf">pdf</a>"#),
        "{page}"
    );
}

/// Built pages run under a strict `script-src`: no inline script, handler
/// attribute or `javascript:` URL, and the bootstrap that defines the page
/// globals is copied and loaded by a URL that reaches it from any depth.
#[tokio::test]
async fn test_built_pages_need_no_unsafe_inline() {
    let repo = TestRepo::new();
    repo.create_markdown("readme.md", "# Hello\n\n- [ ] task\n");
    repo.create_markdown("docs/deep/page.md", "---\ntitle: Deep\n---\n\n# Deep\n");

    let output = build_site(&repo).await;
    assert!(output.join(".mbr/mbr-bootstrap.js").is_file());

    for (page, bootstrap) in [
        ("readme/index.html", "../.mbr/mbr-bootstrap.js"),
        (
            "docs/deep/page/index.html",
            "../../../.mbr/mbr-bootstrap.js",
        ),
        ("docs/index.html", "../.mbr/mbr-bootstrap.js"),
        ("index.html", ".mbr/mbr-bootstrap.js"),
        ("404.html", "/.mbr/mbr-bootstrap.js"),
    ] {
        let html = read_page(&output.join(page));
        let violations =
            mbr::csp::strict_script_violations(&html, mbr::csp::TEMPLATE_INLINE_SCRIPT_HASHES);
        assert!(violations.is_empty(), "{page}: {violations:#?}");
        assert!(
            html.contains(&format!(r#"<script src="{bootstrap}""#)),
            "{page}: no bootstrap at {bootstrap}"
        );
    }
}

/// `raw_html` from the configuration applies to static builds too.
#[tokio::test]
async fn test_build_honours_raw_html_policy() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "note.md",
        "# Note\n\n<script>alert('x')</script>\n\n<kbd>Ctrl</kbd>\n",
    );
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        raw_html: mbr::raw_html::RawHtmlPolicy::Sanitize,
        ..Default::default()
    };
    let output_dir = repo.path().join("build");
    mbr::build::Builder::new(config, output_dir.clone())
        .expect("builder")
        .build()
        .await
        .expect("build");
    let html = read_page(&output_dir.join("note/index.html"));
    assert!(!html.contains("alert('x')"), "{html}");
    assert!(html.contains("<kbd>Ctrl</kbd>"), "{html}");
}

/// `collapsed_fences` (default: `ledgeline-report` on `type: report`) and
/// `claimed_languages` apply to static builds too: `<details>` needs no script.
#[tokio::test]
async fn test_build_collapses_and_claims_fences() {
    let repo = TestRepo::new();
    repo.create_markdown(
        "report.md",
        "---\ntype: report\n---\n# R\n\n```ledgeline-report\nbalance\n```\n\nAfter.\n",
    );
    let config = mbr::Config {
        root_dir: repo.path().to_path_buf(),
        claimed_languages: vec!["ledgeline-report".to_string()],
        ..Default::default()
    };
    let output_dir = repo.path().join("build");
    mbr::build::Builder::new(config, output_dir.clone())
        .expect("builder")
        .build()
        .await
        .expect("build");

    let html = fs::read_to_string(output_dir.join("report").join("index.html")).unwrap();
    assert!(
        html.contains(
            "<details class=\"mbr-fence-collapsed\"><summary>Show query</summary>\
             <pre data-mbr-claimed=\"ledgeline-report\"><code class=\"language-ledgeline-report\">balance\n</code></pre></details>"
        ),
        "{html}"
    );
    assert!(html.contains("<p>After.</p>"));
}

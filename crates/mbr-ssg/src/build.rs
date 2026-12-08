//! Static site generation module for mbr.
//!
//! Generates static HTML files from markdown, creating a deployable site.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use percent_encoding::percent_decode_str;
use walkdir::WalkDir;

use scraper::{Html, Selector};

use std::sync::Arc;

use papaya::HashMap as ConcurrentHashMap;

use mbr_core::{
    config::Config,
    embedded_katex, embedded_pico,
    errors::BuildError,
    link_index::{
        InboundLink, OutboundLink, PageLinks, resolve_outbound_links, resolve_relative_url,
        sort_inbound_links,
    },
    link_transform::{LinkTransformConfig, make_relative_url},
    markdown,
    media::MediaViewerType,
    oembed_cache::OembedCache,
    page_context::{self, ModeFlags, PageChrome, UrlMode, markdown_file_to_json},
    path_resolver::OwnedPathResolverConfig,
    repo::{MarkdownInfo, Repo},
    sorting::sort_files,
    templates::Templates,
    url_helpers::{generate_breadcrumbs, get_current_dir_name, get_parent_path},
};

/// The repository's config file, relative to `.mbr/`.
///
/// Never copied into the static output: it holds `edit_token_hash` and every
/// other operator-side setting, and the generated site is world-readable.
const MBR_PRIVATE_CONFIG_FILE: &str = "config.toml";

/// Maps each directory (relative path) to its direct child markdown files (as
/// template JSON with absolute `url_path`) and the set of immediate
/// subdirectory names. Built once per build so section pages resolve their
/// children in O(children) instead of rescanning all markdown files.
type DirChildrenIndex = HashMap<PathBuf, (Vec<serde_json::Value>, HashSet<String>)>;

/// Groups markdown files into a directory→children index in a single pass.
///
/// Each file is registered as a direct child of its containing directory and
/// contributes its first-level subdirectory name to each ancestor directory.
/// The stored file JSON keeps its absolute `url_path`; callers relativize and
/// sort their own slice. Root is keyed by the empty path.
fn build_dir_children_index<'a>(files: impl Iterator<Item = &'a MarkdownInfo>) -> DirChildrenIndex {
    let mut index: DirChildrenIndex = HashMap::new();
    index.entry(PathBuf::new()).or_default();
    for info in files {
        let trimmed = info.url_path.trim_start_matches('/').trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let components: Vec<&str> = trimmed.split('/').collect();
        let n = components.len();
        // Register the file as a direct child of its containing directory.
        let containing: PathBuf = components[..n - 1].iter().collect();
        index
            .entry(containing)
            .or_default()
            .0
            .push(markdown_file_to_json(info));
        // Register the immediate subdirectory name for each ancestor.
        for i in 0..n - 1 {
            let dir: PathBuf = components[..i].iter().collect();
            index
                .entry(dir)
                .or_default()
                .1
                .insert(components[i].to_string());
        }
    }
    index
}

/// Maximum build concurrency (parallel file processing limit).
const MAX_BUILD_CONCURRENCY: usize = 32;

/// Fallback concurrency when CPU core count detection fails.
const FALLBACK_BUILD_CONCURRENCY: usize = 4;

/// Calculate the directory depth from a URL path.
///
/// Examples:
/// - "/" or "" → 0
/// - "/docs/" → 1
/// - "/docs/guide/" → 2
fn url_depth(url_path: &str) -> usize {
    url_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .count()
}

/// Prints a progress stage message to stdout.
///
/// This bypasses the logging system to provide direct user feedback during builds.
fn print_stage(stage: &str) {
    print!("\r\x1b[K{}", stage);
    let _ = io::stdout().flush();
}

/// Prints a progress update with count/total to stdout.
///
/// Uses carriage return to update in place for a cleaner terminal experience.
fn print_progress(stage: &str, current: usize, total: usize) {
    print!("\r\x1b[K{} ({}/{})", stage, current, total);
    let _ = io::stdout().flush();
}

/// Formats a duration for display: "1.23s" or "1m 23.4s" for longer durations.
fn format_duration(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs >= 60.0 {
        format!("{:.0}m {:.1}s", (secs / 60.0).floor(), secs % 60.0)
    } else {
        format!("{:.2}s", secs)
    }
}

/// Prints a completed stage message with a newline.
fn print_stage_done(stage: &str, count: usize, duration: Option<Duration>) {
    if let Some(d) = duration {
        println!(
            "\r\x1b[K{} ... {} done ({})",
            stage,
            count,
            format_duration(d)
        );
    } else {
        println!("\r\x1b[K{} ... {} done", stage, count);
    }
}

/// Prints a completed stage message without count.
fn print_done(stage: &str, duration: Option<Duration>) {
    if let Some(d) = duration {
        println!("\r\x1b[K{} ... done ({})", stage, format_duration(d));
    } else {
        println!("\r\x1b[K{} ... done", stage);
    }
}

/// Normalize a path by resolving `.` and `..` components without requiring the path to exist.
fn normalize_path(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                // Pop the last component if we can (and it's not also a parent dir)
                if !components.is_empty() {
                    components.pop();
                }
            }
            std::path::Component::CurDir => {
                // Skip "." components
            }
            _ => {
                components.push(component);
            }
        }
    }
    components.iter().collect()
}

/// Returns true when `path` is `base` itself or lies strictly underneath it.
///
/// `Path::starts_with` is **not** a containment check: it compares components
/// without ever collapsing `..`, so `Path::new("build/../../evil")
/// .starts_with("build")` is `true`. Backslashes make that exploitable — on
/// Windows `\` is a real separator, so a frontmatter tag like
/// `..\..\..\Users\victim\pwned` joins into a genuine traversal that the
/// lexical guard waves through.
///
/// This instead strips the prefix and rejects the remainder if it contains any
/// component that can leave `base`: `ParentDir`, `RootDir` or a Windows
/// `Prefix`. `CurDir` (`.`) is harmless and allowed.
fn is_contained_in(base: &Path, path: &Path) -> bool {
    use std::path::Component;
    match path.strip_prefix(base) {
        Ok(suffix) => !suffix.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }),
        // Not under `base` at all (e.g. an absolute join replaced the base).
        Err(_) => false,
    }
}

/// What is wrong with one emitted `<a href>` in the generated site.
///
/// Reported through [`BrokenLink::reason`] so the build's stderr summary names
/// the actual defect; all three leave a reader stranded, just at different
/// moments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenLinkReason {
    /// Nothing in the output answers this href.
    Missing,
    /// A `..` climbed above the site root. Browsers clamp the excess segments
    /// (RFC 3986 §5.2.4), so the reader lands on an unrelated page rather than
    /// seeing an error. Also a root-relative href outside
    /// [`Config::base_url`], the path the site is deployed at.
    EscapesSiteRoot,
    /// The href reaches a *markdown page* (`<dir>/index.html` rendered from a
    /// note) but does not end in `/`. The page is served, so this looks fine —
    /// until the browser resolves that page's own relative links against
    /// `<dir>/`'s parent instead of `<dir>/` and every one of them 404s. A
    /// static host need not redirect to repair it.
    ///
    /// Only markdown pages, exactly as the server's `errors.json`
    /// (`page_errors`) judges it: a section listing or tag page links
    /// root-anchored, so a slashless href to one does no damage.
    MissingTrailingSlash,
}

impl std::fmt::Display for BrokenLinkReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Missing => "no such page or file",
            Self::EscapesSiteRoot => "escapes the site root",
            Self::MissingTrailingSlash => {
                "points at a page but has no trailing slash (breaks that page's relative links)"
            }
        };
        f.write_str(text)
    }
}

/// Judges one resolved link target against the generated output.
///
/// Uses O(1) HashSet lookups instead of filesystem stat() calls.
///
/// `href_path` is the href with any `#fragment` / `?query` already removed; its
/// trailing slash is what distinguishes "a page, addressed canonically" from
/// "a page, addressed at a URL whose relative links will all break".
/// `markdown_page_dirs` holds the output folders rendered from notes, the only
/// targets that slash is demanded of.
fn classify_link_target(
    path: &Path,
    href_path: &str,
    output_dir: &Path,
    valid_files: &HashSet<PathBuf>,
    markdown_page_dirs: &HashSet<PathBuf>,
) -> Option<BrokenLinkReason> {
    // Checked before existence: an escaping link that happens to land on a real
    // file outside the output is still wrong, and one that lands on nothing
    // deserves the accurate reason rather than a bare "missing".
    if !is_contained_in(output_dir, path) {
        return Some(BrokenLinkReason::EscapesSiteRoot);
    }
    if valid_files.contains(path) {
        return None;
    }
    if valid_files.contains(&path.join("index.html")) {
        let non_canonical = !href_path.ends_with('/') && markdown_page_dirs.contains(path);
        return non_canonical.then_some(BrokenLinkReason::MissingTrailingSlash);
    }
    Some(BrokenLinkReason::Missing)
}

/// The site-relative part of a root-relative `href` (fragment and query
/// already removed) on a site deployed at `base_url`, which is normalized
/// ([`mbr_core::config::normalize_base_url`]): the output folder is served at
/// `base_url`, so output file `x` answers `{base_url}x`. With `/my-repo/`,
/// `/my-repo/a/` → `a/` and `/my-repo` → `""`; `/a/` → `None`, because it
/// lies outside the deployment. With `/` every root-relative href is inside.
fn strip_base_url<'a>(href: &'a str, base_url: &str) -> Option<&'a str> {
    let rest = href.strip_prefix(base_url.trim_end_matches('/'))?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

/// Records the first error observed across parallel (rayon) workers.
///
/// Wraps a `Mutex<Option<E>>`. The guarded data is plain (no invariants a
/// panicking holder could break), so a poisoned lock is recovered with
/// `PoisonError::into_inner` rather than propagating the panic.
struct FirstError<E>(std::sync::Mutex<Option<E>>);

impl<E> FirstError<E> {
    fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<E>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns true if an error has already been recorded.
    fn is_set(&self) -> bool {
        self.lock().is_some()
    }

    /// Records `err` unless an earlier error was already recorded.
    fn record(&self, err: E) {
        let mut guard = self.lock();
        if guard.is_none() {
            *guard = Some(err);
        }
    }

    /// Consumes the tracker, yielding `Err(first_error)` if any was recorded.
    fn into_result(self) -> Result<(), E> {
        match self
            .0
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// How static assets are materialized into the build output directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetPlacement {
    /// Create a relative symlink pointing back at the source file. Effectively
    /// free, and the output tree stays small even for repos holding gigabytes
    /// of images and video.
    Symlink,
    /// Copy the file's bytes into the output directory.
    Copy,
}

impl AssetPlacement {
    /// The strategy used on the platform this binary was compiled for.
    ///
    /// Windows copies rather than symlinks: `CreateSymbolicLinkW` needs either
    /// Developer Mode or an elevated process, neither of which we can assume.
    /// Copying makes `--build` work out of the box at the cost of disk space.
    pub const fn for_current_platform() -> Self {
        if cfg!(windows) {
            Self::Copy
        } else {
            Self::Symlink
        }
    }

    /// Present-tense verb for progress output ("Linking"/"Copying").
    const fn progress_verb(self) -> &'static str {
        match self {
            Self::Symlink => "Linking",
            Self::Copy => "Copying",
        }
    }
}

/// Creates a filesystem symlink to a file.
///
/// Cross-platform shim so [`Builder::place_asset`] stays platform independent.
#[cfg(unix)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

/// Statistics from a build run.
#[derive(Debug, Default)]
pub struct BuildStats {
    pub markdown_pages: usize,
    pub section_pages: usize,
    pub tag_pages: usize,
    pub assets_linked: usize,
    pub duration: Duration,
    /// Whether Pagefind search indexing succeeded (None = not attempted)
    pub pagefind_indexed: Option<bool>,
    /// Number of broken links detected
    pub broken_links: usize,
    /// Number of pages whose YAML frontmatter failed to parse
    pub frontmatter_errors: usize,
    /// Number of links.json files written (for link tracking)
    pub link_files: usize,
}

/// A broken link detected during build.
#[derive(Debug, Clone)]
pub struct BrokenLink {
    /// The source page containing the broken link
    pub source_page: String,
    /// The broken link URL
    pub link_url: String,
    /// Why it is broken. Not every defect is a plain 404 — see
    /// [`BrokenLinkReason`] — and the two non-404 kinds are precisely the ones
    /// an author cannot diagnose from the URL alone.
    pub reason: BrokenLinkReason,
}

/// Static site builder.
pub struct Builder {
    config: Config,
    templates: Templates,
    output_dir: PathBuf,
    repo: Repo,
    /// Cache for OEmbed page metadata shared across all file renders
    oembed_cache: Arc<OembedCache>,
    /// `claimed_languages` and `collapsed_fences`, built once.
    fences: mbr_core::fences::FenceRules,
    /// Index of outbound links per page (url_path -> (is_index_file, links)).
    /// Used for building bidirectional link tracking during static builds.
    /// `is_index_file` is needed to correctly resolve relative URLs: non-index
    /// pages drop the trailing URL segment (file stem), index pages don't.
    build_link_index: Arc<ConcurrentHashMap<String, (bool, Vec<OutboundLink>)>>,
    /// Frontmatter (YAML) parse errors collected during the parallel render
    /// pass (url_path -> error message). Summarized to stderr after the build,
    /// mirroring broken-link reporting.
    frontmatter_errors: Arc<ConcurrentHashMap<String, String>>,
    /// Notes whose page template (`template:`) could not be used, collected
    /// during the parallel render pass (note path -> message). Any entry
    /// fails the build after the pass, listing all of them: a page template
    /// has no fallback, since publishing an invoice through the default page
    /// would publish the wrong document.
    page_template_errors: Arc<ConcurrentHashMap<String, String>>,
    /// Tells the link transform whether an extension-less target
    /// (`[x](../folder/file)`, `[x](/folder/file)`) is a page or folder — and
    /// therefore needs the trailing slash the URL convention requires — or a
    /// genuinely
    /// extension-less static file. Static output has no server to redirect a
    /// non-canonical URL to the canonical one, so getting this right at render
    /// time is the only chance.
    directory_url_probe: mbr_core::link_transform::DirectoryUrlProbe,
    /// Links that leave the repository: mapped into a symlink mount, else
    /// pointed at the shipped `.mbr/outside/` page. Never names an absolute
    /// path (a build may be published).
    outside_links: mbr_core::outside_link::OutsideLinkContext,
    /// `__MBR_CONFIG__.calendar`, serialized once for every page.
    calendar_chrome: page_context::CalendarChrome,
}

impl Builder {
    /// Creates a new Builder instance.
    pub fn new(config: Config, output_dir: PathBuf) -> Result<Self, BuildError> {
        let templates = Templates::new(&config.root_dir, config.template_folder.as_deref())?;
        let repo = Repo::init_from_config(&config);
        let oembed_cache = Arc::new(OembedCache::new(config.oembed_cache_size));
        let build_link_index = Arc::new(ConcurrentHashMap::new());
        let frontmatter_errors = Arc::new(ConcurrentHashMap::new());
        let page_template_errors = Arc::new(ConcurrentHashMap::new());

        tracing::debug!(
            "build: initialized oembed cache with {} bytes max",
            config.oembed_cache_size
        );

        // Built once, not per file: every rendered page shares it and the
        // closure only holds a few small owned strings.
        let directory_url_probe = mbr_core::link_transform::filesystem_directory_url_probe(
            OwnedPathResolverConfig::for_repo(
                &repo,
                &config.static_folder,
                &config.markdown_extensions,
                &config.index_file,
                mbr_core::config::tag_sources_to_url_sources(&config.tag_sources),
            ),
        );

        let outside_links = mbr_core::outside_link::OutsideLinkContext::for_repo(&repo);
        let calendar_chrome = page_context::CalendarChrome::new(&config.calendar);
        let fences = config.fence_rules();
        Ok(Builder {
            config,
            templates,
            output_dir,
            repo,
            oembed_cache,
            fences,
            build_link_index,
            frontmatter_errors,
            page_template_errors,
            directory_url_probe,
            outside_links,
            calendar_chrome,
        })
    }

    /// Joins a repo-derived relative path onto the output directory, rejecting
    /// anything that would land outside it.
    ///
    /// The relative part comes from data the repository controls — `url_path`
    /// values (which keep `..` when `repo::scan_folder` canonicalizes a
    /// directory symlink pointing out of the root) and frontmatter tag values —
    /// so it cannot be trusted to stay inside `output_dir`.
    ///
    /// Returns `None` after logging a warning; callers skip that one file
    /// rather than failing the whole build.
    fn safe_output_path(&self, relative: impl AsRef<Path>) -> Option<PathBuf> {
        let relative = relative.as_ref();
        let joined = self.output_dir.join(relative);
        if is_contained_in(&self.output_dir, &joined) {
            Some(joined)
        } else {
            tracing::warn!(
                "Skipping {}: it escapes the output directory {}",
                relative.display(),
                self.output_dir.display()
            );
            None
        }
    }

    /// Builds the static site.
    pub async fn build(&self) -> Result<BuildStats, BuildError> {
        let start = Instant::now();
        let mut stats = BuildStats::default();

        // Remove leftovers from an interrupted previous build *before* scanning:
        // an orphan that survives into the scan is indexed as real content, so
        // every asset inside it is listed a second time in site.json/media.json
        // and `place_assets` recreates the whole orphan inside the new output.
        self.sweep_stale_output_dirs();

        // Scan repository for all files
        let stage_start = Instant::now();
        print_stage("Scanning repository...");
        self.repo.scan_all()?;
        self.repo.scan_static_folder()?;
        // Build the typed-relationship index once all note titles are known.
        if self.config.relationship_tracking {
            self.repo.build_relationship_index();
        }
        // Build the global wikilink name index (always on) so body `[[Name]]`
        // links resolve globally during the render pass and link validation.
        self.repo.build_wikilink_index();
        let file_count = self.repo.markdown_files.pin().len() + self.repo.other_files.pin().len();
        print_stage_done(
            "Scanning repository",
            file_count,
            Some(stage_start.elapsed()),
        );

        // Prepare output directory. The previous output is renamed aside and
        // deleted on a background thread; the handle is joined at the end of
        // the build so a completed run never leaves an orphan behind.
        let stage_start = Instant::now();
        print_stage("Cleaning output directory...");
        let cleanup = self.prepare_output_dir()?;
        print_done("Cleaning output directory", Some(stage_start.elapsed()));

        // Render all markdown files
        stats.markdown_pages = self.render_markdown_files().await?;

        // Write links.json files (if link tracking is enabled)
        if self.config.link_tracking {
            stats.link_files = self.write_link_files().await?;
        }

        // Generate directory/section pages
        stats.section_pages = self.render_directory_pages().await?;

        // Generate tag pages (if enabled)
        if self.config.build_tag_pages {
            stats.tag_pages = self.render_tag_pages().await?;
        } else {
            println!("Generating tag pages ... skipped");
        }

        // Place assets (images, PDFs, etc.): symlinked on Unix, copied on Windows
        let stage_start = Instant::now();
        let asset_verb = AssetPlacement::for_current_platform().progress_verb();
        print_stage(&format!("{asset_verb} assets..."));
        stats.assets_linked = self.place_assets()?;
        print_stage_done(
            &format!("{asset_verb} assets"),
            stats.assets_linked,
            Some(stage_start.elapsed()),
        );

        // Handle static folder overlay
        let stage_start = Instant::now();
        print_stage("Processing static folder...");
        self.handle_static_folder()?;
        print_done("Processing static folder", Some(stage_start.elapsed()));

        // Handle .mbr folder (copy, write defaults, generate site.json)
        let stage_start = Instant::now();
        print_stage("Copying theme and assets...");
        self.handle_mbr_folder()?;
        print_done("Copying theme and assets", Some(stage_start.elapsed()));

        // Generate 404.html for GitHub Pages compatibility
        self.generate_404_page()?;

        // Generate media viewer pages (videos, pdfs, audio)
        self.generate_media_viewer_pages()?;
        self.generate_outside_link_page()?;

        // Validate internal links and report broken ones
        if self.config.skip_link_checks {
            println!("Validating links ... skipped");
        } else {
            let stage_start = Instant::now();
            print_stage("Validating links...");
            let broken_links = self.validate_links();
            stats.broken_links = broken_links.len();
            print_done("Validating links", Some(stage_start.elapsed()));

            if !broken_links.is_empty() {
                eprintln!(
                    "\n⚠️  Broken links detected ({} total):",
                    broken_links.len()
                );
                for link in &broken_links {
                    eprintln!(
                        "   {} → {} ({})",
                        link.source_page, link.link_url, link.reason
                    );
                }
                eprintln!();
            }
        }

        // Report any YAML frontmatter parse errors collected during rendering.
        // A failed parse discards the entire frontmatter (title, style, etc.),
        // so surface it the same way broken links are surfaced.
        {
            let guard = self.frontmatter_errors.pin();
            stats.frontmatter_errors = guard.len();
            if stats.frontmatter_errors > 0 {
                eprintln!(
                    "\n⚠️  Frontmatter parse errors ({} total):",
                    stats.frontmatter_errors
                );
                for (page, message) in guard.iter() {
                    eprintln!("   {page} → {message}");
                }
                eprintln!();
            }
        }

        // Run Pagefind to generate search index
        let stage_start = Instant::now();
        print_stage("Building search index...");
        stats.pagefind_indexed = Some(self.run_pagefind().await);
        if stats.pagefind_indexed == Some(true) {
            print_done("Building search index", Some(stage_start.elapsed()));
        } else {
            println!("\r\x1b[KBuilding search index ... skipped");
        }

        // Make sure the previous output directory is really gone. The delete ran
        // in the background for the whole build, so this is normally instant.
        self.finish_output_cleanup(cleanup);

        stats.duration = start.elapsed();
        Ok(stats)
    }

    /// Path the previous output directory is renamed to before deletion.
    ///
    /// Hidden (leading dot) so `repo::should_ignore` skips it if a build is
    /// interrupted before the delete finishes, and PID-independent so the next
    /// run recognizes and sweeps it. Returns `None` only for paths with no file
    /// name (e.g. `/`), which cannot be a build output anyway.
    fn stale_output_dir(&self) -> Option<PathBuf> {
        let name = self.output_dir.file_name()?.to_string_lossy().into_owned();
        let parent = self.output_dir.parent().unwrap_or(Path::new(""));
        Some(parent.join(format!(".{name}.mbr-old")))
    }

    /// Removes leftover "old output" directories from earlier interrupted builds.
    ///
    /// Sweeps both the current hidden `.<name>.mbr-old` shape and the legacy
    /// `<name>.old.<pid>` one (visible, so the scanner used to index it). The
    /// legacy match requires an all-digit PID suffix so a user directory such as
    /// `build.old.backup` is never touched.
    fn sweep_stale_output_dirs(&self) {
        let Some(name) = self.output_dir.file_name() else {
            return;
        };
        let name = name.to_string_lossy();
        let parent = match self.output_dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let hidden = format!(".{name}.mbr-old");
        let legacy_prefix = format!("{name}.old.");

        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let entry_name = entry.file_name();
            let entry_name = entry_name.to_string_lossy();
            let is_stale = entry_name == hidden
                || entry_name
                    .strip_prefix(&legacy_prefix)
                    .is_some_and(|pid| !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()));
            if !is_stale || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = entry.path();
            match fs::remove_dir_all(&path) {
                Ok(()) => tracing::debug!("Removed stale build directory {}", path.display()),
                Err(e) => tracing::warn!(
                    "Failed to remove stale build directory {}: {e}",
                    path.display()
                ),
            }
        }
    }

    /// Creates or cleans the output directory.
    ///
    /// Uses an atomic rename to move the old directory aside, then deletes it in a background
    /// thread. This lets the build start immediately instead of waiting for recursive removal,
    /// which is O(n) on the number of filesystem entries.
    ///
    /// Returns the deletion thread's handle plus the directory it is removing,
    /// so [`Builder::finish_output_cleanup`] can guarantee nothing is left over.
    fn prepare_output_dir(
        &self,
    ) -> Result<Option<(std::thread::JoinHandle<()>, PathBuf)>, BuildError> {
        let cleanup = if self.output_dir.exists() {
            // Rename old dir aside (O(1) atomic operation), then delete in background.
            let tmp_dir = self
                .stale_output_dir()
                .ok_or_else(|| BuildError::CreateDirFailed {
                    path: self.output_dir.clone(),
                    source: std::io::Error::other("output directory has no file name"),
                })?;
            // If a stale temp dir exists from a previous interrupted build, remove it first
            if tmp_dir.exists() {
                let _ = fs::remove_dir_all(&tmp_dir);
            }
            fs::rename(&self.output_dir, &tmp_dir).map_err(|e| BuildError::CreateDirFailed {
                path: self.output_dir.clone(),
                source: e,
            })?;
            // Spawn background thread to delete the old directory
            let to_delete = tmp_dir.clone();
            let handle = std::thread::spawn(move || {
                let _ = fs::remove_dir_all(&to_delete);
            });
            Some((handle, tmp_dir))
        } else {
            None
        };
        fs::create_dir_all(&self.output_dir).map_err(|e| BuildError::CreateDirFailed {
            path: self.output_dir.clone(),
            source: e,
        })?;
        Ok(cleanup)
    }

    /// Waits for the background deletion of the previous output to finish and
    /// removes anything it left behind, so a successful build never leaves an
    /// orphan directory for the next scan to trip over.
    fn finish_output_cleanup(&self, cleanup: Option<(std::thread::JoinHandle<()>, PathBuf)>) {
        let Some((handle, tmp_dir)) = cleanup else {
            return;
        };
        if handle.join().is_err() {
            tracing::warn!("Background cleanup of the previous build output panicked");
        }
        if tmp_dir.exists()
            && let Err(e) = fs::remove_dir_all(&tmp_dir)
        {
            tracing::warn!(
                "Failed to remove previous build output {}: {e}",
                tmp_dir.display()
            );
        }
    }

    /// Returns the effective build concurrency based on config or auto-detection.
    fn get_concurrency(&self) -> usize {
        self.config.build_concurrency.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| std::cmp::min(n.get() * 2, MAX_BUILD_CONCURRENCY))
                .unwrap_or(FALLBACK_BUILD_CONCURRENCY)
        })
    }

    /// Renders all markdown files to HTML in parallel.
    async fn render_markdown_files(&self) -> Result<usize, BuildError> {
        let stage_start = Instant::now();
        let markdown_files: Vec<_> = self
            .repo
            .markdown_files
            .pin()
            .iter()
            .map(|(path, info)| (path.clone(), info.clone()))
            .collect();

        let count = markdown_files.len();
        let concurrency = self.get_concurrency();

        tracing::info!(
            "Rendering {} markdown files with concurrency {}",
            count,
            concurrency
        );

        // Pre-build sibling index: group files by parent directory and sort each group once.
        // This turns O(n²) per-file sibling scanning into O(n log n) total.
        let sibling_index = {
            let mut index: HashMap<PathBuf, Vec<serde_json::Value>> = HashMap::new();
            for (_, info) in &markdown_files {
                let parent = info
                    .raw_path
                    .parent()
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                index
                    .entry(parent)
                    .or_default()
                    .push(markdown_file_to_json(info));
            }
            for siblings in index.values_mut() {
                sort_files(siblings, &self.config.sort);
            }
            Arc::new(index)
        };

        // Periodic-note navigation: built once for the whole build.
        let periodic_index = self.config.calendar.enabled.then(|| {
            let index = self.repo.periodic_index();
            for (url_path, duplicate) in index.duplicates() {
                tracing::warn!(
                    "{url_path} names the period {} already claimed by {}; it is left out of periodic navigation",
                    duplicate.period.key(),
                    duplicate.kept
                );
            }
            index
        });

        // Progress counter for parallel rendering
        let completed = Arc::new(AtomicUsize::new(0));
        print_progress("Rendering markdown", 0, count);

        // Use rayon for true CPU parallelism — render_single_markdown_sync does
        // zero async work (all fs ops are sync, oembed is disabled in build mode).
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(concurrency)
            .build()
            .map_err(|e| BuildError::CreateDirFailed {
                path: self.output_dir.clone(),
                source: std::io::Error::other(format!("Failed to create rayon thread pool: {}", e)),
            })?;

        // Clone Tera once before entering the rayon pool to avoid per-file
        // RwLock contention. Tera is ~KB of template AST, so this is cheap
        // compared to 44K+ lock acquisitions from competing rayon threads.
        let tera_snapshot = self.templates.tera_clone();

        let error: FirstError<BuildError> = FirstError::new();

        pool.install(|| {
            use rayon::prelude::*;
            markdown_files.par_iter().for_each(|(path, info)| {
                // Skip remaining files once an error has been recorded
                if error.is_set() {
                    return;
                }
                match self.render_single_markdown_sync(
                    path,
                    info,
                    &sibling_index,
                    periodic_index.as_ref(),
                    &tera_snapshot,
                ) {
                    Ok(()) => {
                        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        // Batch progress: only flush stdout every 100 files or at completion
                        // to avoid mutex contention from 44K+ competing rayon threads.
                        if done.is_multiple_of(100) || done == count {
                            print_progress("Rendering markdown", done, count);
                        }
                    }
                    Err(e) => error.record(e),
                }
            });
        });

        error.into_result()?;
        self.page_template_result()?;

        print_stage_done("Rendering markdown", count, Some(stage_start.elapsed()));
        Ok(count)
    }

    /// Writes links.json files for all pages with bidirectional link information.
    ///
    /// This method:
    /// 1. Builds an inbound link index by inverting the outbound links
    /// 2. Writes links.json files in parallel for each page
    async fn write_link_files(&self) -> Result<usize, BuildError> {
        let stage_start = Instant::now();
        print_stage("Building link index...");

        // Step 1: Build the inbound index by inverting outbound links
        // For each outbound link from page A to page B, create an inbound link on page B from A
        // Also collect the outbound index into a regular HashMap for thread-safe parallel access
        let outbound_guard = self.build_link_index.pin();
        let mut inbound_index: HashMap<String, Vec<InboundLink>> = HashMap::new();
        let mut outbound_index: HashMap<String, Vec<OutboundLink>> = HashMap::new();

        for (source_url, (is_index_file, outbound_links)) in outbound_guard.iter() {
            // `link_index::resolve_outbound_links` is the one resolution both
            // modes use: it drops anchor-only links (`[Top](#top)`, stored as
            // `to: ""`) and turns each raw, file-relative destination
            // (`beta.md`, `../notes/`) into the site-absolute URL of the page
            // its rendered href reaches (`/docs/beta/`). Published as-is, so
            // a static `links.json` says what the server's does; it used to
            // carry the raw destination, which every client read as
            // site-absolute and so resolved wrongly from any page below the
            // root.
            let outbound_links = resolve_outbound_links(
                outbound_links.clone(),
                &LinkTransformConfig {
                    markdown_extensions: self.config.markdown_extensions.clone(),
                    index_file: self.config.index_file.clone(),
                    is_index_file: *is_index_file,
                    url_depth: None,
                    current_page_url: source_url.clone(),
                    directory_url_probe: None,
                    outside_links: Some(self.outside_links.clone()),
                },
            );

            // Only internal links produce backlinks on their target. The
            // target is already resolved; this only normalizes a root-relative
            // one (`/docs`) to the page key (`/docs/`).
            for link in outbound_links.iter().filter(|link| link.internal) {
                let target_url = resolve_relative_url(source_url, &link.to, true);

                let inbound_link = InboundLink {
                    from: source_url.clone(),
                    text: link.text.clone(),
                    anchor: link.anchor.clone(),
                    origin: link.origin.clone(),
                };

                inbound_index
                    .entry(target_url)
                    .or_default()
                    .push(inbound_link);
            }

            // Copy outbound links to our local HashMap
            outbound_index.insert(source_url.clone(), outbound_links);
        }

        // The loop above iterated `build_link_index`, a papaya map with a
        // randomly-seeded hasher, so every target's backlinks arrived in a
        // different order on each run and each page's links.json churned
        // between two builds of an unchanged repository. Outbound lists are
        // left alone: they come off the parser event stream in document order,
        // which is already stable and is more useful to a reader than sorting.
        for links in inbound_index.values_mut() {
            sort_inbound_links(links);
        }

        // Step 2: Collect all known page URLs that can actually render backlinks.
        // We intentionally exclude inbound_index keys here — those may contain URLs
        // to static files (PDFs, images) which can't display backlinks. Creating
        // directories for them would shadow the actual file symlinks during asset linking.
        let all_page_urls: HashSet<String> = {
            let mut urls: HashSet<String> = outbound_index.keys().cloned().collect();

            // Include all markdown pages (even those without links)
            for (_, info) in self.repo.markdown_files.pin().iter() {
                urls.insert(info.url_path.clone());
            }

            // Include tag page URLs if tag pages are enabled
            if self.config.build_tag_pages {
                for tag_source in &self.config.tag_sources {
                    let source = tag_source.url_source();

                    // Add tag source index URL (e.g., "/tags/")
                    urls.insert(format!("/{}/", source));

                    // Add individual tag page URLs (e.g., "/tags/rust/")
                    for tag in self.repo.tag_index.get_all_tags(&source) {
                        urls.insert(format!("/{}/{}/", source, tag.normalized));
                    }
                }
            }

            urls
        };

        let count = all_page_urls.len();
        let concurrency = self.get_concurrency();

        // Progress counter for parallel writing
        let completed = Arc::new(AtomicUsize::new(0));
        print_progress("Writing link files", 0, count);

        let page_urls: Vec<String> = all_page_urls.into_iter().collect();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(concurrency)
            .build()
            .map_err(|e| BuildError::CreateDirFailed {
                path: self.output_dir.clone(),
                source: std::io::Error::other(format!("Failed to create rayon thread pool: {}", e)),
            })?;

        let error: FirstError<BuildError> = FirstError::new();

        pool.install(|| {
            use rayon::prelude::*;
            page_urls.par_iter().for_each(|url_path| {
                if error.is_set() {
                    return;
                }
                match self.write_single_link_file(url_path, &outbound_index, &inbound_index) {
                    Ok(()) => {
                        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        if done.is_multiple_of(100) || done == count {
                            print_progress("Writing link files", done, count);
                        }
                    }
                    Err(e) => error.record(e),
                }
            });
        });

        error.into_result()?;

        print_stage_done("Writing link files", count, Some(stage_start.elapsed()));
        Ok(count)
    }

    /// Writes a single links.json file for a page.
    fn write_single_link_file(
        &self,
        url_path: &str,
        outbound_index: &HashMap<String, Vec<OutboundLink>>,
        inbound_index: &HashMap<String, Vec<InboundLink>>,
    ) -> Result<(), BuildError> {
        // Try to build tag page outbound links, or fall back to the index
        let outbound = self
            .try_build_tag_outbound(url_path)
            .unwrap_or_else(|| outbound_index.get(url_path).cloned().unwrap_or_default());
        let inbound = inbound_index.get(url_path).cloned().unwrap_or_default();

        // Typed relationships (declared + derived) for this page, if enabled.
        let relationships = if self.config.relationship_tracking {
            self.repo.relationship_index.get(url_path)
        } else {
            Vec::new()
        };

        let page_links = PageLinks {
            inbound,
            outbound,
            relationships,
        };

        // Determine output path: url_path → build/{url_path}/links.json
        let url_path_stripped = url_path.trim_start_matches('/');
        let relative = if url_path_stripped.is_empty() || url_path == "/" {
            PathBuf::from("links.json")
        } else {
            Path::new(url_path_stripped).join("links.json")
        };
        let Some(output_path) = self.safe_output_path(&relative) else {
            return Ok(());
        };

        // Create parent directories
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        // Write JSON file
        let json = serde_json::to_string(&page_links).map_err(|e| BuildError::WriteFailed {
            path: output_path.clone(),
            source: std::io::Error::other(format!("JSON serialization failed: {}", e)),
        })?;

        fs::write(&output_path, json).map_err(|e| BuildError::WriteFailed {
            path: output_path,
            source: e,
        })?;

        Ok(())
    }

    /// Fails with every page-template problem the render pass recorded, in
    /// note order, or does nothing when there was none.
    fn page_template_result(&self) -> Result<(), BuildError> {
        let guard = self.page_template_errors.pin();
        if guard.is_empty() {
            return Ok(());
        }
        let mut problems: Vec<(String, String)> = guard
            .iter()
            .map(|(note, message)| (note.clone(), message.clone()))
            .collect();
        problems.sort();
        Err(BuildError::PageTemplates { problems })
    }

    /// Synchronous version of `render_single_markdown` for use with rayon parallelism.
    ///
    /// All I/O in the render pipeline is already synchronous (std::fs, pulldown-cmark,
    /// Tera templates, papaya concurrent HashMap). This avoids the overhead of an async
    /// runtime when oembed fetching is disabled (the default in build mode).
    ///
    /// Takes a pre-cloned `&Tera` to avoid `Arc<RwLock<Tera>>` contention when
    /// many rayon threads render in parallel.
    fn render_single_markdown_sync(
        &self,
        path: &Path,
        info: &MarkdownInfo,
        sibling_index: &HashMap<PathBuf, Vec<serde_json::Value>>,
        periodic_index: Option<&mbr_core::calendar::PeriodicIndex>,
        tera: &tera::Tera,
    ) -> Result<(), BuildError> {
        // Determine if this is an index file (which doesn't need ../ prefix for links)
        let is_index_file = path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|f| f == self.config.index_file);

        let link_transform_config = LinkTransformConfig {
            markdown_extensions: self.config.markdown_extensions.clone(),
            index_file: self.config.index_file.clone(),
            is_index_file,
            url_depth: Some(url_depth(&info.url_path)),
            current_page_url: info.url_path.clone(),
            directory_url_probe: Some(self.directory_url_probe.clone()),
            outside_links: Some(self.outside_links.clone()),
        };

        tracing::debug!("build: rendering {}", path.display());

        // Render markdown to HTML synchronously
        // In build mode, server_mode=false and transcode is disabled (transcode is server-only).
        // Build mode defaults `mark_incomplete=false` (off unless config/CLI override).
        let valid_tag_sources = mbr_core::config::tag_sources_to_set(&self.config.tag_sources);
        let mark_incomplete = self.config.mark_incomplete.unwrap_or(false);
        let render_result = markdown::render_sync_from_vault(
            self.repo.vault().as_ref(),
            path.to_path_buf(),
            &self.config.root_dir,
            self.config.oembed_timeout_ms,
            link_transform_config,
            Some(self.oembed_cache.clone()),
            false, // server_mode is false in build mode
            false, // transcode is disabled in build mode
            valid_tag_sources,
            // Hardcoded, not read from config: `data-mbr-line` anchors a review
            // selection back to a *live* file, and a static build has no server
            // to send it to. Same treatment as `tasks_enabled` below, and it is
            // what makes `build_emits_no_data_mbr_line` unconditional.
            markdown::ReviewLines::Omit,
            mark_incomplete,
            &self.config.incomplete_markers,
            Some(self.repo.wikilink_index.clone()),
            self.config.raw_html,
            &self.fences,
        )
        .map_err(|e| BuildError::RenderFailed {
            path: path.to_path_buf(),
            source: Box::new(mbr_core::MbrError::Io(std::io::Error::other(e.to_string()))),
        })?;
        // Record any frontmatter parse error so it can be summarized after the
        // parallel render pass completes (mirrors broken-link reporting).
        if let Some(err) = render_result.frontmatter_error {
            self.frontmatter_errors
                .pin()
                .insert(info.url_path.clone(), err);
        }

        let mut frontmatter = render_result.frontmatter;
        let headings = render_result.headings;
        let html = render_result.html;
        let outbound_links = render_result.outbound_links;
        let has_h1 = render_result.has_h1;
        let word_count = render_result.word_count;
        let contact = render_result.contact;
        let slides = render_result.slides;
        let frontmatter_value = render_result.frontmatter_value;
        // Re-checked against the repository (the render assumed the targets
        // exist); none to check for most notes.
        let mut frontmatter_links = render_result.frontmatter_links;
        if !frontmatter_links.is_empty() {
            mbr_core::frontmatter_links::check_targets(
                &mut frontmatter_links,
                &self.repo.link_lookup(),
            );
        }
        let readability_counts = mbr_core::readability::ReadabilityCounts {
            words: render_result.word_count,
            sentences: render_result.sentence_count,
            syllables: render_result.syllable_count,
        };
        let readability_scores = mbr_core::readability::scores(&readability_counts);

        // The note's own page template. A problem is recorded and the page is
        // not written; the build fails once every page has been tried, so one
        // run lists every broken template.
        let note_label = || mbr_core::url_path::path_to_url(&info.raw_path);
        let page_template = match mbr_core::page_template::requested_template_unless_disabled(
            &frontmatter,
            &self.config.page_templates_disabled_for,
        ) {
            None => None,
            Some(requested) => match requested.and_then(|template| {
                let vault = self.repo.vault();
                let note = vault.vault_path(path).map_err(|_| {
                    mbr_core::page_template::PageTemplateError::OutsideRoot {
                        template: template.to_string(),
                    }
                })?;
                mbr_core::page_template::resolve_page_template(
                    vault.as_ref(),
                    &note,
                    template,
                    self.repo.exempt_hidden_dirs(),
                )
            }) {
                Ok(template) => Some(template),
                Err(e) => {
                    self.page_template_errors
                        .pin()
                        .insert(note_label(), e.to_string());
                    return Ok(());
                }
            },
        };

        // Store outbound links in the build link index for generating links.json files
        if self.config.link_tracking && !outbound_links.is_empty() {
            self.build_link_index
                .pin()
                .insert(info.url_path.clone(), (is_index_file, outbound_links));
        }

        tracing::debug!("build: rendered {}", path.display());

        // Add markdown_source to frontmatter
        frontmatter.insert(
            "markdown_source".to_string(),
            serde_json::Value::String(info.url_path.clone()),
        );

        // Indicate static mode (no dynamic search endpoint)
        // Boolean false is falsy in Tera templates
        frontmatter.insert("server_mode".to_string(), serde_json::json!(false));

        // Calculate page depth for relative path generation
        let depth = url_depth(&info.url_path);

        // File path (relative to root) for reference
        let relative_path = path
            .strip_prefix(&self.config.root_dir)
            .unwrap_or(path)
            .to_string_lossy();

        // Modified date from file metadata
        let modified_secs = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        // Prev/next sibling pages come from the pre-built index
        let parent_dir = info
            .raw_path
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf();
        let empty_siblings = Vec::new();
        let siblings = sibling_index.get(&parent_dir).unwrap_or(&empty_siblings);

        // Periodic-note navigation, relativized by `markdown_extra_context`.
        let calendar_nav = periodic_index.and_then(|index| {
            let period = info.calendar.as_ref()?.period?;
            Some(index.nav(&period))
        });

        // Build the extra context (navigation, TOC, readability, chrome) via
        // the shared builder; static builds relativize URLs to the page depth.
        let mut extra_context = page_context::markdown_extra_context(
            &page_context::MarkdownPageParams {
                breadcrumb_path: std::path::Path::new(&info.url_path),
                headings: &headings,
                has_h1,
                word_count,
                readability: &readability_scores,
                file_path: &relative_path,
                modified_secs,
                current_url: &info.url_path,
                siblings,
                slides: slides.as_ref().map(|s| &s.settings),
                calendar_nav: calendar_nav.as_ref(),
                frontmatter: Some(&frontmatter_value),
                frontmatter_links: Some(&frontmatter_links),
            },
            &page_context::MarkdownContextOptions {
                tag_sources: &self.config.tag_sources,
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                // Both flashcard options apply to static builds too: Concentric
                // runs session-only there, and the indicators read the history
                // already in the page.
                flashcards_concentric_threshold: self.config.flashcards_concentric_threshold,
                flashcards_progress_indicators: self.config.flashcards_progress_indicators,
                // Static builds never carry the task browser: the task index
                // reads live files, which a published site does not have.
                tasks_enabled: false,
                // Hardcoded, exactly as `tasks_enabled` is: a static build never
                // emits `data-mbr-line`, so the page must not claim it did.
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_prefix: &self.config.title_prefix,
                title_suffix: &self.config.title_suffix,
                // No live repo to scope review storage against in a static build.
                root_dir: None,
                slides: &self.config.slides,
                calendar: &self.calendar_chrome,
            },
            &page_context::UrlMode::RelativeToDepth(depth),
        );
        // The backlink count is left to the browser (from this page's own
        // links.json), since the inbound side is only inverted after every
        // page has rendered.
        if contact.is_some() {
            let relationships = if self.config.relationship_tracking {
                self.repo.relationship_index.get(&info.url_path)
            } else {
                Vec::new()
            };
            page_context::insert_contact(
                &mut extra_context,
                contact,
                &relationships,
                self.repo.relationship_index.registry(),
                None,
                &page_context::UrlMode::RelativeToDepth(depth),
            );
        }

        // Render through template (lock-free — uses pre-cloned Tera)
        let html_output = match page_template {
            Some(template) => match Templates::render_page_template_with_tera(
                tera,
                &template,
                &html,
                frontmatter,
                extra_context,
            ) {
                Ok(html) => html,
                Err(e) => {
                    self.page_template_errors
                        .pin()
                        .insert(note_label(), e.to_string());
                    return Ok(());
                }
            },
            None => Templates::render_markdown_with_tera(tera, &html, frontmatter, extra_context)?,
        };

        // Determine output path: url_path → build/{url_path}/index.html
        let url_path = info.url_path.trim_start_matches('/');
        let relative = if url_path.is_empty() || url_path == "/" {
            PathBuf::from("index.html")
        } else {
            Path::new(url_path).join("index.html")
        };
        let Some(output_path) = self.safe_output_path(&relative) else {
            return Ok(());
        };

        // Create parent directories
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        // Write HTML file
        fs::write(&output_path, html_output).map_err(|e| BuildError::WriteFailed {
            path: output_path,
            source: e,
        })?;

        Ok(())
    }

    /// Generates directory/section pages in parallel.
    async fn render_directory_pages(&self) -> Result<usize, BuildError> {
        let stage_start = Instant::now();
        // Collect all directories that need section pages
        let mut directories: HashSet<PathBuf> = HashSet::new();

        // Add root directory
        directories.insert(PathBuf::new());

        // Add all parent directories of markdown files
        for (_, info) in self.repo.markdown_files.pin().iter() {
            let url_path = info.url_path.trim_start_matches('/').trim_end_matches('/');
            if !url_path.is_empty() {
                let mut current = PathBuf::new();
                for component in Path::new(url_path)
                    .parent()
                    .into_iter()
                    .flat_map(|p| p.components())
                {
                    if let std::path::Component::Normal(s) = component {
                        current.push(s);
                        directories.insert(current.clone());
                    }
                }
            }
        }

        let count = directories.len();
        let concurrency = self.get_concurrency();

        tracing::info!(
            "Rendering {} directory pages with concurrency {}",
            count,
            concurrency
        );

        // Pre-build a directory→children index so each section page looks up its
        // direct child files and immediate subdirectories in O(children) instead
        // of rescanning every markdown file (was O(dirs × files)). Mirrors the
        // `sibling_index` in `render_markdown_files`. File JSON keeps its
        // absolute `url_path`; each page relativizes + sorts its own slice, so
        // output ordering/behavior is preserved.
        let dir_index = Arc::new(build_dir_children_index(
            self.repo.markdown_files.pin().iter().map(|(_, info)| info),
        ));
        // Each folder's index-note frontmatter, keyed by folder URL, so a
        // section page can order its subfolders the way the sidebar does.
        let folder_frontmatter = mbr_core::sorting::folder_index_frontmatter(
            self.repo.markdown_files.pin().iter().map(|(_, info)| info),
            &self.config.index_file,
        );

        // Clone Tera once before entering the rayon pool to avoid per-file lock contention
        let tera_snapshot = self.templates.tera_clone();

        // Progress counter for parallel rendering
        let completed = Arc::new(AtomicUsize::new(0));
        print_progress("Generating sections", 0, count);

        // Convert HashSet to Vec for rayon iteration
        let directories: Vec<_> = directories.into_iter().collect();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(concurrency)
            .build()
            .map_err(|e| BuildError::CreateDirFailed {
                path: self.output_dir.clone(),
                source: std::io::Error::other(format!("Failed to create rayon thread pool: {}", e)),
            })?;

        let error: FirstError<BuildError> = FirstError::new();

        pool.install(|| {
            use rayon::prelude::*;
            directories.par_iter().for_each(|dir| {
                if error.is_set() {
                    return;
                }
                match self.render_directory_page_sync(
                    dir,
                    &dir_index,
                    &folder_frontmatter,
                    &tera_snapshot,
                ) {
                    Ok(()) => {
                        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        if done.is_multiple_of(100) || done == count {
                            print_progress("Generating sections", done, count);
                        }
                    }
                    Err(e) => error.record(e),
                }
            });
        });

        error.into_result()?;

        print_stage_done("Generating sections", count, Some(stage_start.elapsed()));
        Ok(count)
    }

    /// Renders a single directory page synchronously with a pre-cloned Tera.
    ///
    /// `dir_index` maps each directory to its direct child files (as JSON with
    /// absolute `url_path`) and immediate subdirectory names, so this avoids a
    /// full rescan of the repository per directory.
    fn render_directory_page_sync(
        &self,
        relative_dir: &Path,
        dir_index: &DirChildrenIndex,
        folder_frontmatter: &HashMap<String, mbr_core::markdown::SimpleMetadata>,
        tera: &tera::Tera,
    ) -> Result<(), BuildError> {
        let is_root = relative_dir.as_os_str().is_empty();

        // Calculate page depth for relative path generation
        let depth = if is_root {
            0
        } else {
            relative_dir.components().count()
        };

        // Build context for template
        let mut context: HashMap<String, serde_json::Value> = HashMap::new();

        // Breadcrumbs with relative URLs
        let breadcrumbs = generate_breadcrumbs(relative_dir);
        let breadcrumbs_json =
            page_context::breadcrumbs_to_json(&breadcrumbs, &UrlMode::RelativeToDepth(depth));
        context.insert(
            "breadcrumbs".to_string(),
            serde_json::Value::Array(breadcrumbs_json),
        );

        // Current directory name
        let current_dir_name = if is_root {
            "Home".to_string()
        } else {
            get_current_dir_name(relative_dir)
        };
        context.insert(
            "current_dir_name".to_string(),
            serde_json::Value::String(current_dir_name),
        );

        // Parent path (relative)
        if let Some(parent) = get_parent_path(relative_dir) {
            let relative_parent = make_relative_url(&parent, depth);
            context.insert(
                "parent_path".to_string(),
                serde_json::Value::String(relative_parent),
            );
        }

        // Collect files in this directory. `path_to_url` keeps this comparable
        // to the `/`-separated `url_path` values stored on each file.
        let dir_prefix = if is_root {
            "/".to_string()
        } else {
            format!("/{}/", mbr_core::url_path::path_to_url(relative_dir))
        };

        // Look up this directory's direct child files and immediate subdirs from
        // the pre-built index (O(children) rather than a full repo rescan).
        let empty_children: (Vec<serde_json::Value>, HashSet<String>) = Default::default();
        let (dir_files, dir_subdirs) = dir_index.get(relative_dir).unwrap_or(&empty_children);

        // Relativize each file's url_path for this page's depth.
        let mut files: Vec<serde_json::Value> = dir_files
            .iter()
            .map(|file_json| {
                let mut file_json = file_json.clone();
                if let Some(obj) = file_json.as_object_mut()
                    && let Some(abs_url) = obj.get("url_path").and_then(|v| v.as_str())
                {
                    obj.insert(
                        "url_path".to_string(),
                        serde_json::Value::String(make_relative_url(abs_url, depth)),
                    );
                }
                file_json
            })
            .collect();

        // Sort files using configurable sort order
        sort_files(&mut files, &self.config.sort);

        context.insert("files".to_string(), serde_json::Value::Array(files));

        // Subfolder entries with relative url_path, in sidebar order. The
        // index is a `HashSet`, so without the sort this order changed on every
        // build.
        let mut subdirs_json: Vec<serde_json::Value> = dir_subdirs
            .iter()
            .map(|name| {
                let abs_url_path = if is_root {
                    format!("/{}/", name)
                } else {
                    format!("{}{}/", dir_prefix, name)
                };
                mbr_core::sorting::folder_entry(
                    name,
                    make_relative_url(&abs_url_path, depth),
                    folder_frontmatter.get(&abs_url_path),
                )
            })
            .collect();
        mbr_core::sorting::sort_folders(&mut subdirs_json, &self.config.sort);
        context.insert(
            "subdirs".to_string(),
            serde_json::Value::Array(subdirs_json),
        );

        // Pass tag_sources configuration for frontend (consistent with markdown pages)
        context.insert(
            "tag_sources".to_string(),
            serde_json::json!(page_context::tag_sources_json(&self.config.tag_sources)),
        );

        // Mode flags, sidebar navigation configuration, and title affixes
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Static { depth },
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                // The task browser needs a live server; a published site has none.
                tasks_enabled: false,
                // Hardcoded, exactly as `tasks_enabled` is: a static build never
                // emits `data-mbr-line`, so the page must not claim it did.
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_affixes: Some((&self.config.title_prefix, &self.config.title_suffix)),
                // No live repo to scope review storage against in a static build.
                root_dir: None,
                calendar: &self.calendar_chrome,
            },
        );

        // Render template (lock-free — uses pre-cloned Tera)
        let template_name = if is_root { "home.html" } else { "section.html" };
        let html_output = Templates::render_template_with_tera(tera, template_name, context)?;

        // Determine output path
        let relative = if is_root {
            PathBuf::from("index.html")
        } else {
            relative_dir.join("index.html")
        };
        let Some(output_path) = self.safe_output_path(&relative) else {
            return Ok(());
        };

        // Only write if file doesn't exist (markdown files take precedence)
        if !output_path.exists() {
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }

            fs::write(&output_path, html_output).map_err(|e| BuildError::WriteFailed {
                path: output_path,
                source: e,
            })?;
        }

        Ok(())
    }

    /// Generates tag pages in parallel.
    ///
    /// For each configured tag source, generates:
    /// - A tag source index page at `/{source}/`
    /// - Individual tag pages at `/{source}/{value}/`
    async fn render_tag_pages(&self) -> Result<usize, BuildError> {
        let stage_start = Instant::now();
        // Collect all tag pages to render (source index + individual tags)
        let mut tasks: Vec<(String, Option<String>)> = Vec::new(); // (source, Some(value)) or (source, None for index)

        for tag_source in &self.config.tag_sources {
            let source = tag_source.url_source();

            // Check if this source has any tags
            if !self.repo.tag_index.has_source(&source) {
                continue;
            }

            // Add source index page
            tasks.push((source.clone(), None));

            // Add individual tag pages
            for tag_info in self.repo.tag_index.get_all_tags(&source) {
                tasks.push((source.clone(), Some(tag_info.normalized)));
            }
        }

        if tasks.is_empty() {
            println!("Generating tag pages ... skipped (no tags)");
            return Ok(0);
        }

        let count = tasks.len();
        let concurrency = self.get_concurrency();

        tracing::info!(
            "Rendering {} tag pages with concurrency {}",
            count,
            concurrency
        );

        // Clone Tera once before entering the rayon pool to avoid per-file lock contention
        let tera_snapshot = self.templates.tera_clone();

        // Progress counter for parallel rendering
        let completed = Arc::new(AtomicUsize::new(0));
        print_progress("Generating tag pages", 0, count);

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(concurrency)
            .build()
            .map_err(|e| BuildError::CreateDirFailed {
                path: self.output_dir.clone(),
                source: std::io::Error::other(format!("Failed to create rayon thread pool: {}", e)),
            })?;

        let error: FirstError<BuildError> = FirstError::new();

        pool.install(|| {
            use rayon::prelude::*;
            tasks.par_iter().for_each(|(source, value)| {
                if error.is_set() {
                    return;
                }
                let result = if let Some(tag_value) = value {
                    self.render_single_tag_page_sync(source, tag_value, &tera_snapshot)
                } else {
                    self.render_tag_source_index_sync(source, &tera_snapshot)
                };
                match result {
                    Ok(()) => {
                        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                        if done.is_multiple_of(100) || done == count {
                            print_progress("Generating tag pages", done, count);
                        }
                    }
                    Err(e) => error.record(e),
                }
            });
        });

        error.into_result()?;

        print_stage_done("Generating tag pages", count, Some(stage_start.elapsed()));
        Ok(count)
    }

    /// Synchronous version of tag page rendering for use with rayon.
    /// Takes a pre-cloned `&Tera` to avoid lock contention.
    fn render_single_tag_page_sync(
        &self,
        source: &str,
        value: &str,
        tera: &tera::Tera,
    ) -> Result<(), BuildError> {
        let context = self.build_single_tag_page_context(source, value);
        let context = match context {
            Some(c) => c,
            None => return Ok(()),
        };

        let html_output = Templates::render_template_with_tera(tera, "tag.html", context.0)?;

        // Write file (context.1 = output_path)
        if !context.1.exists() {
            if let Some(parent) = context.1.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
            fs::write(&context.1, html_output).map_err(|e| BuildError::WriteFailed {
                path: context.1,
                source: e,
            })?;
        }

        Ok(())
    }

    /// Synchronous version of tag source index rendering for use with rayon.
    fn render_tag_source_index_sync(
        &self,
        source: &str,
        tera: &tera::Tera,
    ) -> Result<(), BuildError> {
        let context = self.build_tag_source_index_context(source);
        let context = match context {
            Some(c) => c,
            None => return Ok(()),
        };

        let html_output = Templates::render_template_with_tera(tera, "tag_index.html", context.0)?;

        if !context.1.exists() {
            if let Some(parent) = context.1.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
            fs::write(&context.1, html_output).map_err(|e| BuildError::WriteFailed {
                path: context.1,
                source: e,
            })?;
        }

        Ok(())
    }

    /// Builds context and output path for a single tag page.
    /// Returns None if the tag should be skipped (empty sanitized path).
    fn build_single_tag_page_context(
        &self,
        source: &str,
        value: &str,
    ) -> Option<(HashMap<String, serde_json::Value>, PathBuf)> {
        // Labels (fallback: raw source name)
        let (singular_label, plural_label) =
            page_context::tag_labels(&self.config.tag_sources, source, source);

        let display_value = self
            .repo
            .tag_index
            .get_tag_display(source, value)
            .unwrap_or_else(|| value.to_string());

        let pages = self.repo.tag_index.get_pages(source, value);
        let url_path = format!("/{}/{}/", source, value);
        let depth = url_depth(&url_path);

        let mut context: HashMap<String, serde_json::Value> = HashMap::new();
        page_context::insert_tag_page_keys(
            &mut context,
            source,
            &display_value,
            &singular_label,
            &plural_label,
            &pages,
            &UrlMode::RelativeToDepth(depth),
        );
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Static { depth },
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                // The task browser needs a live server; a published site has none.
                tasks_enabled: false,
                // Hardcoded, exactly as `tasks_enabled` is: a static build never
                // emits `data-mbr-line`, so the page must not claim it did.
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_affixes: Some((&self.config.title_prefix, &self.config.title_suffix)),
                // No live repo to scope review storage against in a static build.
                root_dir: None,
                calendar: &self.calendar_chrome,
            },
        );

        // Tag pages have synthetic breadcrumbs (Home > plural label)
        let breadcrumbs_json = vec![
            serde_json::json!({
                "name": "Home",
                "url": make_relative_url("/", depth)
            }),
            serde_json::json!({
                "name": plural_label,
                "url": make_relative_url(&format!("/{}/", source), depth)
            }),
        ];
        context.insert(
            "breadcrumbs".to_string(),
            serde_json::Value::Array(breadcrumbs_json),
        );
        context.insert(
            "current_dir_name".to_string(),
            serde_json::Value::String(display_value),
        );

        // Sanitize source and value to prevent path traversal
        let safe_source = mbr_core::wikilink::sanitize_path_component(source);
        let safe_value = mbr_core::wikilink::sanitize_path_component(value);
        if safe_source.is_empty() || safe_value.is_empty() {
            tracing::warn!(
                "Skipping tag page with empty sanitized source={source:?} value={value:?}"
            );
            return None;
        }

        let relative = Path::new(&safe_source).join(&safe_value).join("index.html");
        let output_path = self.safe_output_path(&relative)?;

        Some((context, output_path))
    }

    /// Builds context and output path for a tag source index page.
    /// Returns None if the source should be skipped (empty sanitized path).
    fn build_tag_source_index_context(
        &self,
        source: &str,
    ) -> Option<(HashMap<String, serde_json::Value>, PathBuf)> {
        // Labels (fallback: raw source name)
        let (singular_label, plural_label) =
            page_context::tag_labels(&self.config.tag_sources, source, source);

        let tags = self.repo.tag_index.get_all_tags(source);
        let url_path = format!("/{}/", source);
        let depth = url_depth(&url_path);

        let mut context: HashMap<String, serde_json::Value> = HashMap::new();
        page_context::insert_tag_index_keys(
            &mut context,
            source,
            &singular_label,
            &plural_label,
            &tags,
        );
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::Static { depth },
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                // The task browser needs a live server; a published site has none.
                tasks_enabled: false,
                // Hardcoded, exactly as `tasks_enabled` is: a static build never
                // emits `data-mbr-line`, so the page must not claim it did.
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_affixes: Some((&self.config.title_prefix, &self.config.title_suffix)),
                // No live repo to scope review storage against in a static build.
                root_dir: None,
                calendar: &self.calendar_chrome,
            },
        );

        // Tag source index pages have synthetic breadcrumbs (Home only)
        let breadcrumbs_json = vec![serde_json::json!({
            "name": "Home",
            "url": make_relative_url("/", depth)
        })];
        context.insert(
            "breadcrumbs".to_string(),
            serde_json::Value::Array(breadcrumbs_json),
        );
        context.insert(
            "current_dir_name".to_string(),
            serde_json::Value::String(plural_label),
        );

        let safe_source = mbr_core::wikilink::sanitize_path_component(source);
        if safe_source.is_empty() {
            tracing::warn!("Skipping tag source index with empty sanitized source={source:?}");
            return None;
        }

        let relative = Path::new(&safe_source).join("index.html");
        let output_path = self.safe_output_path(&relative)?;

        Some((context, output_path))
    }

    /// True when *anything* already occupies `path` — including a symlink whose
    /// target does not resolve.
    ///
    /// `Path::exists` follows symlinks, so it reports `false` for a dangling one
    /// and the caller then tries to create it again and fails with
    /// `AlreadyExists`. For "has this output path already been placed?" the
    /// question is about the directory entry, not about what it points at.
    fn path_entry_exists(path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }

    /// Places static assets (images, PDFs, videos) into the build output.
    fn place_assets(&self) -> Result<usize, BuildError> {
        // A note's page template is page structure, never published.
        let templates = self.repo.page_template_files();
        let other_files: Vec<_> = self
            .repo
            .other_files
            .pin()
            .iter()
            .filter(|(key, _)| !templates.contains(*key))
            .map(|(_, info)| info.clone())
            .collect();

        let count = other_files.len();
        let placement = AssetPlacement::for_current_platform();

        for file_info in other_files {
            let url_path = file_info.url_path.trim_start_matches('/');
            let Some(output_path) = self.safe_output_path(url_path) else {
                continue;
            };

            // Create parent directories
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }

            // Skip if already present (an earlier asset wins)
            if !Self::path_entry_exists(&output_path) {
                self.place_asset(&file_info.raw_path, &output_path, placement)?;
            }
        }

        Ok(count)
    }

    /// Materializes a single asset in the build output.
    ///
    /// `source` is the absolute path of the original file, `output_path` is
    /// where it should appear in the generated site. Callers are responsible
    /// for creating the parent directory and for skipping existing files.
    fn place_asset(
        &self,
        source: &Path,
        output_path: &Path,
        placement: AssetPlacement,
    ) -> Result<(), BuildError> {
        match placement {
            AssetPlacement::Symlink => {
                // Relative (not absolute) so the output tree stays relocatable.
                let target = self.calculate_relative_symlink(output_path, source)?;
                create_file_symlink(&target, output_path).map_err(|e| BuildError::SymlinkFailed {
                    target,
                    link: output_path.to_path_buf(),
                    source: e,
                })
            }
            AssetPlacement::Copy => {
                fs::copy(source, output_path)
                    .map(|_| ())
                    .map_err(|e| BuildError::CopyFailed {
                        from: source.to_path_buf(),
                        to: output_path.to_path_buf(),
                        source: e,
                    })
            }
        }
    }

    /// Calculates a relative path for symlinking.
    fn calculate_relative_symlink(&self, from: &Path, to: &Path) -> Result<PathBuf, BuildError> {
        // Get the directory containing the symlink
        let from_dir = from.parent().unwrap_or(from);

        // Both sides must be expressed in the same *physical* space, because
        // that is where the kernel resolves the link from: a relative target is
        // walked from the real directory the link lives in, not from the
        // lexical path used to create it. Mixing the two produces a link that
        // is arithmetically correct and still dangling — on macOS `/tmp` is a
        // symlink to `/private/tmp`, so an output dir given as `/tmp/site` with
        // a canonical source under `/private/tmp` shares no common prefix and
        // the emitted `../../..` climbs one level too few.
        //
        // The parent directory always exists by the time `place_asset` runs
        // (callers create it), and the source is a real file, so both
        // canonicalize; the fallback only matters for unit tests on synthetic
        // paths.
        //
        // Canonicalize both sides or neither: the component arithmetic below is
        // only meaningful when the two paths live in the same space. Falling
        // back per-side lets one succeed while the other fails and silently
        // mixes spaces — on Windows `Path::new("/").canonicalize()` succeeds
        // (it resolves to the current drive root, `\\?\C:\`) while a synthetic
        // `/a/b/target` does not exist and fails, leaving `[Prefix, RootDir]`
        // against `[RootDir, a, b, target]`. That shares no common prefix, so
        // the loop below pushes the target's `RootDir` component and
        // `PathBuf::push` resets the buffer to absolute, yielding `\a\b\target`
        // instead of the relative `a/b/target`.
        let canonical = match (from_dir.canonicalize(), to.canonicalize()) {
            (Ok(from_canonical), Ok(to_canonical)) => Some((from_canonical, to_canonical)),
            _ => None,
        };
        let (from_dir, to) = match canonical.as_ref() {
            Some((from_canonical, to_canonical)) => {
                (from_canonical.as_path(), to_canonical.as_path())
            }
            None => (from_dir, to),
        };

        // Calculate how many levels up we need to go
        let from_components: Vec<_> = from_dir.components().collect();
        let to_components: Vec<_> = to.components().collect();

        // Find common prefix length
        let common_len = from_components
            .iter()
            .zip(to_components.iter())
            .take_while(|(a, b)| a == b)
            .count();

        // Build the relative path
        let mut relative = PathBuf::new();

        // Add "../" for each level we need to go up
        for _ in common_len..from_components.len() {
            relative.push("..");
        }

        // Add the remaining path components from target
        for component in to_components.iter().skip(common_len) {
            relative.push(component.as_os_str());
        }

        Ok(relative)
    }

    /// Handles static folder overlay.
    ///
    /// Places every file of the static folder that `place_assets` did not
    /// (markdown, ignored names), walking it **through its vault** — so
    /// exactly what the server serves: links are followed only inside the
    /// vault or into an accepted read-only symlink mount, never anywhere else,
    /// and hidden files and directories are never published (`.well-known`
    /// excepted; see [`mbr_core::vault::is_hidden_segment`]). This used to be
    /// a raw `WalkDir` with links followed, which published `static/.env` and
    /// anything behind a link to anywhere.
    fn handle_static_folder(&self) -> Result<(), BuildError> {
        use mbr_core::vault::is_hidden_segment;

        let Some((vault, static_dir)) = self.repo.static_folder_vault() else {
            return Ok(());
        };
        let Ok(static_dir) = vault.canonicalize(&static_dir) else {
            return Ok(());
        };
        if !vault.is_dir(&static_dir) {
            return Ok(());
        }

        let placement = AssetPlacement::for_current_platform();
        let depth = static_dir.segments().count();
        let templates = self.repo.page_template_files();

        let files = mbr_core::vault::walk_files_under(vault.as_ref(), &static_dir, |dir| {
            !is_hidden_segment(dir.name())
        });
        for entry in files {
            // A folder that canonicalized elsewhere in the vault (a link out of
            // the static folder, or a second link to a mount's target) is not
            // part of the static folder's URL space.
            if !entry.path.starts_with(&static_dir)
                || is_hidden_segment(entry.name())
                || templates.contains(&vault.key(&entry.path))
            {
                continue;
            }
            let relative: PathBuf = entry.path.segments().skip(depth).collect();
            let Some(source) = vault.local_path(&entry.path) else {
                continue;
            };
            let output_path = self.output_dir.join(&relative);

            // Only place if path doesn't already exist (asset wins over static).
            //
            // This pass and `place_assets` overlap: static-folder files are
            // indexed in `other_files`, so `place_assets` has already placed
            // most of them and this walk finds the same paths again.
            if !Self::path_entry_exists(&output_path) {
                if let Some(parent) = output_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                        path: parent.to_path_buf(),
                        source: e,
                    })?;
                }

                self.place_asset(&source, &output_path, placement)?;
            }
        }

        Ok(())
    }

    /// Handles .mbr folder: copy user files, write defaults, generate site.json.
    fn handle_mbr_folder(&self) -> Result<(), BuildError> {
        let mbr_output = self.output_dir.join(".mbr");

        // Step 1: Create .mbr directory
        fs::create_dir_all(&mbr_output).map_err(|e| BuildError::CreateDirFailed {
            path: mbr_output.clone(),
            source: e,
        })?;

        // Write .nojekyll so GitHub Pages serves dotfolders (like .mbr/)
        let nojekyll_path = self.output_dir.join(".nojekyll");
        fs::write(&nojekyll_path, "").map_err(|e| BuildError::WriteFailed {
            path: nojekyll_path,
            source: e,
        })?;

        // Step 2: Copy repo's .mbr folder if it exists
        let mbr_source = self.config.root_dir.join(".mbr");
        if mbr_source.exists() && mbr_source.is_dir() {
            self.copy_dir_recursive(&mbr_source, &mbr_output)?;
        }

        // Step 3: Write DEFAULT_FILES using route names (skip if file exists)
        for (route, content, _mime_type) in mbr_core::assets::DEFAULT_FILES.iter() {
            // Skip empty files (like /user.css)
            if content.is_empty() {
                continue;
            }

            // Skip pico.min.css - we'll write the themed version separately
            if *route == "/pico.min.css" {
                continue;
            }

            // Skip the task-browser chunk. Tasks are held out of static builds
            // entirely (TASKS_SPEC.md "Applicability"): the index is built by
            // reading live files and `POST /.mbr/tasks` only exists in
            // server/GUI mode, so `<mbr-tasks>` never renders here and the
            // chunk would be an unreachable payload in every generated site.
            if *route == mbr_core::assets::TASKS_CHUNK_ROUTE {
                continue;
            }

            // Skip the review-notes chunk, for the same reason. A note anchors
            // to a `data-mbr-line` attribute, and a static build renders with
            // `ReviewLines::Omit` — so there is nothing here to anchor to,
            // `<mbr-review>` never renders, and the chunk is unreachable.
            if *route == mbr_core::assets::REVIEW_CHUNK_ROUTE {
                continue;
            }

            // Skip the search-extras chunk: it serves the scope select and
            // folder scope, which render only in server/GUI mode. Static
            // search is Pagefind, with no facets or folders to pick.
            if *route == mbr_core::assets::SEARCH_EXTRAS_CHUNK_ROUTE {
                continue;
            }

            // Skip `<mbr-markdown-field>`: no mbr page loads it. It is for a
            // host app serving mbr's router, and a static site has neither a
            // host to embed it nor anywhere to save what it edits.
            if *route == mbr_core::assets::MARKDOWN_FIELD_ROUTE {
                continue;
            }

            // Strip leading / from route to get filename
            let filename = route.trim_start_matches('/');
            let output_path = mbr_output.join(filename);

            // Only write if file doesn't already exist (repo's .mbr/ wins)
            if !output_path.exists() {
                // Create parent directories for nested paths (e.g., components/mbr-components.js)
                if let Some(parent) = output_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                        path: parent.to_path_buf(),
                        source: e,
                    })?;
                }

                fs::write(&output_path, content).map_err(|e| BuildError::WriteFailed {
                    path: output_path,
                    source: e,
                })?;
            }
        }

        // Step 3c: Write embedded KaTeX assets (CSS, JS, WOFF2 fonts). Server
        // mode serves these from KATEX_FILES via serve_default_file(); the
        // static build must mirror that, or the <mbr-katex> component's fetch
        // of `.mbr/katex.min.css` 404s and math never renders. Font routes
        // like "/fonts/KaTeX_*.woff2" nest under `.mbr/fonts/`.
        for (route, content, _mime_type) in embedded_katex::KATEX_FILES.iter() {
            let filename = route.trim_start_matches('/');
            let output_path = mbr_output.join(filename);
            if output_path.exists() {
                continue;
            }
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
            fs::write(&output_path, content).map_err(|e| BuildError::WriteFailed {
                path: output_path,
                source: e,
            })?;
        }

        // Step 3b: Write themed pico.min.css (only if not already present from repo's .mbr/)
        let pico_output_path = mbr_output.join("pico.min.css");
        if !pico_output_path.exists() {
            let pico_content = match embedded_pico::get_pico_css(&self.config.theme) {
                Some(content) => content,
                None => {
                    eprintln!(
                        "Warning: Invalid theme '{}'. Using default. Valid themes: {}",
                        self.config.theme,
                        embedded_pico::valid_themes_display()
                    );
                    embedded_pico::get_pico_css("default").ok_or(BuildError::MissingDefaultTheme)?
                }
            };
            fs::write(&pico_output_path, pico_content).map_err(|e| BuildError::WriteFailed {
                path: pico_output_path,
                source: e,
            })?;
        }

        // Step 4: Generate site.json with sort config and tags
        let mut response = serde_json::to_value(&self.repo).map_err(|e| {
            BuildError::RepoScan(mbr_core::errors::RepoError::JsonSerializeFailed(e))
        })?;

        // Add sort config and tags to the response
        if let Some(obj) = response.as_object_mut() {
            // Media data ships separately in media.json (step 4b), exactly as
            // server mode does (`src/server.rs` `get_site_info`). Leaving it
            // here duplicated the entire media catalog — on asset-heavy repos
            // it is the overwhelming majority of site.json, refetched and
            // reparsed on every page view, and no consumer reads it.
            obj.remove("other_files");

            obj.insert(
                "sort".to_string(),
                serde_json::to_value(&self.config.sort).unwrap_or(serde_json::Value::Array(vec![])),
            );

            // Add tag sources with their tags. `BTreeMap`, not `HashMap`: tera's
            // `preserve_order` feature makes serde_json object key order equal
            // insertion order, so a randomly seeded `HashMap` would reshuffle
            // site.json on every rebuild of an unchanged repo.
            let mut tags_data: BTreeMap<String, serde_json::Value> = BTreeMap::new();
            for tag_source in &self.config.tag_sources {
                let source = tag_source.url_source();
                if self.repo.tag_index.has_source(&source) {
                    let tags = self.repo.tag_index.get_all_tags(&source);
                    let tags_json: Vec<serde_json::Value> = tags
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "normalized": t.normalized,
                                "display": t.display,
                                "count": t.count,
                                "url": format!("/{}/{}/", source, t.normalized)
                            })
                        })
                        .collect();
                    tags_data.insert(
                        source,
                        serde_json::json!({
                            "label": tag_source.singular_label(),
                            "label_plural": tag_source.plural_label(),
                            "tags": tags_json
                        }),
                    );
                }
            }
            if !tags_data.is_empty() {
                obj.insert(
                    "tag_sources".to_string(),
                    serde_json::to_value(tags_data)
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new())),
                );
            }
        }

        // Add relationship_types + per-note resolved relationships (if enabled).
        if self.config.relationship_tracking {
            self.repo
                .relationship_index
                .inject_into_site_json(&mut response);
        }
        // Per-note resolved frontmatter links, as the server publishes them.
        self.repo
            .inject_frontmatter_links_into_site_json(&mut response);

        let site_json = serde_json::to_string(&response).map_err(|e| {
            BuildError::RepoScan(mbr_core::errors::RepoError::JsonSerializeFailed(e))
        })?;
        let site_json_path = mbr_output.join("site.json");
        fs::write(&site_json_path, site_json).map_err(|e| BuildError::WriteFailed {
            path: site_json_path,
            source: e,
        })?;

        // Step 4b: Generate media.json with only other_files
        let media_data = serde_json::json!({
            "other_files": self.repo.published_other_files(),
        });
        let media_json = serde_json::to_string(&media_data).map_err(|e| {
            BuildError::RepoScan(mbr_core::errors::RepoError::JsonSerializeFailed(e))
        })?;
        let media_json_path = mbr_output.join("media.json");
        fs::write(&media_json_path, media_json).map_err(|e| BuildError::WriteFailed {
            path: media_json_path,
            source: e,
        })?;

        Ok(())
    }

    /// Generates a 404.html error page at the root of the output directory.
    /// This is used by GitHub Pages and other hosts for custom 404 pages.
    fn generate_404_page(&self) -> Result<(), BuildError> {
        use std::collections::HashMap;

        let output_path = self.output_dir.join("404.html");

        // Build context for error template
        let mut context: HashMap<String, serde_json::Value> = HashMap::new();
        page_context::insert_error_keys(
            &mut context,
            404,
            "Not Found",
            Some("The requested page could not be found."),
        );

        // A host serves 404.html at whatever URL was missing (`/a/b/c/`), not
        // at the root it is written to, so a depth-relative `.mbr/` would name
        // `/a/b/c/.mbr/` and the page would load no CSS, no components and no
        // site.json. Its links are anchored at the deployment's root instead.
        // Error pages omit title affixes.
        let base_url = mbr_core::config::normalize_base_url(&self.config.base_url)
            .map_err(|e| BuildError::Config(Box::new(e)))?;
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                mode: ModeFlags::StaticRooted {
                    base_url: base_url.clone(),
                },
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                // The task browser needs a live server; a published site has none.
                tasks_enabled: false,
                // Hardcoded, exactly as `tasks_enabled` is: a static build never
                // emits `data-mbr-line`, so the page must not claim it did.
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_affixes: None,
                // No live repo to scope review storage against in a static build.
                root_dir: None,
                calendar: &self.calendar_chrome,
            },
        );

        // Empty breadcrumbs for error page
        context.insert(
            "breadcrumbs".to_string(),
            serde_json::Value::Array(vec![serde_json::json!({
                "name": "Home",
                "url": base_url
            })]),
        );

        let html = self.templates.render_error(context)?;

        fs::write(&output_path, html).map_err(|e| BuildError::WriteFailed {
            path: output_path,
            source: e,
        })?;

        Ok(())
    }

    /// Generates media viewer pages for videos, PDFs, and audio.
    ///
    /// Creates:
    /// - `.mbr/videos/index.html`
    /// - `.mbr/pdfs/index.html`
    /// - `.mbr/audio/index.html`
    ///
    /// These pages use client-side JavaScript to load the media based on
    /// a `?path=` query parameter. In static builds, the media viewer
    /// works entirely client-side.
    fn generate_media_viewer_pages(&self) -> Result<(), BuildError> {
        use std::collections::HashMap;

        let media_types = [
            MediaViewerType::Video,
            MediaViewerType::Pdf,
            MediaViewerType::Audio,
            MediaViewerType::Image,
        ];

        for media_type in media_types {
            // Determine output path based on media type
            let output_path = match media_type {
                MediaViewerType::Video => self.output_dir.join(".mbr/videos/index.html"),
                MediaViewerType::Pdf => self.output_dir.join(".mbr/pdfs/index.html"),
                MediaViewerType::Audio => self.output_dir.join(".mbr/audio/index.html"),
                MediaViewerType::Image => self.output_dir.join(".mbr/images/index.html"),
            };

            // Create parent directories
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }

            // Build context for media viewer template
            // The page is at depth 2 from root (e.g., .mbr/videos/index.html)
            let depth = 2;
            let mut context: HashMap<String, serde_json::Value> = HashMap::new();

            // Media type specific context
            context.insert(
                "media_type".to_string(),
                serde_json::Value::String(media_type.as_str().to_string()),
            );
            context.insert(
                "title".to_string(),
                serde_json::Value::String(format!("{} Viewer", media_type.label())),
            );

            // Static mode settings, sidebar configuration, and title affixes
            page_context::insert_page_chrome(
                &mut context,
                &PageChrome {
                    mode: ModeFlags::Static { depth },
                    sidebar_style: &self.config.sidebar_style,
                    sidebar_max_items: self.config.sidebar_max_items,
                    graph_depth: self.config.graph_depth,
                    // The task browser needs a live server; a published site has none.
                    tasks_enabled: false,
                    // Hardcoded, exactly as `tasks_enabled` is: a static build never
                    // emits `data-mbr-line`, so the page must not claim it did.
                    review_enabled: false,
                    tasks_default_include: self.config.tasks_default_include,
                    title_affixes: Some((&self.config.title_prefix, &self.config.title_suffix)),
                    // No live repo to scope review storage against in a static build.
                    root_dir: None,
                    calendar: &self.calendar_chrome,
                },
            );

            // Breadcrumbs: Home link only (relative from depth 2)
            context.insert(
                "breadcrumbs".to_string(),
                serde_json::Value::Array(vec![serde_json::json!({
                    "name": "Home",
                    "url": "../../"
                })]),
            );

            // Parent path for back navigation (go to root)
            context.insert(
                "parent_path".to_string(),
                serde_json::Value::String("../../".to_string()),
            );

            let html = self.templates.render_media_viewer(context)?;

            fs::write(&output_path, html).map_err(|e| BuildError::WriteFailed {
                path: output_path,
                source: e,
            })?;
        }

        Ok(())
    }

    /// Writes `.mbr/outside/index.html`, where a link out of the repository
    /// leads (`mbr_core::outside_link`). Like the media viewers it is filled
    /// in client-side from `?path=`, so it is the server's page unchanged.
    fn generate_outside_link_page(&self) -> Result<(), BuildError> {
        let output_path = self
            .output_dir
            .join(mbr_core::outside_link::OUTSIDE_VIEWER_ROUTE.trim_matches('/'))
            .join("index.html");
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        let mut context: std::collections::HashMap<String, serde_json::Value> =
            std::collections::HashMap::new();
        page_context::insert_page_chrome(
            &mut context,
            &PageChrome {
                // `.mbr/outside/index.html` is two levels below the root.
                mode: ModeFlags::Static { depth: 2 },
                sidebar_style: &self.config.sidebar_style,
                sidebar_max_items: self.config.sidebar_max_items,
                graph_depth: self.config.graph_depth,
                tasks_enabled: false,
                review_enabled: false,
                tasks_default_include: self.config.tasks_default_include,
                title_affixes: Some((&self.config.title_prefix, &self.config.title_suffix)),
                root_dir: None,
                calendar: &self.calendar_chrome,
            },
        );
        let html = self.templates.render_outside_link(context)?;
        fs::write(&output_path, html).map_err(|e| BuildError::WriteFailed {
            path: output_path,
            source: e,
        })
    }

    /// Runs Pagefind to generate the search index using the native Rust library.
    ///
    /// Returns true if Pagefind ran successfully, false otherwise.
    async fn run_pagefind(&self) -> bool {
        use pagefind::api::PagefindIndex;
        use pagefind::options::PagefindServiceConfig;

        // Create Pagefind index with default options
        let options = PagefindServiceConfig::builder()
            .force_language("en".to_string())
            .build();

        let mut index = match PagefindIndex::new(Some(options)) {
            Ok(idx) => idx,
            Err(e) => {
                tracing::warn!("Failed to create Pagefind index: {}", e);
                return false;
            }
        };

        // Use add_directory for parallel indexing via rayon (in pagefind's fossick_many)
        // The glob **/*.html naturally excludes .mbr/ since it has no HTML files
        let path = self.output_dir.to_string_lossy().to_string();
        let files_indexed = match index
            .add_directory(path, Some("**/*.html".to_string()))
            .await
        {
            Ok(count) => count,
            Err(e) => {
                tracing::warn!("Failed to index directory: {}", e);
                return false;
            }
        };

        if files_indexed == 0 {
            tracing::warn!("No HTML files found to index");
            return false;
        }

        // Get the generated index files
        let files = match index.get_files().await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("Failed to get Pagefind files: {}", e);
                return false;
            }
        };

        // Write files to .mbr/pagefind/
        let pagefind_dir = self.output_dir.join(".mbr").join("pagefind");
        if let Err(e) = fs::create_dir_all(&pagefind_dir) {
            tracing::warn!("Failed to create pagefind directory: {}", e);
            return false;
        }

        for file in files {
            let file_path = pagefind_dir.join(&file.filename);

            // Create parent directories if needed
            if let Some(parent) = file_path.parent()
                && let Err(e) = fs::create_dir_all(parent)
            {
                tracing::debug!("Failed to create dir {}: {}", parent.display(), e);
                continue;
            }

            if let Err(e) = fs::write(&file_path, &file.contents) {
                tracing::debug!("Failed to write {}: {}", file_path.display(), e);
                continue;
            }
        }

        tracing::info!(
            "Pagefind search index generated: {} pages indexed",
            files_indexed
        );
        true
    }

    /// Validates internal links in all generated HTML files.
    ///
    /// Scans all HTML files for `<a href="...">` links, filters to internal
    /// links with [`mbr_core::url_path::is_external_url`] (the same predicate the
    /// renderer and the link tracker use, so a href can never be rewritten by
    /// one and reported broken by another), and checks that each one resolves
    /// to an existing file or directory in the output.
    ///
    /// Returns a list of broken links found.
    fn validate_links(&self) -> Vec<BrokenLink> {
        use rayon::prelude::*;

        // Create selector for anchor tags
        let selector = match Selector::parse("a[href]") {
            Ok(s) => s,
            Err(_) => return Vec::new(), // Should never fail with this simple selector
        };

        // Single WalkDir pass: build a HashSet of all files (for O(1) link lookups)
        // and collect HTML file paths (for parallel processing).
        let mut valid_files: HashSet<PathBuf> = HashSet::new();
        let mut html_files: Vec<PathBuf> = Vec::new();
        let mbr_prefix = self.output_dir.join(".mbr");

        for entry in WalkDir::new(&self.output_dir)
            .follow_links(true)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            let path = entry.into_path();
            valid_files.insert(path.clone());
            if path.extension().is_some_and(|ext| ext == "html") && !path.starts_with(&mbr_prefix) {
                html_files.push(path);
            }
        }

        // The URL path the output folder is deployed at, which root-relative
        // hrefs are judged against (`404.html` anchors its links there). An
        // invalid value has already failed the build in `generate_404_page`.
        let base_url = mbr_core::config::normalize_base_url(&self.config.base_url)
            .unwrap_or_else(|_| "/".to_string());

        // The folders rendered from notes: the only targets a missing trailing
        // slash is reported for (see `BrokenLinkReason::MissingTrailingSlash`).
        let markdown_page_dirs: HashSet<PathBuf> = self
            .repo
            .markdown_files
            .pin()
            .values()
            .map(|info| self.output_dir.join(info.url_path.trim_matches('/')))
            .collect();

        // Process files in parallel: read, parse HTML, extract + validate links
        html_files
            .par_iter()
            .flat_map(|path| {
                let html_content = match fs::read_to_string(path) {
                    Ok(content) => content,
                    Err(_) => return Vec::new(),
                };

                let source_page = path
                    .strip_prefix(&self.output_dir)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();

                let document = Html::parse_document(&html_content);
                let mut broken = Vec::new();

                for element in document.select(&selector) {
                    if let Some(href) = element.value().attr("href") {
                        // Anchor-only links address the current page, so there
                        // is no target file to look for. Everything else that
                        // leaves the site is answered by the one shared
                        // predicate: the hand-rolled scheme list this replaced
                        // omitted `ftp://`, `magnet:`, `sms:`, `callto:` and
                        // `blob:`, so those valid hrefs were joined onto the
                        // source directory and reported as broken internal
                        // links (fatal under `--fail-on-broken-links`).
                        //
                        // mbr's own `?path=`-driven viewer routes are skipped
                        // too: they are addressed by query, not by a file, so
                        // the slashless spelling (`/.mbr/videos?path=…`) was
                        // reported as a missing trailing slash while the
                        // server's `errors.json` checker accepted it. See
                        // `is_mbr_query_route`.
                        if href.starts_with('#')
                            || mbr_core::url_path::is_external_url(href)
                            || mbr_core::url_path::is_mbr_query_route(href)
                        {
                            continue;
                        }

                        // The href minus fragment/query: `resolve_link`
                        // strips those internally, and the trailing slash that
                        // survives is what tells a canonical page URL from one
                        // whose relative links will all break.
                        let href_path = href
                            .split(['#', '?'])
                            .next()
                            .unwrap_or_default()
                            .to_string();

                        // A root-relative href outside the deployment leaves
                        // the site as surely as a `..` past its root does: it
                        // 404s once deployed, whatever the output holds there.
                        if href_path.starts_with('/')
                            && strip_base_url(&href_path, &base_url).is_none()
                        {
                            broken.push(BrokenLink {
                                source_page: source_page.clone(),
                                link_url: href.to_string(),
                                reason: BrokenLinkReason::EscapesSiteRoot,
                            });
                            continue;
                        }

                        if let Some(resolved) = self.resolve_link(path, href, &base_url)
                            && let Some(reason) = classify_link_target(
                                &resolved,
                                &href_path,
                                &self.output_dir,
                                &valid_files,
                                &markdown_page_dirs,
                            )
                        {
                            broken.push(BrokenLink {
                                source_page: source_page.clone(),
                                link_url: href.to_string(),
                                reason,
                            });
                        }
                    }
                }

                broken
            })
            .collect()
    }

    /// Resolves a link URL relative to the source file's directory.
    ///
    /// A root-relative href is resolved against `base_url`, the normalized URL
    /// path the output directory is deployed at (see [`strip_base_url`]).
    ///
    /// Returns the absolute path within the output directory, or None if the link
    /// cannot be resolved (including a root-relative href outside `base_url`).
    fn resolve_link(&self, source_file: &Path, href: &str, base_url: &str) -> Option<PathBuf> {
        // Strip anchor from href (e.g., "/page/#section" -> "/page/")
        let href = href.split('#').next().unwrap_or(href);
        // Strip query string (e.g., "/page/?foo=bar" -> "/page/")
        let href = href.split('?').next().unwrap_or(href);

        if href.is_empty() {
            return None;
        }

        // Absolute path within site: matched against `base_url` before decoding,
        // since the base is written into hrefs verbatim.
        if href.starts_with('/') {
            let path = strip_base_url(href, base_url)?;
            let path = percent_decode_str(path).decode_utf8_lossy();
            return Some(self.output_dir.join(path.trim_start_matches('/')));
        }

        // URL-decode the href to handle percent-encoded characters (e.g., %20 -> space)
        // HTML links are percent-encoded by escape_href, but filesystem paths have literal characters
        let href = percent_decode_str(href).decode_utf8_lossy();

        // Relative path - resolve from source file's parent directory
        let source_dir = source_file.parent()?;
        let resolved = source_dir.join(href.as_ref());
        // Normalize the path manually (handle ../ without requiring existence)
        Some(normalize_path(&resolved))
    }

    /// Recursively copies the repository's `.mbr/` folder into the output.
    ///
    /// `config.toml` is deliberately left behind. It is the repository's own
    /// configuration and carries `edit_token_hash` (an Argon2id hash of the
    /// editing credential), which `docs/reference/configuration.md` promises is
    /// never sent to the frontend. The build writes `.nojekyll` specifically so
    /// hosts like GitHub Pages serve `.mbr/` verbatim, so anything copied here
    /// is published to every visitor of the generated site.
    fn copy_dir_recursive(&self, from: &Path, to: &Path) -> Result<(), BuildError> {
        for entry in WalkDir::new(from)
            .follow_links(true)
            .min_depth(1)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let relative = entry
                .path()
                .strip_prefix(from)
                .map_err(|_| BuildError::CopyFailed {
                    from: entry.path().to_path_buf(),
                    to: to.to_path_buf(),
                    source: std::io::Error::other("strip prefix failed"),
                })?;

            // The one file the build must never publish. Matched on the exact
            // relative path, since that is the only `config.toml` the config
            // loader reads (`root_dir/.mbr/config.toml`).
            // The one file the build must never publish. Matched on the exact
            // relative path, since that is the only `config.toml` the config
            // loader reads (`root_dir/.mbr/config.toml`).
            if relative == Path::new(MBR_PRIVATE_CONFIG_FILE) {
                continue;
            }

            let dest = to.join(relative);

            if entry.file_type().is_dir() {
                fs::create_dir_all(&dest).map_err(|e| BuildError::CreateDirFailed {
                    path: dest.clone(),
                    source: e,
                })?;
            } else if entry.file_type().is_file() {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| BuildError::CreateDirFailed {
                        path: parent.to_path_buf(),
                        source: e,
                    })?;
                }
                fs::copy(entry.path(), &dest).map_err(|e| BuildError::CopyFailed {
                    from: entry.path().to_path_buf(),
                    to: dest.clone(),
                    source: e,
                })?;
            }
        }

        Ok(())
    }

    // ============================================================================
    // Tag page link helpers
    // ============================================================================

    /// Returns outbound links if url_path is a tag page, None otherwise.
    fn try_build_tag_outbound(&self, url_path: &str) -> Option<Vec<OutboundLink>> {
        let path = url_path.trim_matches('/');
        if path.is_empty() {
            return None;
        }

        let segments: Vec<&str> = path.split('/').collect();
        let tag_sources: Vec<String> = self
            .config
            .tag_sources
            .iter()
            .map(|ts| ts.url_source())
            .collect();

        match segments.len() {
            1 => {
                // Tag source index (e.g., "tags")
                let source = segments[0].to_lowercase();
                if tag_sources.contains(&source) {
                    Some(self.build_tag_index_outbound(&source))
                } else {
                    None
                }
            }
            2 => {
                // Tag page (e.g., "tags/rust")
                let source = segments[0].to_lowercase();
                let value = segments[1];
                if tag_sources.contains(&source) {
                    Some(self.build_tag_page_outbound(&source, value))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Builds outbound links for a tag page (e.g., /tags/rust/).
    fn build_tag_page_outbound(&self, source: &str, value: &str) -> Vec<OutboundLink> {
        let mut outbound = Vec::new();

        for page in self.repo.tag_index.get_pages(source, value) {
            outbound.push(OutboundLink {
                to: page.url_path,
                text: page.title,
                anchor: None,
                internal: true,
                origin: None,
            });
        }

        // Link back to tag source index
        let label = self
            .config
            .tag_sources
            .iter()
            .find(|ts| ts.url_source() == source)
            .map(|ts| ts.plural_label())
            .unwrap_or_else(|| source.to_string());

        outbound.push(OutboundLink {
            to: format!("/{}/", source),
            text: label,
            anchor: None,
            internal: true,
            origin: None,
        });

        outbound
    }

    /// Builds outbound links for a tag source index page (e.g., /tags/).
    fn build_tag_index_outbound(&self, source: &str) -> Vec<OutboundLink> {
        self.repo
            .tag_index
            .get_all_tags(source)
            .into_iter()
            .map(|tag| OutboundLink {
                to: format!("/{}/{}/", source, tag.normalized),
                text: tag.display,
                anchor: None,
                internal: true,
                origin: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== FirstError Tests ====================

    #[test]
    fn test_first_error_starts_unset() {
        let error: FirstError<String> = FirstError::new();
        assert!(!error.is_set());
        assert!(error.into_result().is_ok());
    }

    #[test]
    fn test_first_error_records_only_first() {
        let error: FirstError<String> = FirstError::new();
        error.record("first".to_string());
        assert!(error.is_set());
        error.record("second".to_string());
        assert_eq!(error.into_result().unwrap_err(), "first");
    }

    #[test]
    fn test_first_error_records_across_threads() {
        let error: FirstError<usize> = FirstError::new();
        std::thread::scope(|s| {
            for i in 0..8 {
                let error = &error;
                s.spawn(move || error.record(i));
            }
        });
        // Exactly one of the recorded values must win and be reported.
        let value = error.into_result().unwrap_err();
        assert!(value < 8);
    }

    fn mk_info(url: &str) -> MarkdownInfo {
        MarkdownInfo {
            raw_path: PathBuf::from(url.trim_matches('/')),
            url_path: url.to_string(),
            frontmatter: None,
            created: 0,
            modified: 0,
            calendar: None,
            relationships: Vec::new(),
            frontmatter_links: Vec::new(),
        }
    }

    /// Finding #18: the pre-built directory children index must produce the same
    /// direct-child files and immediate subdirectories, for every directory, as
    /// the previous per-directory full scan over all markdown files.
    #[test]
    fn test_build_dir_children_index_matches_full_scan() {
        let infos = vec![
            mk_info("/readme/"),
            mk_info("/docs/guide/"),
            mk_info("/docs/intro/"),
            mk_info("/docs/api/reference/"),
            mk_info("/blog/2024/post/"),
        ];

        let index = build_dir_children_index(infos.iter());

        // Every directory that appears in the index (plus root) must match the
        // old scan for both its direct child files and immediate subdirs.
        for dir in index.keys() {
            let is_root = dir.as_os_str().is_empty();
            let dir_prefix = if is_root {
                "/".to_string()
            } else {
                format!("/{}/", mbr_core::url_path::path_to_url(dir))
            };

            // Reference (old) full-scan logic.
            let mut expected_files: Vec<serde_json::Value> = Vec::new();
            let mut expected_subdirs: HashSet<String> = HashSet::new();
            for info in &infos {
                let url_path = &info.url_path;
                if url_path.starts_with(&dir_prefix) {
                    let remainder = url_path.strip_prefix(&dir_prefix).unwrap_or(url_path);
                    if !remainder.trim_end_matches('/').contains('/') {
                        expected_files.push(markdown_file_to_json(info));
                    } else if let Some(subdir) = remainder.split('/').next()
                        && !subdir.is_empty()
                    {
                        expected_subdirs.insert(subdir.to_string());
                    }
                }
            }

            let (got_files, got_subdirs) = index.get(dir).unwrap();
            // Files are order-independent here (each page sorts its own slice).
            let got_urls: HashSet<String> = got_files
                .iter()
                .map(|f| f["url_path"].as_str().unwrap().to_string())
                .collect();
            let expected_urls: HashSet<String> = expected_files
                .iter()
                .map(|f| f["url_path"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(got_urls, expected_urls, "files mismatch for dir {:?}", dir);
            assert_eq!(
                got_subdirs, &expected_subdirs,
                "subdirs mismatch for dir {:?}",
                dir
            );
        }

        // Spot-check specific directories.
        assert_eq!(index[&PathBuf::from("docs")].0.len(), 2); // guide, intro
        assert!(index[&PathBuf::from("docs")].1.contains("api"));
        assert!(index[&PathBuf::new()].1.contains("docs"));
        assert!(index[&PathBuf::new()].1.contains("blog"));
        assert_eq!(index[&PathBuf::new()].0.len(), 1); // readme
    }

    #[test]
    fn test_build_stats_default() {
        let stats = BuildStats::default();
        assert_eq!(stats.markdown_pages, 0);
        assert_eq!(stats.section_pages, 0);
        assert_eq!(stats.tag_pages, 0);
        assert_eq!(stats.assets_linked, 0);
        assert_eq!(stats.pagefind_indexed, None);
        assert_eq!(stats.broken_links, 0);
    }

    #[test]
    fn test_broken_link_struct() {
        let link = BrokenLink {
            source_page: "docs/index.html".to_string(),
            link_url: "../missing/".to_string(),
            reason: BrokenLinkReason::Missing,
        };
        assert_eq!(link.source_page, "docs/index.html");
        assert_eq!(link.link_url, "../missing/");
        assert_eq!(link.reason.to_string(), "no such page or file");
        // The two non-404 reasons must read as distinct diagnoses; they are the
        // ones an author cannot infer from the URL alone.
        assert_eq!(
            BrokenLinkReason::EscapesSiteRoot.to_string(),
            "escapes the site root"
        );
        assert!(
            BrokenLinkReason::MissingTrailingSlash
                .to_string()
                .contains("trailing slash")
        );
    }

    #[test]
    fn test_normalize_path_simple() {
        let path = PathBuf::from("/foo/bar/baz");
        assert_eq!(normalize_path(&path), PathBuf::from("/foo/bar/baz"));
    }

    #[test]
    fn test_normalize_path_with_parent() {
        let path = PathBuf::from("/foo/bar/../baz");
        assert_eq!(normalize_path(&path), PathBuf::from("/foo/baz"));
    }

    #[test]
    fn test_normalize_path_with_multiple_parents() {
        let path = PathBuf::from("/foo/bar/qux/../../baz");
        assert_eq!(normalize_path(&path), PathBuf::from("/foo/baz"));
    }

    #[test]
    fn test_normalize_path_with_current_dir() {
        let path = PathBuf::from("/foo/./bar/./baz");
        assert_eq!(normalize_path(&path), PathBuf::from("/foo/bar/baz"));
    }

    #[test]
    fn test_normalize_path_mixed() {
        let path = PathBuf::from("/foo/./bar/../baz/./qux");
        assert_eq!(normalize_path(&path), PathBuf::from("/foo/baz/qux"));
    }

    #[test]
    fn test_url_depth_root() {
        assert_eq!(url_depth("/"), 0);
        assert_eq!(url_depth(""), 0);
    }

    #[test]
    fn test_url_depth_one_level() {
        assert_eq!(url_depth("/docs/"), 1);
        assert_eq!(url_depth("docs/"), 1);
        assert_eq!(url_depth("/docs"), 1);
    }

    #[test]
    fn test_url_depth_multiple_levels() {
        assert_eq!(url_depth("/docs/guide/"), 2);
        assert_eq!(url_depth("/a/b/c/"), 3);
        assert_eq!(url_depth("/a/b/c/d/e/"), 5);
    }

    // ============================================================================
    // Link Validation Tests
    // ============================================================================

    /// Helper to create a minimal Builder for testing link-related methods.
    pub(super) fn test_builder(output_dir: PathBuf, root_dir: PathBuf) -> Builder {
        use mbr_core::config::Config;
        use mbr_core::oembed_cache::OembedCache;
        use mbr_core::repo::Repo;
        use mbr_core::templates::Templates;
        use papaya::HashMap as ConcurrentHashMap;
        use std::sync::Arc;

        let config = Config {
            root_dir: root_dir.clone(),
            ..Default::default()
        };
        let templates =
            Templates::new(&root_dir, None).expect("Failed to create templates for test");
        let repo = Repo::init_from_config(&config);
        let oembed_cache = Arc::new(OembedCache::new(1024));
        let build_link_index = Arc::new(ConcurrentHashMap::new());
        let frontmatter_errors = Arc::new(ConcurrentHashMap::new());

        let directory_url_probe = mbr_core::link_transform::filesystem_directory_url_probe(
            OwnedPathResolverConfig::for_repo(
                &repo,
                &config.static_folder,
                &config.markdown_extensions,
                &config.index_file,
                mbr_core::config::tag_sources_to_url_sources(&config.tag_sources),
            ),
        );

        let outside_links = mbr_core::outside_link::OutsideLinkContext::for_repo(&repo);
        let calendar_chrome = page_context::CalendarChrome::new(&config.calendar);
        let fences = config.fence_rules();
        Builder {
            config,
            templates,
            output_dir,
            repo,
            oembed_cache,
            fences,
            build_link_index,
            frontmatter_errors,
            page_template_errors: Arc::new(ConcurrentHashMap::new()),
            directory_url_probe,
            outside_links,
            calendar_chrome,
        }
    }

    // ---------------------- links.json tests ----------------------

    /// Reads the `links.json` a build wrote for `url_path`.
    fn read_links_json(output_dir: &Path, url_path: &str) -> serde_json::Value {
        let path = output_dir
            .join(url_path.trim_matches('/'))
            .join("links.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("no links.json at {}: {e}", path.display()));
        serde_json::from_str(&raw).expect("links.json is not valid JSON")
    }

    /// An anchor-only link (`[Top](#top)`) arrives with `to: ""` because the
    /// renderer splits the fragment off. Inverting it used to resolve `""`
    /// against the source URL, naming the parent page and inventing a backlink
    /// there that the author never wrote.
    #[tokio::test]
    async fn test_write_link_files_anchor_only_link_creates_no_backlink() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("build");
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        std::fs::create_dir_all(&output).unwrap();

        let builder = test_builder(output.clone(), root);

        // Both pages exist, so a phantom backlink on either would be written.
        builder
            .repo
            .markdown_files
            .pin()
            .insert(PathBuf::from("docs/index.md"), mk_info("/docs/"));
        builder
            .repo
            .markdown_files
            .pin()
            .insert(PathBuf::from("docs/guide.md"), mk_info("/docs/guide/"));

        // /docs/guide/ links to itself via `#top` and genuinely links to /docs/.
        builder.build_link_index.pin().insert(
            "/docs/guide/".to_string(),
            (
                false,
                vec![
                    OutboundLink {
                        to: String::new(),
                        text: "Top".to_string(),
                        anchor: Some("#top".to_string()),
                        internal: true,
                        origin: None,
                    },
                    OutboundLink {
                        to: "/docs/".to_string(),
                        text: "Docs".to_string(),
                        anchor: None,
                        internal: true,
                        origin: None,
                    },
                ],
            ),
        );

        builder.write_link_files().await.unwrap();

        // /docs/ keeps the one real backlink and gains no phantom.
        let docs = read_links_json(&output, "/docs/");
        let inbound = docs["inbound"].as_array().expect("inbound array");
        assert_eq!(
            inbound.len(),
            1,
            "anchor-only link must not add a backlink, got {inbound:?}"
        );
        assert_eq!(inbound[0]["text"], "Docs");
        assert!(
            inbound
                .iter()
                .all(|link| link["anchor"] != serde_json::json!("#top")),
            "phantom backlink from the `#top` anchor leaked into {inbound:?}"
        );

        // The source page keeps only the real outbound link, matching what
        // `link_index::resolve_outbound_links` serves in server mode.
        let guide = read_links_json(&output, "/docs/guide/");
        let outbound = guide["outbound"].as_array().expect("outbound array");
        assert_eq!(
            outbound.len(),
            1,
            "empty-target link must not be published, got {outbound:?}"
        );
        assert_eq!(outbound[0]["to"], "/docs/");
        assert!(
            guide["inbound"]
                .as_array()
                .expect("inbound array")
                .is_empty(),
            "the page must not link to itself, got {:?}",
            guide["inbound"]
        );
    }

    // ---------------------- .mbr copy tests ----------------------

    /// `.mbr/config.toml` holds `edit_token_hash`; the build writes `.nojekyll`
    /// so `.mbr/` is served verbatim, which published that hash to every
    /// visitor. Everything else in the folder must still be copied.
    #[test]
    fn test_copy_dir_recursive_omits_config_toml() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("build");
        let root = temp.path().join("root");
        let mbr_source = root.join(".mbr");
        std::fs::create_dir_all(mbr_source.join("components")).unwrap();
        std::fs::create_dir_all(&output).unwrap();

        std::fs::write(
            mbr_source.join("config.toml"),
            "edit_token_hash = \"$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA\"\n",
        )
        .unwrap();
        std::fs::write(mbr_source.join("theme.css"), ":root { --x: 1; }").unwrap();
        std::fs::write(mbr_source.join("index.html"), "<html></html>").unwrap();
        std::fs::write(
            mbr_source.join("components").join("mbr-components.min.js"),
            "export const x = 1;",
        )
        .unwrap();

        let builder = test_builder(output.clone(), root);
        let mbr_output = output.join(".mbr");
        std::fs::create_dir_all(&mbr_output).unwrap();
        builder
            .copy_dir_recursive(&mbr_source, &mbr_output)
            .expect("copy failed");

        assert!(
            !mbr_output.join("config.toml").exists(),
            "config.toml (with edit_token_hash) must never be published"
        );
        for still_copied in [
            "theme.css",
            "index.html",
            "components/mbr-components.min.js",
        ] {
            assert!(
                mbr_output.join(still_copied).exists(),
                "{still_copied} must still be copied into the output"
            );
        }
    }

    // ---------------------- resolve_link tests ----------------------

    #[test]
    fn test_resolve_link_absolute_path() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);

        // Absolute path within site
        let source = temp_path.join("docs").join("index.html");
        let result = builder.resolve_link(&source, "/readme/", "/");

        assert_eq!(result, Some(temp_path.join("readme/")));
    }

    #[test]
    fn test_resolve_link_relative_path() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);

        // Create source directory structure
        let docs_dir = temp_path.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        let source = docs_dir.join("index.html");

        // Relative path - sibling
        let result = builder.resolve_link(&source, "guide/", "/");
        assert_eq!(result, Some(docs_dir.join("guide")));

        // Relative path - parent
        let result = builder.resolve_link(&source, "../readme/", "/");
        assert_eq!(result, Some(temp_path.join("readme")));
    }

    #[test]
    fn test_resolve_link_with_anchor() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);
        let source = temp_path.join("index.html");

        // Anchor should be stripped
        let result = builder.resolve_link(&source, "/docs/#section", "/");
        assert_eq!(result, Some(temp_path.join("docs/")));

        // Just anchor returns None (empty after stripping)
        let result = builder.resolve_link(&source, "#section", "/");
        // Note: "#section" starts with "#" so it's filtered in validate_links,
        // but resolve_link strips it to empty and returns None
        assert_eq!(result, None);
    }

    #[test]
    fn test_resolve_link_with_query_string() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);
        let source = temp_path.join("index.html");

        // Query string should be stripped
        let result = builder.resolve_link(&source, "/search/?q=test", "/");
        assert_eq!(result, Some(temp_path.join("search/")));
    }

    #[test]
    fn test_resolve_link_url_encoded() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);
        let source = temp_path.join("index.html");

        // URL-encoded spaces should be decoded
        let result = builder.resolve_link(&source, "/my%20file/", "/");
        assert_eq!(result, Some(temp_path.join("my file/")));
    }

    #[test]
    fn test_resolve_link_empty() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path, root);
        let source = PathBuf::from("/some/source.html");

        // Empty href returns None
        let result = builder.resolve_link(&source, "", "/");
        assert_eq!(result, None);
    }

    #[test]
    fn test_strip_base_url() {
        for (href, base_url, expected) in [
            ("/a/b/", "/", Some("a/b/")),
            ("/", "/", Some("")),
            ("/my-repo/a/", "/my-repo/", Some("a/")),
            ("/my-repo/", "/my-repo/", Some("")),
            ("/my-repo", "/my-repo/", Some("")),
            ("/a/b/c/", "/a/b/", Some("c/")),
            ("/a/", "/my-repo/", None),
            ("/my-repository/", "/my-repo/", None),
            ("/my-repox", "/my-repo/", None),
            ("/a/c/", "/a/b/", None),
        ] {
            assert_eq!(
                strip_base_url(href, base_url),
                expected,
                "{href:?} under {base_url:?}"
            );
        }
    }

    /// A site deployed at `base_url` serves output file `x` at `{base_url}x`.
    #[test]
    fn test_resolve_link_honours_base_url() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let builder = test_builder(temp_path.clone(), root);
        let source = temp_path.join("index.html");

        assert_eq!(
            builder.resolve_link(&source, "/my-repo/docs/#x", "/my-repo/"),
            Some(temp_path.join("docs/"))
        );
        assert_eq!(
            builder.resolve_link(&source, "/my-repo/", "/my-repo/"),
            Some(temp_path.clone())
        );
        assert_eq!(
            builder.resolve_link(&source, "/my-repo/my%20file/", "/my-repo/"),
            Some(temp_path.join("my file/"))
        );
        assert_eq!(builder.resolve_link(&source, "/docs/", "/my-repo/"), None);
        // Relative links do not involve the base.
        assert_eq!(
            builder.resolve_link(&source, "docs/", "/my-repo/"),
            Some(temp_path.join("docs/"))
        );
    }

    /// Under a `base_url`, a root-relative link into the deployment resolves
    /// and one outside it escapes the site, even when the output has a file at
    /// the unprefixed path (it would 404 once deployed).
    #[test]
    fn test_validate_links_honours_base_url() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        std::fs::create_dir_all(temp_path.join("docs")).unwrap();
        std::fs::write(temp_path.join("docs/index.html"), "<html></html>").unwrap();
        std::fs::write(temp_path.join("index.html"), "<html></html>").unwrap();
        std::fs::write(
            temp_path.join("test.html"),
            r#"<html><body>
            <a href="/my-repo/">Home</a>
            <a href="/my-repo/docs/">Docs</a>
            <a href="/docs/">Outside</a>
        </body></html>"#,
        )
        .unwrap();

        let mut builder = test_builder(temp_path, root);
        builder.config.base_url = "my-repo".to_string();
        let broken = builder.validate_links();

        assert_eq!(broken.len(), 1, "got: {broken:?}");
        assert_eq!(broken[0].link_url, "/docs/");
        assert_eq!(broken[0].reason, BrokenLinkReason::EscapesSiteRoot);
    }

    // -------------------- classify_link_target tests ----------------------

    /// No output folder rendered from a note.
    fn no_pages() -> HashSet<PathBuf> {
        HashSet::new()
    }

    /// Helper to build a HashSet of valid files from a directory (mirrors validate_links logic).
    fn build_valid_files(dir: &Path) -> HashSet<PathBuf> {
        WalkDir::new(dir)
            .follow_links(true)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect()
    }

    #[test]
    fn test_classify_link_target_file() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        // Create a file
        let file_path = temp_path.join("readme.html");
        std::fs::write(&file_path, "content").unwrap();

        let valid_files = build_valid_files(&temp_path);
        assert_eq!(
            classify_link_target(
                &file_path,
                "readme.html",
                &temp_path,
                &valid_files,
                &no_pages()
            ),
            None
        );
    }

    /// A genuinely extension-less *file* (LICENSE, Makefile) is addressed by
    /// its exact name and must not be asked for a trailing slash.
    #[test]
    fn test_classify_link_target_extensionless_file_is_canonical() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let file_path = temp_path.join("LICENSE");
        std::fs::write(&file_path, "MIT").unwrap();

        let valid_files = build_valid_files(&temp_path);
        assert_eq!(
            classify_link_target(&file_path, "LICENSE", &temp_path, &valid_files, &no_pages()),
            None
        );
    }

    #[test]
    fn test_classify_link_target_directory_with_index() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        // Create a directory with index.html
        let dir_path = temp_path.join("docs");
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(dir_path.join("index.html"), "content").unwrap();

        let valid_files = build_valid_files(&temp_path);
        assert_eq!(
            classify_link_target(&dir_path, "docs/", &temp_path, &valid_files, &no_pages()),
            None
        );
    }

    /// The reported defect, at the layer that must catch it in static output:
    /// the page *is* there, so the old existence-only check waved it through,
    /// but without the trailing slash every relative link on that page resolves
    /// one directory too high.
    #[test]
    fn test_classify_link_target_page_without_trailing_slash_is_non_canonical() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        let dir_path = temp_path.join("folder/file");
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(dir_path.join("index.html"), "content").unwrap();

        let valid_files = build_valid_files(&temp_path);
        let pages = HashSet::from([dir_path.clone()]);
        assert_eq!(
            classify_link_target(
                &dir_path,
                "../../folder/file",
                &temp_path,
                &valid_files,
                &pages
            ),
            Some(BrokenLinkReason::MissingTrailingSlash)
        );
        assert_eq!(
            classify_link_target(
                &dir_path,
                "../../folder/file/",
                &temp_path,
                &valid_files,
                &pages
            ),
            None
        );
    }

    /// A section listing (or tag page) is not a note: its links are
    /// root-anchored, so a slashless href to it does no damage, and the
    /// server's `errors.json` does not report one either. The two checkers
    /// must agree.
    #[test]
    fn test_classify_link_target_listing_without_trailing_slash_is_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        let dir_path = temp_path.join("folder");
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(dir_path.join("index.html"), "listing").unwrap();

        let valid_files = build_valid_files(&temp_path);
        assert_eq!(
            classify_link_target(
                &dir_path,
                "../folder",
                &temp_path,
                &valid_files,
                &no_pages()
            ),
            None
        );
    }

    #[test]
    fn test_classify_link_target_directory_without_index() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        // Create a directory without index.html
        let dir_path = temp_path.join("docs");
        std::fs::create_dir_all(&dir_path).unwrap();

        let valid_files = build_valid_files(&temp_path);
        // Directory exists but has no index.html, so it is missing.
        // This is important because the link indexer creates directories
        // with just links.json for pages that don't exist
        assert_eq!(
            classify_link_target(&dir_path, "docs/", &temp_path, &valid_files, &no_pages()),
            Some(BrokenLinkReason::Missing)
        );
    }

    #[test]
    fn test_classify_link_target_missing() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        let valid_files = build_valid_files(&temp_path);

        // Non-existent path
        let missing = temp_path.join("nonexistent");
        assert_eq!(
            classify_link_target(
                &missing,
                "nonexistent",
                &temp_path,
                &valid_files,
                &no_pages()
            ),
            Some(BrokenLinkReason::Missing)
        );
    }

    /// A `..` chain that climbs out of the output directory used to be reported
    /// (if at all) as a plain missing target, which sends an author looking for
    /// a file that was never the point.
    #[test]
    fn test_classify_link_target_escaping_site_root() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join("build");
        std::fs::create_dir_all(&output_dir).unwrap();
        // A real file just outside the output: escaping must be reported even
        // when the target exists.
        let outside = temp.path().join("secret.html");
        std::fs::write(&outside, "content").unwrap();

        let valid_files = build_valid_files(temp.path());
        assert_eq!(
            classify_link_target(
                &outside,
                "../secret.html",
                &output_dir,
                &valid_files,
                &no_pages()
            ),
            Some(BrokenLinkReason::EscapesSiteRoot)
        );
    }

    #[test]
    fn test_classify_link_target_path_with_trailing_slash() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();

        // Create a directory with index.html
        let dir_path = temp_path.join("docs");
        std::fs::create_dir_all(&dir_path).unwrap();
        std::fs::write(dir_path.join("index.html"), "content").unwrap();

        let valid_files = build_valid_files(&temp_path);

        // Path with trailing slash should check for index.html
        let path_with_slash = temp_path.join("docs/");
        assert_eq!(
            classify_link_target(
                &path_with_slash,
                "docs/",
                &temp_path,
                &valid_files,
                &no_pages()
            ),
            None
        );

        // Non-existent directory with trailing slash
        let missing_with_slash = temp_path.join("missing/");
        assert_eq!(
            classify_link_target(
                &missing_with_slash,
                "missing/",
                &temp_path,
                &valid_files,
                &no_pages()
            ),
            Some(BrokenLinkReason::Missing)
        );
    }

    // ---------------------- validate_links tests ----------------------

    #[test]
    fn test_validate_links_skips_external() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        // Create HTML with external links. The ftp/ftps/magnet/sms/callto/blob
        // rows are the regression: the hand-rolled scheme list this check used
        // to carry did not know them, so each was resolved against the source
        // directory and reported as a broken internal link.
        let html_path = temp_path.join("test.html");
        std::fs::write(
            &html_path,
            r##"<html><body>
            <a href="https://example.com">External HTTPS</a>
            <a href="http://example.com">External HTTP</a>
            <a href="//cdn.example.com">Protocol-relative</a>
            <a href="mailto:test@example.com">Email</a>
            <a href="tel:+1234567890">Phone</a>
            <a href="javascript:void(0)">JavaScript</a>
            <a href="data:text/html,Hello">Data URI</a>
            <a href="ftp://ftp.example.com/pub/file.zip">FTP</a>
            <a href="ftps://ftp.example.com/pub/file.zip">FTPS</a>
            <a href="magnet:?xt=urn:btih:c12fe1c06bba254a9dc9">Magnet</a>
            <a href="sms:+15555550123">SMS</a>
            <a href="callto:+15555550123">Callto</a>
            <a href="blob:http://localhost:5220/550e8400-e29b">Blob</a>
            <a href="#section">Anchor</a>
        </body></html>"##,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        // All links should be skipped (external/special protocols)
        assert!(
            broken.is_empty(),
            "Expected no broken links, got: {:?}",
            broken
        );
    }

    #[test]
    fn test_validate_links_finds_broken() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        // Create HTML with broken internal link
        let html_path = temp_path.join("test.html");
        std::fs::write(
            &html_path,
            r#"<html><body>
            <a href="/nonexistent/">Broken link</a>
        </body></html>"#,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].link_url, "/nonexistent/");
    }

    #[test]
    fn test_validate_links_valid_links() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        // Create target directory with index.html
        let docs_dir = temp_path.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(docs_dir.join("index.html"), "content").unwrap();

        // Create HTML with valid internal link
        let html_path = temp_path.join("test.html");
        std::fs::write(
            &html_path,
            r#"<html><body>
            <a href="/docs/">Valid link</a>
        </body></html>"#,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        assert!(
            broken.is_empty(),
            "Expected no broken links, got: {:?}",
            broken
        );
    }

    /// mbr's `?path=`-driven viewer routes are addressed by query, not by
    /// filename. No `.mbr/videos/index.html` is generated in this fixture, so
    /// without the filter every viewer href would be flagged — while the
    /// genuinely missing target pins that ordinary validation still runs.
    #[test]
    fn test_validate_links_skips_mbr_query_routes() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        let html_path = temp_path.join("test.html");
        std::fs::write(
            &html_path,
            r#"<html><body>
            <a href="/.mbr/videos?path=%2Fvideos%2Fdemo.mp4">Slashless viewer</a>
            <a href="/.mbr/videos/?path=%2Fvideos%2Fdemo.mp4">Canonical viewer</a>
            <a href=".mbr/pdfs/?path=%2Fdocs%2Freport.pdf">Root-relative viewer</a>
            <a href="/nonexistent/">Genuinely broken</a>
        </body></html>"#,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        assert_eq!(broken.len(), 1, "expected only the real break: {broken:?}");
        assert_eq!(broken[0].link_url, "/nonexistent/");
    }

    #[test]
    fn test_validate_links_skips_mbr_directory() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        // Create .mbr directory with HTML containing broken links
        let mbr_dir = temp_path.join(".mbr");
        std::fs::create_dir_all(&mbr_dir).unwrap();
        std::fs::write(
            mbr_dir.join("pagefind-ui.html"),
            r#"<html><body><a href="/broken/">Broken</a></body></html>"#,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        // Should skip .mbr directory
        assert!(broken.is_empty());
    }

    #[test]
    fn test_validate_links_relative_path() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = temp.path().to_path_buf();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();

        // Create directory structure
        let docs_dir = temp_path.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();

        // Create target
        let guide_dir = docs_dir.join("guide");
        std::fs::create_dir_all(&guide_dir).unwrap();
        std::fs::write(guide_dir.join("index.html"), "content").unwrap();

        // Create HTML with relative link
        std::fs::write(
            docs_dir.join("index.html"),
            r#"<html><body>
            <a href="guide/">Valid relative link</a>
            <a href="missing/">Broken relative link</a>
        </body></html>"#,
        )
        .unwrap();

        let builder = test_builder(temp_path, root);
        let broken = builder.validate_links();

        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].link_url, "missing/");
    }

    // ---------------------- output containment tests ----------------------

    /// The guard this replaced used `Path::starts_with`, which compares
    /// components without ever collapsing `..`. This pins the exact
    /// counterexample so the lexical check cannot come back.
    #[test]
    fn test_lexical_starts_with_guard_accepts_traversal_component_check_rejects() {
        let base = Path::new("/tmp/out");
        let escaped = base.join("tags").join("..").join("..").join("evil");

        assert!(
            escaped.starts_with(base),
            "precondition: the old lexical guard accepted this path"
        );
        assert!(
            !is_contained_in(base, &escaped),
            "component-wise containment must reject a ParentDir traversal"
        );
    }

    #[test]
    fn test_is_contained_in_accepts_normal_suffixes() {
        let base = Path::new("/tmp/out");
        assert!(is_contained_in(base, base));
        assert!(is_contained_in(base, &base.join("tags/rust/index.html")));
        assert!(is_contained_in(base, &base.join("./tags/rust")));
    }

    #[test]
    fn test_is_contained_in_rejects_paths_outside_base() {
        let base = Path::new("/tmp/out");
        assert!(!is_contained_in(base, Path::new("/tmp/other/index.html")));
        assert!(!is_contained_in(base, Path::new("/etc/passwd")));
        // A sibling that merely shares a name prefix is not contained.
        assert!(!is_contained_in(base, Path::new("/tmp/outside/x")));
    }

    /// Helper: a `Builder` whose output dir exists, for path-guard tests.
    fn guard_builder(temp: &tempfile::TempDir) -> (Builder, PathBuf) {
        let root = temp.path().join("root");
        let output = temp.path().join("out");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        (test_builder(output.clone(), root), output)
    }

    #[test]
    fn test_safe_output_path_allows_normal_relative_paths() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, output) = guard_builder(&temp);

        assert_eq!(
            builder.safe_output_path("docs/guide/index.html"),
            Some(output.join("docs/guide/index.html"))
        );
    }

    /// A `url_path` carrying `..` (produced when `repo::scan_folder`
    /// canonicalizes a directory symlink that points out of the root) must not
    /// write outside `--output`.
    #[test]
    fn test_safe_output_path_rejects_parent_dir_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, _output) = guard_builder(&temp);

        assert_eq!(builder.safe_output_path("../../evil/index.html"), None);
        assert_eq!(builder.safe_output_path("tags/../../evil/index.html"), None);
    }

    #[test]
    fn test_safe_output_path_rejects_absolute_relative_argument() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, _output) = guard_builder(&temp);

        // `Path::join` with an absolute path discards the base entirely.
        let absolute = if cfg!(windows) {
            r"C:\Users\victim\pwned"
        } else {
            "/etc/pwned"
        };
        assert_eq!(builder.safe_output_path(absolute), None);
    }

    /// On Windows `\` is a real path separator, so a tag value such as
    /// `..\..\..\Users\victim\pwned` is a genuine traversal.
    #[cfg(windows)]
    #[test]
    fn test_safe_output_path_rejects_backslash_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, _output) = guard_builder(&temp);

        assert_eq!(
            builder.safe_output_path(r"..\..\..\Users\victim\pwned"),
            None
        );
        assert_eq!(
            builder.safe_output_path(r"tags\..\..\evil\index.html"),
            None
        );
    }

    /// End-to-end for the tag-page half: whatever the tag sanitizer does with a
    /// backslash payload, the resulting output path must stay inside `--output`.
    #[cfg(windows)]
    #[test]
    fn test_tag_page_context_never_escapes_output_dir() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, output) = guard_builder(&temp);

        let result = builder.build_single_tag_page_context("tags", r"..\..\..\Users\victim\pwned");
        if let Some((_, path)) = result {
            assert!(
                is_contained_in(&output, &path),
                "tag page path {} escaped {}",
                path.display(),
                output.display()
            );
        }

        let result = builder.build_tag_source_index_context(r"..\..\evil");
        if let Some((_, path)) = result {
            assert!(
                is_contained_in(&output, &path),
                "tag index path {} escaped {}",
                path.display(),
                output.display()
            );
        }
    }

    // ---------------------- stale output directory tests ----------------------

    #[test]
    fn test_stale_output_dir_is_hidden_and_pid_independent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        let output = temp.path().join("build");
        let builder = test_builder(output, root);

        let stale = builder.stale_output_dir().expect("stale name");
        assert_eq!(stale, temp.path().join(".build.mbr-old"));
        // Hidden, so `repo::should_ignore` skips it if a build is interrupted.
        assert!(
            stale
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with('.'),
            "stale directory must be hidden so the repo scanner ignores it"
        );
        // Stable across runs — a second process must find and sweep it.
        assert!(
            !stale
                .to_string_lossy()
                .contains(&std::process::id().to_string())
        );
    }

    #[test]
    fn test_sweep_removes_orphans_and_keeps_unrelated_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        let output = temp.path().join("build");

        // Orphans: the current hidden shape and the legacy `<name>.old.<pid>`.
        let hidden = temp.path().join(".build.mbr-old");
        let legacy = temp.path().join("build.old.88888");
        std::fs::create_dir_all(hidden.join("images")).unwrap();
        std::fs::create_dir_all(legacy.join("images")).unwrap();
        std::fs::write(legacy.join("images/pic.png"), b"x").unwrap();

        // Must survive: real user data with a similar name, and another output
        // directory's orphan.
        let user_dir = temp.path().join("build.old.backup");
        let other_output_orphan = temp.path().join(".public.mbr-old");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::create_dir_all(&other_output_orphan).unwrap();

        let builder = test_builder(output, root);
        builder.sweep_stale_output_dirs();

        assert!(!hidden.exists(), "hidden orphan should be swept");
        assert!(!legacy.exists(), "legacy pid-named orphan should be swept");
        assert!(user_dir.exists(), "user directory must not be deleted");
        assert!(
            other_output_orphan.exists(),
            "another output directory's orphan must not be deleted"
        );
    }

    // ---------------------- asset placement tests ----------------------

    /// Builds a `Builder` plus a source asset, and returns the output path the
    /// asset should be placed at (parent directory already created).
    fn asset_fixture(temp: &tempfile::TempDir, bytes: &[u8]) -> (Builder, PathBuf, PathBuf) {
        let root = temp.path().join("root");
        let output = temp.path().join("out");
        std::fs::create_dir_all(root.join(".mbr")).unwrap();
        std::fs::create_dir_all(output.join("images")).unwrap();

        let source = root.join("photo.png");
        std::fs::write(&source, bytes).unwrap();

        let output_path = output.join("images").join("photo.png");
        let builder = test_builder(output, root);
        (builder, source, output_path)
    }

    #[test]
    fn test_asset_placement_matches_platform() {
        // Windows cannot create symlinks without Developer Mode or elevation,
        // so it must copy; every other platform symlinks.
        let expected = if cfg!(windows) {
            AssetPlacement::Copy
        } else {
            AssetPlacement::Symlink
        };
        assert_eq!(AssetPlacement::for_current_platform(), expected);
    }

    #[test]
    fn test_place_asset_copy_writes_real_file() {
        // Exercised on every platform so the Windows code path stays covered
        // even though CI for it may run elsewhere.
        let temp = tempfile::tempdir().unwrap();
        let (builder, source, output_path) = asset_fixture(&temp, b"image-bytes");

        builder
            .place_asset(&source, &output_path, AssetPlacement::Copy)
            .expect("copy placement should succeed");

        assert!(output_path.exists(), "copied asset should exist");
        assert!(
            !output_path
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "copy placement must produce a regular file, not a symlink"
        );
        assert_eq!(std::fs::read(&output_path).unwrap(), b"image-bytes");
    }

    #[test]
    fn test_place_asset_copy_is_independent_of_source() {
        // A copy must not track later edits to the original file.
        let temp = tempfile::tempdir().unwrap();
        let (builder, source, output_path) = asset_fixture(&temp, b"original");

        builder
            .place_asset(&source, &output_path, AssetPlacement::Copy)
            .unwrap();
        std::fs::write(&source, b"modified").unwrap();

        assert_eq!(std::fs::read(&output_path).unwrap(), b"original");
    }

    #[test]
    fn test_place_asset_copy_missing_source_errors() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, source, output_path) = asset_fixture(&temp, b"x");
        std::fs::remove_file(&source).unwrap();

        let err = builder
            .place_asset(&source, &output_path, AssetPlacement::Copy)
            .expect_err("copying a missing source must fail");
        assert!(matches!(err, BuildError::CopyFailed { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn test_place_asset_symlink_creates_relative_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let (builder, source, output_path) = asset_fixture(&temp, b"image-bytes");

        builder
            .place_asset(&source, &output_path, AssetPlacement::Symlink)
            .expect("symlink placement should succeed");

        let meta = output_path.symlink_metadata().unwrap();
        assert!(meta.file_type().is_symlink(), "expected a symlink");

        // Relative, so the generated site stays relocatable.
        let target = std::fs::read_link(&output_path).unwrap();
        assert!(
            target.is_relative(),
            "symlink target should be relative, got {}",
            target.display()
        );
        assert_eq!(std::fs::read(&output_path).unwrap(), b"image-bytes");
    }

    // ---------------------- calculate_relative_symlink tests ----------------------

    fn symlink_helper(from: &str, to: &str) -> PathBuf {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        let builder = test_builder(temp.path().to_path_buf(), root);
        builder
            .calculate_relative_symlink(Path::new(from), Path::new(to))
            .unwrap()
    }

    #[test]
    fn test_symlink_same_directory() {
        // Symlink and target in same directory
        let result = symlink_helper("/a/b/link", "/a/b/target");
        assert_eq!(result, PathBuf::from("target"));
    }

    #[test]
    fn test_symlink_parent_directory() {
        // Target is in parent directory of symlink
        let result = symlink_helper("/a/b/link", "/a/target");
        assert_eq!(result, PathBuf::from("../target"));
    }

    #[test]
    fn test_symlink_sibling_directory() {
        // Target is in sibling directory
        let result = symlink_helper("/a/b/link", "/a/c/target");
        assert_eq!(result, PathBuf::from("../c/target"));
    }

    #[test]
    fn test_symlink_deeply_nested_up() {
        // Target is many levels up
        let result = symlink_helper("/a/b/c/d/link", "/a/target");
        assert_eq!(result, PathBuf::from("../../../target"));
    }

    #[test]
    fn test_symlink_deeply_nested_both() {
        // Both symlink and target are deeply nested
        let result = symlink_helper("/a/b/c/link", "/a/x/y/z/target");
        assert_eq!(result, PathBuf::from("../../x/y/z/target"));
    }

    #[test]
    fn test_symlink_to_root_level() {
        // Target is at root level
        let result = symlink_helper("/a/b/c/link", "/target");
        assert_eq!(result, PathBuf::from("../../../target"));
    }

    #[test]
    fn test_symlink_from_root_level() {
        // Symlink is at root level (edge case)
        let result = symlink_helper("/link", "/a/b/target");
        assert_eq!(result, PathBuf::from("a/b/target"));
    }

    #[test]
    fn test_symlink_no_common_prefix() {
        // No common prefix beyond root
        let result = symlink_helper("/a/b/link", "/x/y/z/target");
        assert_eq!(result, PathBuf::from("../../x/y/z/target"));
    }

    #[test]
    fn test_symlink_same_path() {
        // Unusual: symlink pointing to itself (edge case)
        let result = symlink_helper("/a/b/link", "/a/b/link");
        assert_eq!(result, PathBuf::from("link"));
    }

    #[test]
    fn test_symlink_one_sided_canonicalization_falls_back_to_lexical() {
        // Both-or-neither invariant: `from`'s parent is a real directory and so
        // canonicalizes, while the target does not exist and cannot. Mixing the
        // two spaces produces garbage arithmetic (on macOS the temp dir
        // canonicalizes to /private/var/..., on Windows the 8.3 temp path
        // expands to a \\?\ verbatim prefix), so both sides must fall back to
        // the lexical form and yield exactly what lexical arithmetic gives.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let builder = test_builder(root.clone(), root.clone());

        let from = root.join("link");
        let to = root.join("does-not-exist").join("asset.png");
        assert!(!to.exists(), "target must not exist for this test");

        let result = builder.calculate_relative_symlink(&from, &to).unwrap();

        assert!(
            result.is_relative(),
            "symlink target should be relative, got {}",
            result.display()
        );
        assert_eq!(result, PathBuf::from("does-not-exist/asset.png"));
    }

    #[test]
    fn test_symlink_resolution_property() {
        // Property: from.parent().join(relative) normalized should equal to
        let from = PathBuf::from("/project/build/docs/images/link");
        let to = PathBuf::from("/project/source/assets/image.png");

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        let builder = test_builder(temp.path().to_path_buf(), root);
        let relative = builder.calculate_relative_symlink(&from, &to).unwrap();

        // Build the resolved path
        let from_dir = from.parent().unwrap();
        let resolved = from_dir.join(&relative);
        let normalized = normalize_path(&resolved);

        assert_eq!(normalized, to);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// Generate a reasonable path component (no special chars that break paths)
    fn path_component() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9_]{0,10}".prop_map(|s| s.to_string())
    }

    /// Generate a path with 1-8 components
    fn reasonable_path() -> impl Strategy<Value = PathBuf> {
        prop::collection::vec(path_component(), 1..8).prop_map(|components| {
            let mut path = PathBuf::from("/");
            for c in components {
                path.push(c);
            }
            path
        })
    }

    proptest! {
        #[test]
        fn prop_symlink_resolution_correct(from in reasonable_path(), to in reasonable_path()) {
            // Skip if from has no parent (edge case we don't need to test)
            if from.parent().is_none() {
                return Ok(());
            }

            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            std::fs::create_dir_all(&root).unwrap();
            let builder = super::tests::test_builder(temp.path().to_path_buf(), root);

            // Add a filename to 'from' to make it a symlink path
            let from_link = from.join("link");
            let relative = builder.calculate_relative_symlink(&from_link, &to).unwrap();

            // Resolve the path: start from from_link's parent, apply relative
            let from_dir = from_link.parent().unwrap();
            let resolved = from_dir.join(&relative);
            let normalized = normalize_path(&resolved);

            prop_assert_eq!(normalized, to.clone(),
                "from={:?}, to={:?}, relative={:?}, resolved={:?}",
                from_link, to, relative, resolved
            );
        }

        #[test]
        fn prop_symlink_no_absolute_in_result(from in reasonable_path(), to in reasonable_path()) {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            std::fs::create_dir_all(&root).unwrap();
            let builder = super::tests::test_builder(temp.path().to_path_buf(), root);

            let from_link = from.join("link");
            let relative = builder.calculate_relative_symlink(&from_link, &to).unwrap();

            // Result should never be absolute
            prop_assert!(!relative.is_absolute(),
                "Relative symlink should not be absolute: {:?}", relative);
        }

        #[test]
        fn prop_symlink_starts_with_parent_or_component(from in reasonable_path(), to in reasonable_path()) {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().to_path_buf();
            std::fs::create_dir_all(&root).unwrap();
            let builder = super::tests::test_builder(temp.path().to_path_buf(), root);

            let from_link = from.join("link");
            let relative = builder.calculate_relative_symlink(&from_link, &to).unwrap();

            // First component should be ".." or a path component (never absolute)
            if let Some(first) = relative.components().next() {
                let is_parent_dir = matches!(first, std::path::Component::ParentDir);
                let is_normal = matches!(first, std::path::Component::Normal(_));
                prop_assert!(is_parent_dir || is_normal,
                    "First component should be '..' or normal: {:?}", first);
            }
        }
    }
}

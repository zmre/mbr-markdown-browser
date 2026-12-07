use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::contact::humanize_date;
use crate::errors::TemplateError;
use crate::host_head::{HostHead, HostHeadPart};
use crate::markdown::SimpleMetadata;
use crate::page_template::{PageTemplate, PageTemplateError};
use crate::template_guard::{CostFailureMemo, DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES, render_bounded};
use itertools::Itertools;
use parking_lot::RwLock;
use tera::{Context, Kwargs, State, Tera, TeraResult, Value};

#[derive(Clone)]
pub struct Templates {
    tera: Arc<RwLock<Tera>>,
    /// Path used for template loading (for hot reload)
    template_path: PathBuf,
    /// What `host_head()` renders on every page ([`Self::with_host_head`]),
    /// kept so a [`Self::reload`] registers it again.
    host_head: Option<HostHead>,
    /// What `page_shortcuts()` returns on every page
    /// ([`Self::with_page_shortcuts`]), kept for [`Self::reload`].
    page_shortcuts: bool,
    /// The most bytes one rendered page may have ([`Self::with_output_limit`]).
    output_limit: usize,
    /// Page-template renders stopped for their cost, refused at once until
    /// the template or the note changes (see [`CostFailureMemo`]). Shared by
    /// clones, like the engine.
    cost_failures: Arc<CostFailureMemo>,
}

/// Returns true when `entry` is a regular file with an `.html` extension.
fn is_html_file(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_file()
        && entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

/// Escapes a serialized JSON payload so it can be embedded verbatim inside an
/// inline `<script>` block.
///
/// `serde_json` leaves `<`, `>` and `&` untouched, so a value containing
/// `</script>` terminates the surrounding block: the rest of the script is
/// re-parsed as markup and every `window.*` assignment in it silently
/// disappears. A benign frontmatter title such as
/// `Avoiding </script> in templates` is enough to trigger it.
///
/// `<` / `>` / `&` are ordinary JSON string escapes, so the
/// decoded value is byte-for-byte unchanged — this only makes the payload
/// inert as markup. The replacements are order-independent because none of
/// the inserted escapes contains `<`, `>` or `&`.
pub fn escape_json_for_script(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Serializes `value` as JSON escaped for an inline `<script>` block.
///
/// Serialization of a `serde_json::Value` cannot fail; the `null` fallback
/// exists only so the emitted JavaScript stays parseable no matter what.
fn json_for_script(value: &serde_json::Value) -> String {
    escape_json_for_script(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()))
}

/// Serializes a `prev_page`/`next_page` context entry as a script-safe JSON
/// object, or the literal `null` when the page has no such sibling.
///
/// The `{url, title}` shape is fixed here rather than passed through so the
/// exposed `window.extendedMeta.prevPage` shape stays exactly what the
/// frontend expects, including the empty-string (never `null`) `url` the
/// hand-built JS literal used to produce.
fn nav_page_json(page: Option<&serde_json::Value>) -> String {
    match page {
        Some(page) => json_for_script(&serde_json::json!({
            "url": page.get("url").and_then(|v| v.as_str()).unwrap_or_default(),
            "title": page.get("title").and_then(|v| v.as_str()).unwrap_or_default(),
        })),
        None => "null".to_string(),
    }
}

/// Reads every `.html` file under `dir` as a `(template_name, contents)` pair,
/// sorted by name so load order (and therefore warning order) is deterministic.
///
/// The name is the path relative to `dir`, with `\` unified to `/`.
/// Unreadable files are warned about and skipped.
fn collect_user_templates(dir: &Path) -> Vec<(String, String)> {
    let mut templates: Vec<(String, String)> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(is_html_file)
        .filter_map(|entry| {
            let name = entry
                .path()
                .strip_prefix(dir)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let contents = std::fs::read_to_string(entry.path())
                .inspect_err(|e| {
                    tracing::warn!(
                        "Skipping unreadable user template {}: {}",
                        entry.path().display(),
                        e
                    )
                })
                .ok()?;
            Some((name, contents))
        })
        .collect();
    templates.sort_by(|(a, _), (b, _)| a.cmp(b));
    templates
}

/// Adds `templates` to `tera` one file at a time, skipping only the ones that
/// fail, and returns the names that loaded plus `(name, error)` for the rest.
///
/// Cold path: only reached when adding the whole set at once failed. Files
/// are retried in passes because Tera checks `{% extends %}` and
/// `{% include %}` targets when a template is added — a child added before
/// its parent fails the first time and succeeds once the parent is present.
/// A failed add leaves `tera` as it was (Tera 2 adds transactionally).
fn add_templates_per_file(
    tera: &mut Tera,
    templates: Vec<(String, String)>,
) -> (Vec<String>, Vec<(String, tera::Error)>) {
    let mut loaded = Vec::new();
    let mut pending = templates;
    loop {
        let attempted = pending.len();
        let mut failed: Vec<(String, String, tera::Error)> = Vec::new();
        for (name, contents) in std::mem::take(&mut pending) {
            match tera.add_raw_template(&name, &contents) {
                Ok(()) => loaded.push(name),
                Err(e) => failed.push((name, contents, e)),
            }
        }
        // No progress this pass means the remainder is genuinely broken rather
        // than merely out of dependency order.
        if failed.is_empty() || failed.len() == attempted {
            let failed = failed.into_iter().map(|(n, _, e)| (n, e)).collect();
            return (loaded, failed);
        }
        pending = failed.into_iter().map(|(n, c, _)| (n, c)).collect();
    }
}

/// The first line of a Tera error: its message without the source excerpt
/// and caret Tera 2 adds below it. For log lines; pages show the whole report.
pub fn error_summary(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

impl Templates {
    /// Creates a new Templates instance.
    ///
    /// Template loading priority:
    /// 1. If `template_folder` is provided, load from `{template_folder}/**/*.html`
    /// 2. Otherwise, load from `{root_path}/.mbr/**/*.html`
    /// 3. Fall back to compiled defaults for any missing templates
    pub fn new(root_path: &Path, template_folder: Option<&Path>) -> Result<Self, TemplateError> {
        let template_path = if let Some(tf) = template_folder {
            tf.to_path_buf()
        } else {
            root_path.join(".mbr")
        };

        let tera = Self::load_tera(&template_path, None, true)?;

        Ok(Templates {
            tera: Arc::new(RwLock::new(tera)),
            template_path,
            host_head: None,
            page_shortcuts: true,
            output_limit: DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
            cost_failures: Arc::default(),
        })
    }

    /// Caps every page these templates render at `bytes` bytes
    /// (`template_output_max_bytes`; default
    /// [`DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES`]): a render that would write more
    /// stops there with an error. See [`crate::template_guard`].
    #[must_use]
    pub fn with_output_limit(mut self, bytes: usize) -> Self {
        self.output_limit = bytes;
        self
    }

    /// The most bytes one rendered page may have ([`Self::with_output_limit`]).
    #[must_use]
    pub fn output_limit(&self) -> usize {
        self.output_limit
    }

    /// Makes `host_head()` render `host_head` on every page these templates
    /// render (see [`crate::host_head`]); `None` renders nothing, as without
    /// this call. Survives [`Self::reload`].
    #[must_use]
    pub fn with_host_head(mut self, host_head: Option<HostHead>) -> Self {
        register_host_head(&mut self.tera.write(), host_head.as_ref());
        self.host_head = host_head;
        self
    }

    /// Makes `page_shortcuts()` return `enabled` on every page these
    /// templates render: whether mbr's page-level single-key shortcuts are
    /// on (`__MBR_CONFIG__.pageShortcuts`; an embedding app's
    /// `ServerConfig::page_shortcuts`). `true` without this call. Survives
    /// [`Self::reload`].
    #[must_use]
    pub fn with_page_shortcuts(mut self, enabled: bool) -> Self {
        register_page_shortcuts(&mut self.tera.write(), enabled);
        self.page_shortcuts = enabled;
        self
    }

    /// Load Tera templates from the given path, with fallback to compiled defaults.
    ///
    /// The compiled-in defaults and the user's `.html` files are added as one
    /// set (a user file replaces the default of the same name), because Tera 2
    /// checks every `{% include %}`/`{% extends %}` target, filter and
    /// function when a template is added: a `.mbr/index.html` that includes
    /// the default `_nav.html` only loads beside it. If the set fails, the
    /// defaults are loaded alone and the user's files added one by one, so a
    /// malformed `.mbr/index.html` falls back to the default without
    /// discarding a good `.mbr/_nav.html`.
    fn load_tera(
        template_path: &Path,
        host_head: Option<&HostHead>,
        page_shortcuts: bool,
    ) -> Result<Tera, TemplateError> {
        let user = collect_user_templates(template_path);

        let mut tera = Tera::default();
        // Registered before any template: Tera 2 refuses a template calling a
        // function or filter it does not know yet.
        register_template_helpers(&mut tera);
        register_host_head(&mut tera, host_head);
        register_page_shortcuts(&mut tera, page_shortcuts);

        let whole_set = DEFAULT_TEMPLATES
            .iter()
            .map(|(name, source)| (*name, *source))
            .chain(
                user.iter()
                    .map(|(name, source)| (name.as_str(), source.as_str())),
            );
        let user_loaded: Vec<String> = match tera.add_raw_templates(whole_set) {
            Ok(()) => user.iter().map(|(name, _)| name.clone()).collect(),
            Err(e) => {
                tracing::warn!(
                    "Failed to load user templates from {} as a set: {}. Retrying per file so \
                     one malformed template does not discard the others.",
                    template_path.display(),
                    error_summary(&e.to_string())
                );
                tera.add_raw_templates(DEFAULT_TEMPLATES.iter().copied())
                    .map_err(|e| TemplateError::RenderFailed {
                        template_name: "built-in templates".to_string(),
                        source: e,
                    })?;
                let (loaded, failed) = add_templates_per_file(&mut tera, user.clone());
                for (name, e) in failed {
                    tracing::warn!(
                        "Skipping malformed user template {}: {}. Using the built-in default \
                         instead.",
                        name,
                        error_summary(&e.to_string())
                    );
                }
                loaded
            }
        };

        register_mbr_aliases(&mut tera, &user, &user_loaded);

        Ok(tera)
    }

    /// Reload all templates from disk. Call this when template files change.
    pub fn reload(&self) -> Result<(), TemplateError> {
        tracing::info!("Reloading templates from {:?}", self.template_path);
        let new_tera = Self::load_tera(
            &self.template_path,
            self.host_head.as_ref(),
            self.page_shortcuts,
        )?;
        *self.tera.write() = new_tera;
        tracing::debug!("Templates reloaded successfully");
        Ok(())
    }

    /// Returns a clone of the Tera engine for lock-free rendering.
    ///
    /// Acquires the read lock once to clone the Tera instance (~KB of template AST).
    /// Use this before entering a rayon thread pool to avoid per-file lock contention.
    pub fn tera_clone(&self) -> Tera {
        self.tera.read().clone()
    }

    pub fn render_markdown(
        &self,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_markdown_limited(&tera, self.output_limit, html, frontmatter, extra_context)
    }

    /// Lock-free variant of `render_markdown` that takes a `&Tera` directly.
    ///
    /// Use with `tera_clone()` to avoid `Arc<RwLock<Tera>>` contention when
    /// rendering many files in parallel (e.g., from a rayon thread pool).
    pub fn render_markdown_with_tera(
        tera: &Tera,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        Self::render_markdown_limited(
            tera,
            DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
            html,
            frontmatter,
            extra_context,
        )
    }

    /// [`Self::render_markdown_with_tera`] with at most `output_limit` bytes.
    fn render_markdown_limited(
        tera: &Tera,
        output_limit: usize,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let context = markdown_context(html, &frontmatter, &extra_context);
        render_bounded(tera, "index.html", &context, output_limit).map_err(|e| {
            TemplateError::RenderFailed {
                template_name: "index.html".to_string(),
                source: e.error,
            }
        })
    }

    /// Renders a note through its own page template (`template:` in its
    /// frontmatter, see [`crate::page_template`]) instead of `index.html`,
    /// with exactly the context [`Self::render_markdown`] gives `index.html`.
    ///
    /// Clones the loaded engine under the read lock; see
    /// [`Self::render_page_template_with_tera`].
    ///
    /// A render stopped for its cost (see [`crate::template_guard`]) is
    /// remembered: the same template over the same note fails at once with
    /// the same error, without rendering again, until the template, a
    /// sibling, or the note changes.
    pub fn render_page_template(
        &self,
        template: &PageTemplate,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, PageTemplateError> {
        let key = cost_memo_key(template, html, &frontmatter);
        if let Some(message) = self.cost_failures.get(key) {
            tracing::debug!(
                "page template {} was stopped for its cost before; not rendering it again",
                template.authored
            );
            return Err(PageTemplateError::Render {
                template: template.authored.clone(),
                message,
            });
        }
        let base = self.tera_clone();
        Self::render_page_template_limited(
            &base,
            self.output_limit,
            template,
            html,
            frontmatter,
            extra_context,
        )
        .map_err(|(error, over_budget)| {
            if over_budget && let PageTemplateError::Render { message, .. } = &error {
                self.cost_failures.insert(key, message.clone());
            }
            error
        })
    }

    /// How many page-template renders stopped for their cost are remembered
    /// (see [`Self::render_page_template`]).
    #[must_use]
    pub fn remembered_cost_failures(&self) -> usize {
        self.cost_failures.len()
    }

    /// Lock-free [`Self::render_page_template`] over a loaded engine (the
    /// page engine, or a [`Self::tera_clone`]).
    ///
    /// The page gets its own clone of `base`, so nothing it adds is visible to
    /// any other page. On top of every loaded template (each also under
    /// `/.mbr/<name>`, see [`MBR_TEMPLATE_PREFIX`]) it registers:
    ///
    /// - the `.html` files beside the template, by file name, so the template
    ///   can include or extend them. **A sibling never shadows an mbr
    ///   template**: one named like a loaded template (`_head.html`,
    ///   `index.html`, …) is skipped, so mbr's own partials keep including
    ///   mbr's partials. A sibling that does not parse is skipped too, and its
    ///   error is reported if the render then fails naming it.
    /// - the template itself, as `/<vault path>` (`/invoices/invoice.html`),
    ///   a name no sibling or mbr template can have.
    ///
    /// A clone and one parse per page: only notes that ask for a template pay
    /// it.
    pub fn render_page_template_with_tera(
        base: &Tera,
        template: &PageTemplate,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, PageTemplateError> {
        Self::render_page_template_limited(
            base,
            DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
            template,
            html,
            frontmatter,
            extra_context,
        )
        .map_err(|(error, _)| error)
    }

    /// [`Self::render_page_template_with_tera`] with at most `output_limit`
    /// bytes; the error says whether a cost limit stopped the render.
    fn render_page_template_limited(
        base: &Tera,
        output_limit: usize,
        template: &PageTemplate,
        html: &str,
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> Result<String, (PageTemplateError, bool)> {
        let render_error = |message: String| PageTemplateError::Render {
            template: template.authored.clone(),
            message,
        };

        let mut skipped: Vec<(String, String)> = Vec::new();
        let mut siblings: Vec<(String, String)> = Vec::with_capacity(template.siblings.len());
        for (name, source) in &template.siblings {
            if base.contains_template(name) {
                tracing::debug!(
                    "page template sibling {name} has the name of an mbr template; not registered"
                );
                skipped.push((
                    name.clone(),
                    "it has the name of an mbr template, which a sibling never replaces; \
                     rename it"
                        .to_string(),
                ));
                continue;
            }
            siblings.push((name.clone(), source.clone()));
        }
        let main_name = format!("/{}", template.path.as_str());

        let mut tera = base.clone();
        // Fast path: the siblings and the template as one set. Tera checks
        // every include/extends target when a set is added, so a sibling that
        // fails would sink the set; then the siblings go in one by one (a bad
        // one is skipped and named if the template's own error mentions it)
        // and the template after them.
        let whole_set = siblings
            .iter()
            .map(|(name, source)| (name.as_str(), source.as_str()))
            .chain(std::iter::once((
                main_name.as_str(),
                template.source.as_str(),
            )));
        if tera.add_raw_templates(whole_set).is_err() {
            let (_, failed) = add_templates_per_file(&mut tera, siblings);
            skipped.extend(failed.into_iter().map(|(name, e)| (name, error_chain(&e))));
        }

        let explain = |e: &tera::Error| {
            let mut message = error_chain(e);
            for (name, reason) in &skipped {
                if names_template(&message, name) {
                    message.push_str(&format!(" ({name} was not loaded: {reason})"));
                }
            }
            message
        };

        // A failure that names a sibling which is not downloaded is that
        // sibling's absence (Tera reports a missing include or parent when
        // the template is added), not a broken template: the caller may fetch
        // it and try again.
        let fail = |e: tera::Error| {
            let message = explain(&e);
            let files: Vec<_> = template
                .pending_siblings
                .iter()
                .filter(|(name, _)| names_template(&message, name))
                .map(|(_, path)| path.clone())
                .collect();
            if files.is_empty() {
                render_error(message)
            } else {
                PageTemplateError::NotDownloaded {
                    template: template.authored.clone(),
                    files,
                }
            }
        };

        if !tera.contains_template(&main_name) {
            tera.add_raw_template(&main_name, &template.source)
                .map_err(|e| (fail(e), false))?;
        }

        let context = markdown_context(html, &frontmatter, &extra_context);
        render_bounded(&tera, &main_name, &context, output_limit)
            .map_err(|e| (fail(e.error), e.over_budget))
    }
}

/// Whether Tera's error `message` names the template `name` as a whole file
/// name — ``Unknown template `lines.html` `` (a missing include, reported
/// when the template is added), `'lines.html'`, `--> lines.html:3:7` (the
/// file an error points into) — and not as part of a longer one (`data.html`
/// does not name `a.html`).
fn names_template(message: &str, name: &str) -> bool {
    let is_name_char = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/');
    message.match_indices(name).any(|(at, _)| {
        let before = message[..at].chars().next_back();
        let after = message[at + name.len()..].chars().next();
        !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
    })
}

/// The Tera context of a markdown page, shared by `index.html` and a note's
/// own page template ([`Templates::render_page_template`]).
fn markdown_context(
    html: &str,
    frontmatter: &SimpleMetadata,
    extra_context: &HashMap<String, serde_json::Value>,
) -> Context {
    tracing::debug!("frontmatter: {:?}", &frontmatter);

    // Create JSON from frontmatter BEFORE adding markdown to context
    // This avoids including the large markdown HTML in the frontmatter JSON.
    // Escaped for `<script>` context: see `escape_json_for_script`.
    let frontmatter_json = escape_json_for_script(
        &serde_json::to_string(&frontmatter).unwrap_or_else(|_| "{}".to_string()),
    );

    // The head template used to hand-build these as JavaScript object and
    // string literals, which broke on any `"`/`\` in a heading, a file path
    // or a sibling URL — all of which are legal there. Serializing
    // server-side keeps the emitted script parseable whatever the input.
    let headings_json = extra_context
        .get("headings")
        .map(json_for_script)
        .unwrap_or_else(|| "[]".to_string());
    let file_path_json = extra_context
        .get("file_path")
        .map(json_for_script)
        .unwrap_or_else(|| "\"\"".to_string());
    let prev_page_json = nav_page_json(extra_context.get("prev_page"));
    let next_page_json = nav_page_json(extra_context.get("next_page"));
    // GUI pages only (the server sets `file_location` in GUI mode alone);
    // `null` everywhere else, so no served or built page names a local path.
    let file_location_json = extra_context
        .get("file_location")
        .map(json_for_script)
        .unwrap_or_else(|| "null".to_string());

    let mut context = Context::new();
    frontmatter.iter().for_each(|(k, v)| {
        // `style` is skipped here and inserted below from `body_class_list`,
        // which also folds in `type` — so it has to be inserted even when the
        // frontmatter carries no `style` key at all.
        if k != "style" {
            context.insert(k.clone(), v);
        }
    });
    let body_class = with_companion_class(
        body_class_list(frontmatter),
        extra_context.get("calendar_companion"),
    );
    // Left undefined when there is nothing to say, so `{% if style %}` in a
    // custom template still distinguishes "no classes" from an empty string.
    if !body_class.is_empty() {
        context.insert("style", &body_class);
    }
    // Add extra context (breadcrumbs, current_dir_name, etc.)
    extra_context.iter().for_each(|(k, v)| {
        context.insert(k.clone(), v);
    });
    context.insert("markdown", html);
    context.insert("frontmatter_json", &frontmatter_json);
    context.insert("headings_json", &headings_json);
    context.insert("file_path_json", &file_path_json);
    context.insert("file_location_json", &file_location_json);
    context.insert("prev_page_json", &prev_page_json);
    context.insert("next_page_json", &next_page_json);
    // `frontmatter`: the note's whole frontmatter, lossless (nested maps,
    // lists of maps, numbers as numbers), from `markdown_extra_context`.
    // Inserted last so a frontmatter key that is itself named
    // `frontmatter` (inserted above as a flat variable) cannot replace it;
    // that key stays reachable as `frontmatter.frontmatter`. A caller that
    // supplies none gets the simplified map, so the variable is always the
    // note's frontmatter.
    match extra_context.get(FRONTMATTER_VARIABLE) {
        Some(value) => context.insert(FRONTMATTER_VARIABLE, value),
        None => context.insert(FRONTMATTER_VARIABLE, frontmatter),
    }

    context
}

impl Templates {
    /// Lock-free generic template render that takes a `&Tera` directly.
    ///
    /// Use with `tera_clone()` to avoid `Arc<RwLock<Tera>>` contention when
    /// rendering many pages in parallel (e.g., from a rayon thread pool).
    pub fn render_template_with_tera(
        tera: &Tera,
        template_name: &str,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        Self::render_template_limited(
            tera,
            DEFAULT_TEMPLATE_OUTPUT_MAX_BYTES,
            template_name,
            context_data,
        )
    }

    /// [`Self::render_template_with_tera`] with at most `output_limit` bytes.
    fn render_template_limited(
        tera: &Tera,
        output_limit: usize,
        template_name: &str,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let mut context = Context::new();
        context_data.iter().for_each(|(k, v)| {
            context.insert(k.clone(), v);
        });
        render_bounded(tera, template_name, &context, output_limit).map_err(|e| {
            TemplateError::RenderFailed {
                template_name: template_name.to_string(),
                source: e.error,
            }
        })
    }

    pub fn render_section(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "section.html", context_data)
    }

    /// Renders the home page (root directory) using home.html template.
    /// This allows users to customize their home page differently from section pages.
    pub fn render_home(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "home.html", context_data)
    }

    /// Renders an error page using error.html template.
    ///
    /// Context variables:
    /// - `error_code`: HTTP status code (e.g., 404, 500)
    /// - `error_title`: Short error title (e.g., "Not Found")
    /// - `error_message`: Optional detailed message
    /// - `requested_url`: The URL that was requested (useful in GUI mode without URL bar)
    /// - `server_mode`: Boolean indicating server vs static mode
    /// - `relative_base`: Path prefix to .mbr assets (e.g., ".mbr/", "../.mbr/")
    /// - `relative_root`: Path prefix to root (e.g., "", "../")
    pub fn render_error(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "error.html", context_data)
    }

    /// Renders a tag page showing all pages with a specific tag.
    ///
    /// Context variables:
    /// - `tag_source`: URL identifier for the tag source (e.g., "tags", "performers")
    /// - `tag_display_value`: Original display value of the tag (e.g., "Rust", "Joshua Jay")
    /// - `tag_label`: Singular label for the tag source (e.g., "Tag", "Performer")
    /// - `tag_label_plural`: Plural label for the tag source (e.g., "Tags", "Performers")
    /// - `pages`: Array of page objects with url_path, title, description
    /// - `page_count`: Number of pages with this tag
    /// - `server_mode`: Boolean indicating server vs static mode
    /// - `relative_base`: Path prefix to .mbr assets
    pub fn render_tag(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "tag.html", context_data)
    }

    /// Renders a tag source index showing all tags from a source.
    ///
    /// Context variables:
    /// - `tag_source`: URL identifier for the tag source (e.g., "tags", "performers")
    /// - `tag_label`: Singular label for the tag source (e.g., "Tag", "Performer")
    /// - `tag_label_plural`: Plural label for the tag source (e.g., "Tags", "Performers")
    /// - `tags`: Array of tag objects with url_value, display_value, page_count
    /// - `tag_count`: Total number of unique tags
    /// - `server_mode`: Boolean indicating server vs static mode
    /// - `relative_base`: Path prefix to .mbr assets
    pub fn render_tag_index(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "tag_index.html", context_data)
    }

    /// Renders a media viewer page for video, PDF, or audio content.
    ///
    /// Context variables:
    /// - `media_type`: Type of media ("video", "pdf", "audio")
    /// - `title`: Page title (defaults to filename)
    /// - `media_path`: Path to the media file
    /// - `breadcrumbs`: Navigation breadcrumbs
    /// - `parent_path`: URL to parent directory for back navigation
    /// - `server_mode`: Boolean indicating server vs static mode
    /// - `relative_base`: Path prefix to .mbr assets
    /// - `sidebar_style`: Sidebar navigation style
    /// - `sidebar_max_items`: Maximum items per section in sidebar
    pub fn render_media_viewer(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "media_viewer.html", context_data)
    }

    /// Renders `outside.html`, the page `/.mbr/outside/?path=…` links lead to
    /// (see [`crate::outside_link`]). It takes only the page chrome: the target
    /// is read from the query by `<mbr-outside-link>`, so the one page serves
    /// the server and a static build alike.
    pub fn render_outside_link(
        &self,
        context_data: HashMap<String, serde_json::Value>,
    ) -> Result<String, TemplateError> {
        let tera = self.tera.read();
        Self::render_template_limited(&tera, self.output_limit, "outside.html", context_data)
    }
}

/// Tera `humandate` filter: humanize a date, passing through anything else.
///
/// Strings go through [`humanize_date`], which understands every partial form
/// the contact schema allows (`YYYY-MM-DD`, `YYYY-MM`, `YYYY`, `MM-DD`,
/// `--MM-DD`) and returns unparseable text unchanged. Non-string values
/// (numbers, bools, null, arrays, objects) are returned as-is so the filter
/// never errors — a YAML `born: 1898` arrives as a number and reads fine.
fn humandate_filter(value: Value, _: Kwargs, _: &State) -> Value {
    match value.as_str() {
        Some(text) => Value::from(humanize_date(text)),
        None => value,
    }
}

/// Tera `json_encode`: the value as JSON (`pretty=true` indents it), as in
/// Tera 1. Escaped like any other output; `| safe` it inside a `<script>`
/// only for data whose strings cannot hold `</script>`.
fn json_encode_filter(value: Value, kwargs: Kwargs, _: &State) -> TeraResult<String> {
    let pretty = kwargs.get::<bool>("pretty")?.unwrap_or(false);
    let encoded = if pretty {
        serde_json::to_string_pretty(&value)
    } else {
        serde_json::to_string(&value)
    };
    encoded.map_err(|e| tera::Error::message(format!("Filter `json_encode`: {e}")))
}

/// Tera `slugify`: mbr's own slug, the one heading anchors use
/// ([`crate::markdown::slugify`]), so `{{ heading | slugify }}` links to the
/// heading's `id`.
fn slugify_filter(value: &str, _: Kwargs, _: &State) -> String {
    crate::markdown::slugify(value)
}

/// What Tera 1's `urlencode` left alone besides ASCII letters and digits.
const URLENCODE_KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Tera `urlencode`: percent-encodes everything but ASCII letters, digits
/// and `/-_.~`, as Tera 1 did — for a path or a query value.
fn urlencode_filter(value: &str, _: Kwargs, _: &State) -> String {
    percent_encoding::utf8_percent_encode(value, URLENCODE_KEEP).to_string()
}

/// Builds the `<body>` class list from the `type` and `style` frontmatter keys.
///
/// The OKF `type:` field is folded into `style` rather than surfaced as a new
/// `body_class` variable so repositories that already ship a customized
/// `.mbr/index.html` get the feature without touching their template: the class
/// attribute they render today simply gains the type. The `type` *context*
/// variable is deliberately left exactly as authored — templates gate on its
/// value (`{% if type and type == "person" %}` in `_display_enhancements.html`
/// and `_person_infobox.html`), so handing them a slugified copy would silently
/// stop matching.
///
/// Entries are deduped first-seen, because `type: slides` with `style: slides`
/// is the natural way to write a page that is both and must not emit the class
/// twice. Type leads, styles follow: class order means nothing to CSS, but a
/// fixed one keeps rendered pages byte-stable across runs.
fn body_class_list(frontmatter: &SimpleMetadata) -> String {
    let type_class = frontmatter
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(|raw| collapse_dashes(&crate::markdown::slugify(raw)))
        .filter(|slug| !slug.is_empty());

    type_class
        .into_iter()
        .chain(frontmatter.get("style").into_iter().flat_map(style_classes))
        .unique()
        .join(" ")
}

/// `<body>` class that reserves the daily-note companion's right column
/// (theme.css, "Daily-note Companion"). Set on day notes under
/// `[calendar] companion = "auto"`; see `page_context::companion_docks`.
pub const COMPANION_BODY_CLASS: &str = "mbr-has-companion";

/// Appends [`COMPANION_BODY_CLASS`] when the page context asks for the docked
/// companion (`calendar_companion: true`). Folded into `style` rather than
/// emitted separately for the reason [`body_class_list`] gives: a custom
/// `.mbr/index.html` that renders `{{ style }}` gets the column untouched.
fn with_companion_class(classes: String, companion: Option<&serde_json::Value>) -> String {
    if companion != Some(&serde_json::Value::Bool(true)) {
        return classes;
    }
    if classes.is_empty() {
        COMPANION_BODY_CLASS.to_string()
    } else {
        format!("{classes} {COMPANION_BODY_CLASS}")
    }
}

/// Expands a `style` frontmatter value into individual class names.
///
/// Strings are split on whitespace rather than passed through whole so that
/// `style: "a b"` and `style: [a, b]` reach the deduper as the same two
/// classes. Non-string array elements are ignored; any other value keeps the
/// historical `to_string()` fallback.
fn style_classes(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(s) => split_classes(s),
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .flat_map(split_classes)
            .collect(),
        other => vec![other.to_string()],
    }
}

fn split_classes(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

/// Squeezes runs of `-` out of a slug and trims them from both ends.
///
/// Applied to the type class only, never to `slugify` itself: `slugify` is
/// shared with heading anchors, whose doubled dashes are frozen because they
/// are the live `#anchor` targets of links already written in existing
/// repositories. A body class carries no such history and is free to be the
/// obvious thing, so `type: "Book Review (2024)"` yields `book-review-2024` —
/// what anyone hand-writing the matching CSS selector would guess — rather than
/// the anchor spelling `book-review--2024`.
fn collapse_dashes(slug: &str) -> String {
    slug.split('-').filter(|part| !part.is_empty()).join("-")
}

/// Registers mbr's own Tera filters and functions on `tera`: every engine that
/// renders a built-in template (the page engine here, QuickLook's) calls this,
/// so a partial such as [`CONTACT_CARD_TEMPLATE`] finds what it uses.
///
/// - `humandate` humanizes ISO-ish date strings (see `humanize_date`).
/// - `icon(name=…, size=…)` draws the shared icon set (`icons.rs`), so a
///   template draws the same artwork as the components.
/// - `url(path=…)` writes a site URL for the page being rendered (see
///   [`site_url`]).
/// - `date`/`now()` ([`crate::template_date`]) and `json_encode`,
///   `slugify`, `urlencode`: Tera 1 built-ins Tera 2 no longer ships.
///
/// Every engine must call this before adding templates: Tera 2 refuses a
/// template that calls a filter or function it does not know.
pub fn register_template_helpers(tera: &mut Tera) {
    crate::template_guard::harden(tera);
    tera.register_filter("humandate", humandate_filter);
    tera.register_filter("json_encode", json_encode_filter);
    tera.register_filter("slugify", slugify_filter);
    tera.register_filter("urlencode", urlencode_filter);
    crate::template_date::register(tera);
    tera.register_function("icon", crate::icons::icon_function);
    tera.register_function("url", url_function);
    register_host_head(tera, None);
    register_page_shortcuts(tera, true);
}

/// Registers `page_shortcuts()`, returning `enabled` (see
/// [`Templates::with_page_shortcuts`]). A function, like `host_head()`, so a
/// note's frontmatter cannot shadow it.
fn register_page_shortcuts(tera: &mut Tera, enabled: bool) {
    tera.register_function(PAGE_SHORTCUTS_FUNCTION, move |_: Kwargs, _: &State| {
        Value::from(enabled)
    });
}

/// The Tera function `_head.html` calls for `__MBR_CONFIG__.pageShortcuts`.
pub const PAGE_SHORTCUTS_FUNCTION: &str = "page_shortcuts";

/// Registers `host_head()`, rendering `host_head`'s markup, or nothing for
/// `None` — so every engine has the function and `_head.html` renders the
/// same in a static build, QuickLook or `mbr -o`, which have no host.
///
/// An optional `part` argument picks one piece ([`HostHeadPart`]):
/// `host_head(part="theme")` the theme `<style>`, `host_head(part="extra")`
/// the host's HTML, `host_head()` / `part="all"` both.
fn register_host_head(tera: &mut Tera, host_head: Option<&HostHead>) {
    let host_head: Option<Arc<HostHead>> = host_head.cloned().map(Arc::new);
    tera.register_function(
        HOST_HEAD_FUNCTION,
        move |kwargs: Kwargs, _: &State| -> TeraResult<Value> {
            let part = match kwargs.get::<&str>("part")? {
                None => HostHeadPart::All,
                Some(name) => HostHeadPart::from_name(name).ok_or_else(|| {
                    tera::Error::message(format!(
                        "host_head(): unknown part `{name}` (use \"theme\", \"extra\" or \"all\")"
                    ))
                })?,
            };
            Ok(Value::safe_string(
                host_head.as_deref().map_or("", |head| head.part(part)),
            ))
        },
    );
}

/// The Tera function `_head.html` calls for the host's markup.
pub const HOST_HEAD_FUNCTION: &str = "host_head";

/// The template variable holding a note's lossless frontmatter.
pub const FRONTMATTER_VARIABLE: &str = "frontmatter";

/// The prefix under which every loaded mbr template (a `.mbr/` override, else
/// the compiled-in default) is registered a second time, so a note's own page
/// template can `{% include "/.mbr/_head.html" %}` mbr's partials whatever
/// its siblings are called. No repository file can have such a name: page
/// templates and their siblings are registered by vault path (`/x/y.html`) or
/// bare file name, and a hidden `.mbr` segment never resolves.
pub const MBR_TEMPLATE_PREFIX: &str = "/.mbr/";

/// Registers every template of `tera` a second time as
/// `/.mbr/<name>` ([`MBR_TEMPLATE_PREFIX`]), from the same source: the user's
/// file for the names in `user_loaded`, else the compiled-in default.
///
/// Done once per (re)load rather than per page, so a page template costs only
/// its own clone. Committed only if the whole set registers; otherwise the
/// aliases are dropped with a warning, which leaves every normal page
/// untouched.
fn register_mbr_aliases(tera: &mut Tera, user: &[(String, String)], user_loaded: &[String]) {
    let user_sources: HashMap<&str, &str> = user
        .iter()
        .filter(|(name, _)| user_loaded.contains(name))
        .map(|(name, source)| (name.as_str(), source.as_str()))
        .collect();
    let aliases: Vec<(String, &str)> = tera
        .get_template_names()
        .filter(|name| !name.starts_with(MBR_TEMPLATE_PREFIX))
        .filter_map(|name| {
            let source = user_sources.get(name).copied().or_else(|| {
                DEFAULT_TEMPLATES
                    .iter()
                    .find(|(default, _)| *default == name)
                    .map(|(_, source)| *source)
            })?;
            Some((format!("{MBR_TEMPLATE_PREFIX}{name}"), source))
        })
        .collect();

    if let Err(e) = tera.add_raw_templates(aliases) {
        tracing::warn!(
            "Could not register mbr templates under {MBR_TEMPLATE_PREFIX}: {}. Note page \
             templates cannot include them.",
            error_summary(&e.to_string())
        );
    }
}

/// An error and its sources as one message; a source already part of the
/// message is not repeated. Tera 2's own message is the whole report (the
/// error, then the template excerpt with a caret), which pages show as is.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

/// The [`CostFailureMemo`] key of rendering `template` over a note whose
/// body rendered to `html` with `frontmatter`.
fn cost_memo_key(template: &PageTemplate, html: &str, frontmatter: &SimpleMetadata) -> u64 {
    let frontmatter = serde_json::to_vec(frontmatter).unwrap_or_default();
    let mut parts: Vec<&[u8]> = vec![
        template.path.as_str().as_bytes(),
        template.source.as_bytes(),
        html.as_bytes(),
        &frontmatter,
    ];
    for (name, source) in &template.siblings {
        parts.push(name.as_bytes());
        parts.push(source.as_bytes());
    }
    CostFailureMemo::key(&parts)
}

/// The URL a template should write for `path`, a path relative to the
/// repository root (`/images/logo.png` or `images/logo.png`), on a page whose
/// `relative_root` is `relative_root`: exactly what the idiom
/// `{{ relative_root | default(value="/") | safe }}images/logo.png` writes.
/// On the server and in QuickLook (`None`) that is `/images/logo.png`; in a
/// static build it is relative to the page (`../../images/logo.png`), so a
/// site published under a path prefix still works.
///
/// A URL with a scheme or a host (`https://…`, `//cdn/…`, `mailto:`), a bare
/// `#fragment` or `?query`, and the empty string are returned unchanged.
pub fn site_url(path: &str, relative_root: Option<&str>) -> String {
    if path.is_empty() || path.starts_with(['#', '?']) || crate::url_path::is_external_url(path) {
        return path.to_string();
    }
    format!(
        "{}{}",
        relative_root.unwrap_or("/"),
        path.trim_start_matches('/')
    )
}

/// Tera `url(path="/images/logo.png")`: [`site_url`] for the page being
/// rendered (its `relative_root` context variable: static builds; absent on
/// the server and in QuickLook), HTML-escaped by itself and marked safe, so
/// neither `{{ url(…) }}` nor `{{ url(…) | safe }}` double-escapes it.
fn url_function(kwargs: Kwargs, state: &State) -> TeraResult<Value> {
    let path = kwargs.get::<&str>("path").ok().flatten().ok_or_else(|| {
        tera::Error::message("url() needs a `path` string, e.g. url(path=\"/images/logo.png\")")
    })?;
    let root = state.get::<String>("relative_root").ok().flatten();
    let url = site_url(path, root.as_deref());
    Ok(Value::safe_string(&state.escape(&url)?))
}

/// The compiled-in contact card partial (`_contact_card.html`). Public so
/// QuickLook renders the very same card markup as the server and static builds.
pub const CONTACT_CARD_TEMPLATE: &str = include_str!("../templates/_contact_card.html");

const DEFAULT_TEMPLATES: &[(&str, &str)] = &[
    // Partials (underscore prefix indicates internal-only templates)
    ("_head.html", include_str!("../templates/_head.html")),
    (
        "_head_custom.html",
        include_str!("../templates/_head_custom.html"),
    ),
    (
        "_head_markdown.html",
        include_str!("../templates/_head_markdown.html"),
    ),
    ("_nav.html", include_str!("../templates/_nav.html")),
    (
        "_breadcrumbs.html",
        include_str!("../templates/_breadcrumbs.html"),
    ),
    ("_footer.html", include_str!("../templates/_footer.html")),
    (
        "_footer_custom.html",
        include_str!("../templates/_footer_custom.html"),
    ),
    ("_scripts.html", include_str!("../templates/_scripts.html")),
    // PDF export readiness for templates without `_head.html` (M5).
    (
        "_export_ready.html",
        include_str!("../templates/_export_ready.html"),
    ),
    // Empty link slots a repository overrides instead of copying the partial
    // around them (docs/customization/templates.md).
    (
        "_page_header_links.html",
        include_str!("../templates/_page_header_links.html"),
    ),
    (
        "_page_footer_links.html",
        include_str!("../templates/_page_footer_links.html"),
    ),
    (
        "_browse_footer.html",
        include_str!("../templates/_browse_footer.html"),
    ),
    (
        "_display_enhancements.html",
        include_str!("../templates/_display_enhancements.html"),
    ),
    ("_contact_card.html", CONTACT_CARD_TEMPLATE),
    (
        "_calendar_nav.html",
        include_str!("../templates/_calendar_nav.html"),
    ),
    (
        "_not_found_suggestions.html",
        include_str!("../templates/_not_found_suggestions.html"),
    ),
    // Compat shim for customized `index.html` files written before the card.
    (
        "_person_infobox.html",
        include_str!("../templates/_person_infobox.html"),
    ),
    // Main templates
    ("index.html", include_str!("../templates/index.html")),
    ("section.html", include_str!("../templates/section.html")),
    ("home.html", include_str!("../templates/home.html")),
    ("error.html", include_str!("../templates/error.html")),
    // Tag templates
    ("tag.html", include_str!("../templates/tag.html")),
    (
        "tag_index.html",
        include_str!("../templates/tag_index.html"),
    ),
    // Media viewer template
    (
        "media_viewer.html",
        include_str!("../templates/media_viewer.html"),
    ),
    // Where a link out of the repository leads (`/.mbr/outside/`)
    ("outside.html", include_str!("../templates/outside.html")),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// User templates in `.mbr/` (subfolders included) must actually be
    /// picked up, named by their `/`-separated path relative to `.mbr/`.
    ///
    /// Once a regression guard for a Windows glob bug (a `\`-separated glob
    /// matched nothing and every override was silently ignored); mbr now walks
    /// the folder itself.
    #[test]
    fn test_user_templates_are_loaded_from_mbr_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let mbr_dir = tmp.path().join(".mbr");
        std::fs::create_dir_all(mbr_dir.join("partials")).unwrap();

        // Names deliberately absent from DEFAULT_TEMPLATES, so finding them
        // proves they came from disk rather than the compiled-in fallbacks.
        std::fs::write(mbr_dir.join("zz_custom_page.html"), "<p>custom</p>").unwrap();
        std::fs::write(
            mbr_dir.join("partials").join("zz_nested_page.html"),
            "<p>nested</p>",
        )
        .unwrap();

        let templates = Templates::new(tmp.path(), None).expect("templates should build");
        let tera = templates.tera.read();
        let names: Vec<String> = tera.get_template_names().map(String::from).collect();

        assert!(
            names.iter().any(|n| n == "zz_custom_page.html"),
            "top-level user template should be loaded, got: {names:?}"
        );
        // Asserted by suffix because Tera derives template names from the
        // relative path, whose separator is platform dependent.
        assert!(
            names.iter().any(|n| n.ends_with("zz_nested_page.html")),
            "nested user template should be loaded via `**`, got: {names:?}"
        );
    }

    /// A `.mbr/` folder holding no HTML at all is normal (e.g. only
    /// `config.toml`) and must still produce a working template set from the
    /// compiled-in defaults.
    #[test]
    fn test_templates_fall_back_to_defaults_without_user_html() {
        let tmp = tempfile::tempdir().unwrap();
        let mbr_dir = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr_dir).unwrap();
        std::fs::write(mbr_dir.join("config.toml"), "theme = \"amber\"").unwrap();

        let templates = Templates::new(tmp.path(), None).expect("templates should build");
        let tera = templates.tera.read();

        assert!(
            tera.get_template_names().any(|n| n == "index.html"),
            "built-in defaults should still be registered"
        );
    }

    /// Renders the default `error.html` for `code`, optionally as the
    /// "Downloading" page.
    fn render_default_error(code: u16, downloading: bool) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None).expect("templates should build");
        let mut ctx = HashMap::new();
        crate::page_context::insert_error_keys(&mut ctx, code, "Title", None);
        ctx.insert("sidebar_style".to_string(), serde_json::json!("panel"));
        if downloading {
            ctx.insert("downloading".to_string(), serde_json::json!(true));
            ctx.insert("note_name".to_string(), serde_json::json!("note"));
        }
        templates.render_error(ctx).expect("error page renders")
    }

    /// The 404 page's "where did it go" suggestions are for a missing page
    /// only: a refused (403), failed (500) or downloading (503) page has a
    /// target that exists.
    #[test]
    fn test_error_page_carries_not_found_suggestions_for_404_only() {
        assert!(render_default_error(404, false).contains("<mbr-not-found-suggestions"));
        for code in [403, 500, 503] {
            assert!(
                !render_default_error(code, false).contains("<mbr-not-found-suggestions"),
                "{code}"
            );
        }
        assert!(!render_default_error(503, true).contains("<mbr-not-found-suggestions"));
    }

    /// `_head.html` carries no default of its own for the Concentric threshold
    /// (config.rs owns it): a page whose context lacks the key — every page but
    /// a note's — renders without it rather than with a second copy of 0.7.
    #[test]
    fn test_head_omits_concentric_threshold_unless_supplied() {
        let html = render_default_error(404, false);
        assert!(html.contains(r#"{"__MBR_CONFIG__": {"#), "{html}");
        assert!(
            !html.contains("\"flashcardsConcentricThreshold\":"),
            "{html}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        let mut ctx = HashMap::new();
        crate::page_context::insert_error_keys(&mut ctx, 404, "Title", None);
        ctx.insert("sidebar_style".to_string(), serde_json::json!("panel"));
        ctx.insert(
            "flashcards_concentric_threshold".to_string(),
            serde_json::json!(0.85),
        );
        let html = templates.render_error(ctx).unwrap();
        assert!(
            html.contains("\"flashcardsConcentricThreshold\": 0.85,"),
            "{html}"
        );
    }

    /// A custom `.mbr/error.html` keeps working untouched (no suggestions),
    /// and can opt in by including the partial.
    #[test]
    fn test_custom_error_page_opts_in_to_suggestions() {
        let tmp = tempfile::tempdir().unwrap();
        let mbr_dir = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr_dir).unwrap();
        std::fs::write(mbr_dir.join("error.html"), "<p>custom {{ error_code }}</p>").unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        let mut ctx = HashMap::new();
        crate::page_context::insert_error_keys(&mut ctx, 404, "Not Found", None);
        let html = templates.render_error(ctx.clone()).unwrap();
        assert_eq!(html.trim(), "<p>custom 404</p>");

        std::fs::write(
            mbr_dir.join("error.html"),
            "<p>custom</p>{% if error_code == 404 %}{% include \"_not_found_suggestions.html\" %}{% endif %}",
        )
        .unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        assert!(
            templates
                .render_error(ctx)
                .unwrap()
                .contains("<mbr-not-found-suggestions")
        );
    }

    // ------------------------------------------------------------------
    // Body class list (`type` + `style` frontmatter)
    // ------------------------------------------------------------------

    /// Builds a `SimpleMetadata` from `(key, value)` pairs.
    fn fm(pairs: &[(&str, serde_json::Value)]) -> SimpleMetadata {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn test_body_class_style_string() {
        assert_eq!(
            body_class_list(&fm(&[("style", json!("slides"))])),
            "slides"
        );
    }

    #[test]
    fn test_body_class_style_string_with_spaces() {
        assert_eq!(
            body_class_list(&fm(&[("style", json!("slides other"))])),
            "slides other"
        );
    }

    #[test]
    fn test_body_class_style_array() {
        assert_eq!(
            body_class_list(&fm(&[("style", json!(["slides", "other"]))])),
            "slides other"
        );
        assert_eq!(
            body_class_list(&fm(&[("style", json!(["slides"]))])),
            "slides"
        );
    }

    /// Array elements are themselves split, so the two spellings of the same
    /// class list collapse to the same result — and to the same dedupe keys.
    #[test]
    fn test_body_class_style_array_elements_are_split() {
        assert_eq!(
            body_class_list(&fm(&[("style", json!(["slides other", "third"]))])),
            "slides other third"
        );
    }

    /// Non-string array elements are dropped, matching the historical
    /// `filter_map(as_str)`; other value kinds keep the `to_string()` fallback.
    #[test]
    fn test_body_class_style_non_string_values() {
        assert_eq!(
            body_class_list(&fm(&[("style", json!(["slides", 42, null]))])),
            "slides"
        );
        assert_eq!(body_class_list(&fm(&[("style", json!(null))])), "null");
        assert_eq!(body_class_list(&fm(&[("style", json!(42))])), "42");
    }

    #[test]
    fn test_body_class_style_array_empty() {
        assert_eq!(body_class_list(&fm(&[("style", json!([]))])), "");
    }

    /// The point of the change: `type` alone produces a body class.
    #[test]
    fn test_body_class_type_only() {
        assert_eq!(body_class_list(&fm(&[("type", json!("slides"))])), "slides");
    }

    #[test]
    fn test_body_class_type_is_slugified() {
        assert_eq!(
            body_class_list(&fm(&[("type", json!("Meeting Notes"))])),
            "meeting-notes"
        );
        assert_eq!(
            body_class_list(&fm(&[("type", json!("Field Note!"))])),
            "field-note"
        );
    }

    /// Punctuation *between* words makes `slugify` emit a doubled dash, which
    /// heading anchors are stuck with. The body class is not: `collapse_dashes`
    /// gives the selector the author would actually write.
    #[test]
    fn test_body_class_type_collapses_doubled_dashes() {
        assert_eq!(
            crate::markdown::slugify("Book Review (2024)"),
            "book-review--2024",
            "guards the premise: the shared slugifier really does double here"
        );
        assert_eq!(
            body_class_list(&fm(&[("type", json!("Book Review (2024)"))])),
            "book-review-2024"
        );
        assert_eq!(
            body_class_list(&fm(&[("type", json!("Meeting, Notes"))])),
            "meeting-notes"
        );
    }

    /// Leading and trailing dashes are trimmed, and a type that is nothing but
    /// separators drops out entirely rather than emitting a bare `-`.
    #[test]
    fn test_body_class_type_trims_edge_dashes() {
        assert_eq!(body_class_list(&fm(&[("type", json!("-draft-"))])), "draft");
        assert_eq!(body_class_list(&fm(&[("type", json!("---"))])), "");
    }

    /// Type leads, styles follow.
    #[test]
    fn test_body_class_type_and_style_combined() {
        assert_eq!(
            body_class_list(&fm(&[
                ("style", json!(["wide", "dark"])),
                ("type", json!("person")),
            ])),
            "person wide dark"
        );
    }

    /// Writing a page as both `type: slides` and `style: slides` is natural and
    /// must not emit the class twice.
    #[test]
    fn test_body_class_type_and_style_dedupe() {
        assert_eq!(
            body_class_list(&fm(&[
                ("style", json!("slides")),
                ("type", json!("slides"))
            ])),
            "slides"
        );
        assert_eq!(
            body_class_list(&fm(&[
                ("style", json!("wide slides wide")),
                ("type", json!("slides")),
            ])),
            "slides wide"
        );
    }

    /// A non-string `type` (a list, a number) is not a class name; it is ignored
    /// rather than stringified, so `type: [a, b]` cannot inject markup-ish junk.
    #[test]
    fn test_body_class_non_string_type_ignored() {
        assert_eq!(
            body_class_list(&fm(&[("type", json!(["person", "place"]))])),
            ""
        );
        assert_eq!(body_class_list(&fm(&[("type", json!(42))])), "");
        // A type that slugifies to nothing leaves no empty class behind.
        assert_eq!(body_class_list(&fm(&[("type", json!("!!!"))])), "");
        assert_eq!(
            body_class_list(&fm(&[("type", json!("!!!")), ("style", json!("wide"))])),
            "wide"
        );
    }

    #[test]
    fn test_body_class_neither_field() {
        assert_eq!(body_class_list(&fm(&[("title", json!("Hello"))])), "");
    }

    #[test]
    fn test_humanize_date_full() {
        assert_eq!(humanize_date("1855-10-30"), "October 30, 1855");
        assert_eq!(humanize_date("1902-01-10"), "January 10, 1902");
    }

    #[test]
    fn test_humanize_date_full_strips_leading_zero_day() {
        assert_eq!(humanize_date("1855-10-05"), "October 5, 1855");
        assert_eq!(humanize_date("2000-12-01"), "December 1, 2000");
    }

    #[test]
    fn test_humanize_date_year_month() {
        assert_eq!(humanize_date("1855-10"), "October 1855");
        assert_eq!(humanize_date("1902-01"), "January 1902");
    }

    #[test]
    fn test_humanize_date_year_only_unchanged() {
        assert_eq!(humanize_date("1855"), "1855");
    }

    #[test]
    fn test_humanize_date_invalid_passthrough() {
        // Out-of-range month/day, partials, prose, and already-formatted strings
        // all pass through unchanged.
        assert_eq!(humanize_date("2020-13-40"), "2020-13-40");
        assert_eq!(humanize_date("2020-00-10"), "2020-00-10");
        assert_eq!(humanize_date("2020-02-32"), "2020-02-32");
        assert_eq!(humanize_date("circa 1855"), "circa 1855");
        assert_eq!(humanize_date("October 30, 1855"), "October 30, 1855");
        assert_eq!(humanize_date("1855-1-1"), "1855-1-1"); // not zero-padded
        assert_eq!(humanize_date("55-10-30"), "55-10-30"); // 2-digit year
        assert_eq!(humanize_date(""), "");
    }

    /// Renders `source` with every mbr helper registered, `value` as `v`.
    fn render_with_helpers(source: &str, value: serde_json::Value) -> TeraResult<String> {
        let mut tera = Tera::default();
        register_template_helpers(&mut tera);
        tera.add_raw_template("t.html", source)?;
        let mut ctx = Context::new();
        ctx.insert("v", &value);
        tera.render("t.html", &ctx)
    }

    #[test]
    fn test_humandate_filter_string_and_passthrough() {
        let out = |v| render_with_helpers("{{ v | humandate }}", v).unwrap();
        assert_eq!(out(json!("1855-10-30")), "October 30, 1855");
        // Non-string values pass through unchanged.
        assert_eq!(out(json!(1855)), "1855");
        assert_eq!(out(json!(null)), "");
    }

    #[test]
    fn test_json_encode_filter_matches_tera_1() {
        let value = json!({"a": [1, "x</script>"], "b": null});
        assert_eq!(
            render_with_helpers("{{ v | json_encode | safe }}", value.clone()).unwrap(),
            r#"{"a":[1,"x</script>"],"b":null}"#
        );
        // Escaped like any output unless marked safe.
        assert!(
            render_with_helpers("{{ v | json_encode }}", value.clone())
                .unwrap()
                .starts_with("{&quot;a&quot;")
        );
        let pretty =
            render_with_helpers("{{ v | json_encode(pretty=true) | safe }}", value).unwrap();
        assert!(pretty.contains("\n  \"a\": ["), "{pretty}");
    }

    #[test]
    fn test_slugify_filter_is_the_heading_anchor_slug() {
        let heading = "Hello, World! Ünïcode";
        assert_eq!(
            render_with_helpers("{{ v | slugify }}", json!(heading)).unwrap(),
            crate::markdown::slugify(heading)
        );
    }

    #[test]
    fn test_urlencode_filter_keeps_tera_1_safe_set() {
        assert_eq!(
            render_with_helpers("{{ v | urlencode }}", json!("a b/c-d_e.f~g?h=i&j é")).unwrap(),
            "a%20b/c-d_e.f~g%3Fh%3Di%26j%20%C3%A9"
        );
    }

    // ------------------------------------------------------------------
    // Script-context escaping (`<script>` payloads in _head_markdown.html)
    // ------------------------------------------------------------------

    /// Renders a markdown page through the real Tera pipeline with the
    /// compiled-in default templates.
    ///
    /// Only the page "chrome" keys the default templates require unconditionally
    /// are defaulted in; everything the assertions care about comes from the
    /// caller.
    fn render_page(
        frontmatter: SimpleMetadata,
        extra_context: HashMap<String, serde_json::Value>,
    ) -> String {
        let mut context = HashMap::from([("sidebar_style".to_string(), json!("auto"))]);
        context.extend(extra_context);

        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None).expect("templates should build");
        templates
            .render_markdown("<p>body</p>", frontmatter, context)
            .expect("page should render")
    }

    /// Extracts the JSON text of `field` in the head's `data-mbr-globals`
    /// block, e.g. `js_value(html, "\"filePath\": ")`.
    ///
    /// Line-based, which is sound because JSON never contains a raw newline —
    /// and is itself part of the regression guard: the old hand-built
    /// `window.headings` literal spanned several lines.
    fn js_value<'a>(html: &'a str, prefix: &str) -> &'a str {
        html.lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
            .unwrap_or_else(|| panic!("no line starting with {prefix:?} in:\n{html}"))
            .trim_end()
            .trim_end_matches([',', ';'])
    }

    /// Parses a script payload, proving it is syntactically valid data rather
    /// than something that merely happens to look right.
    fn parse_js_value(html: &str, prefix: &str) -> serde_json::Value {
        let raw = js_value(html, prefix);
        serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("{prefix:?} payload is not parseable ({e}): {raw}"))
    }

    #[test]
    fn test_escape_json_for_script_neutralizes_markup_characters() {
        let escaped = escape_json_for_script(r#"{"title":"a </script> & <b>"}"#);
        assert!(
            !escaped.contains("</script>"),
            "script terminator must not survive: {escaped}"
        );
        assert!(
            escaped.contains("\\u003c"),
            "`<` must be escaped: {escaped}"
        );
        assert!(
            escaped.contains("\\u003e"),
            "`>` must be escaped: {escaped}"
        );
        assert!(
            escaped.contains("\\u0026"),
            "`&` must be escaped: {escaped}"
        );
    }

    #[test]
    fn test_escape_json_for_script_preserves_decoded_value() {
        // `\uXXXX` is an ordinary JSON escape, so the payload is unchanged as
        // data — only inert as markup.
        let original = json!({"title": "a </script> & <b> \\ \" done"});
        let escaped = escape_json_for_script(&serde_json::to_string(&original).unwrap());
        let round_tripped: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(round_tripped, original);
    }

    proptest::proptest! {
        /// Two invariants that together define the helper: the output can never
        /// carry markup-significant characters, and it always decodes back to
        /// the exact input value.
        #[test]
        fn prop_escape_json_for_script_is_inert_and_lossless(
            key in "\\PC*",
            value in "\\PC*",
        ) {
            let original = json!({ key: value });
            let escaped = escape_json_for_script(&serde_json::to_string(&original).unwrap());

            proptest::prop_assert!(
                !escaped.contains(['<', '>', '&']),
                "escaped payload must contain no markup characters: {escaped}"
            );
            let round_tripped: serde_json::Value = serde_json::from_str(&escaped).unwrap();
            proptest::prop_assert_eq!(round_tripped, original);
        }
    }

    /// A frontmatter value containing `</script>` used to terminate the inline
    /// script block, silently dropping `window.frontmatter`, `window.headings`
    /// and `window.extendedMeta`.
    #[test]
    fn test_frontmatter_json_cannot_break_out_of_script_block() {
        let frontmatter = SimpleMetadata::from([
            (
                "title".to_string(),
                json!("Avoiding </script> in templates"),
            ),
            ("note".to_string(), json!("<img src=x onerror=alert(1)>")),
        ]);
        let html = render_page(frontmatter, HashMap::new());

        let payload = js_value(&html, "\"frontmatter\": ");
        assert!(
            !payload.contains("</script>"),
            "frontmatter payload must not contain a raw script terminator: {payload}"
        );
        assert!(
            payload.contains("\\u003c/script\\u003e"),
            "expected the escaped terminator in: {payload}"
        );
        assert!(
            !payload.contains("<img"),
            "raw markup must not survive into the script: {payload}"
        );

        // Still valid data with the original values intact.
        let parsed = parse_js_value(&html, "\"frontmatter\": ");
        assert_eq!(parsed["title"], json!("Avoiding </script> in templates"));
        assert_eq!(parsed["note"], json!("<img src=x onerror=alert(1)>"));
    }

    /// `| safe` on `title` let a frontmatter title emit live markup and
    /// mangled every benign `&`; the explicit `| escape` on the neighboring
    /// `<meta>` double-escaped because Tera autoescape runs after filters.
    #[test]
    fn test_title_is_html_escaped_exactly_once() {
        let html = render_page(
            SimpleMetadata::from([("title".to_string(), json!("Tips & Tricks"))]),
            HashMap::new(),
        );
        assert!(
            html.contains("<title>Tips &amp; Tricks</title>"),
            "title should be escaped exactly once, got:\n{html}"
        );
        assert!(
            !html.contains("&amp;amp;"),
            "no value should be double-escaped, got:\n{html}"
        );
    }

    #[test]
    fn test_title_markup_is_not_emitted_live() {
        let html = render_page(
            SimpleMetadata::from([(
                "title".to_string(),
                json!("</title><img src=x onerror=alert(1)>"),
            )]),
            HashMap::new(),
        );
        assert!(
            !html.contains("<img src=x"),
            "a frontmatter title must never produce live markup, got:\n{html}"
        );
        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "title should render as escaped text, got:\n{html}"
        );
    }

    /// `"` and `\` are legal in filenames, and the head script used to splice
    /// the raw path into a JS string literal — a syntax error that killed the
    /// whole block.
    #[test]
    fn test_file_path_and_sibling_urls_are_json_serialized() {
        let file_path = r#"docs/He said "hi" \ again.md"#;
        let extra = HashMap::from([
            ("file_path".to_string(), json!(file_path)),
            (
                "prev_page".to_string(),
                json!({"url": r#"/a"b\c/"#, "title": r#"A "quoted" & <angled> title"#}),
            ),
            (
                "next_page".to_string(),
                json!({"url": "/plain/", "title": "Plain"}),
            ),
        ]);
        let html = render_page(SimpleMetadata::new(), extra);

        assert_eq!(parse_js_value(&html, "\"filePath\": "), json!(file_path));

        let prev = parse_js_value(&html, "\"prevPage\": ");
        assert_eq!(prev["url"], json!(r#"/a"b\c/"#));
        assert_eq!(prev["title"], json!(r#"A "quoted" & <angled> title"#));

        let next = parse_js_value(&html, "\"nextPage\": ");
        assert_eq!(next["url"], json!("/plain/"));
        assert_eq!(next["title"], json!("Plain"));
    }

    /// The GUI's absolute note location reaches the page as script-safe JSON,
    /// even for a path holding quotes or a script terminator.
    #[test]
    fn test_file_location_is_json_serialized() {
        let location = json!({"path": r#"/Users/me/My "notes"/</script>.md"#, "reveal": true});
        let extra = HashMap::from([("file_location".to_string(), location.clone())]);
        let html = render_page(SimpleMetadata::new(), extra);

        assert_eq!(parse_js_value(&html, "\"fileLocation\": "), location);
        assert!(!js_value(&html, "\"fileLocation\": ").contains("</script>"));
    }

    /// Headings were emitted as a hand-built multi-line JS literal with
    /// `| escape`, so `&` arrived at the frontend as `&amp;` and a `"` in a
    /// heading broke the script.
    #[test]
    fn test_headings_are_json_serialized() {
        let extra = HashMap::from([(
            "headings".to_string(),
            json!([
                {"level": 2, "id": "q-and-a", "text": r#"Q & A: "the ' quote" </script>"#},
                {"level": 3, "id": "plain", "text": "Plain"},
            ]),
        )]);
        let html = render_page(SimpleMetadata::new(), extra);

        let headings = parse_js_value(&html, "\"headings\": ");
        assert_eq!(headings[0]["level"], json!(2));
        assert_eq!(headings[0]["id"], json!("q-and-a"));
        assert_eq!(
            headings[0]["text"],
            json!(r#"Q & A: "the ' quote" </script>"#),
            "heading text must round-trip verbatim, not HTML-entity encoded"
        );
        assert_eq!(headings[1]["text"], json!("Plain"));
        assert!(
            !js_value(&html, "\"headings\": ").contains("</script>"),
            "heading text must not terminate the script block"
        );
    }

    /// Callers that supply no page metadata (CLI stdout mode) must still emit
    /// the exact `window.*` shape the frontend expects.
    #[test]
    fn test_script_payload_defaults_without_extra_context() {
        let html = render_page(SimpleMetadata::new(), HashMap::new());
        assert_eq!(parse_js_value(&html, "\"headings\": "), json!([]));
        assert_eq!(parse_js_value(&html, "\"filePath\": "), json!(""));
        assert_eq!(parse_js_value(&html, "\"fileLocation\": "), json!(null));
        assert!(!html.contains("\"prevPage\":"));
        assert!(!html.contains("\"nextPage\":"));
        // Numeric fields keep their unquoted-key literal form.
        assert!(html.contains("\"fleschReadingEase\": null"));
        assert!(html.contains("\"wordCount\": 0"));
    }

    // ------------------------------------------------------------------
    // Per-file user template loading
    // ------------------------------------------------------------------

    /// A set of templates is added as one unit, so a single malformed file
    /// would discard *every* `.mbr/` override; the per-file fallback keeps the
    /// good ones.
    #[test]
    fn test_malformed_user_template_falls_back_to_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let mbr_dir = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr_dir).unwrap();

        // A valid override of a built-in partial...
        std::fs::write(mbr_dir.join("_nav.html"), "<nav>ZZ_CUSTOM_NAV</nav>").unwrap();
        // ...next to a file with an unclosed `{% if %}`.
        std::fs::write(
            mbr_dir.join("index.html"),
            "{% if broken %}<p>ZZ_BROKEN</p>",
        )
        .unwrap();

        let templates = Templates::new(tmp.path(), None)
            .expect("a malformed user template must not fail construction");
        let html = templates
            .render_markdown(
                "<p>body</p>",
                SimpleMetadata::new(),
                HashMap::from([("sidebar_style".to_string(), json!("auto"))]),
            )
            .expect("index.html should render from the built-in default");

        assert!(
            html.contains("ZZ_CUSTOM_NAV"),
            "the valid override must survive its malformed sibling, got:\n{html}"
        );
        assert!(
            html.contains("<mbr-nav></mbr-nav>"),
            "the built-in index.html should be used for the malformed override, got:\n{html}"
        );
        assert!(
            !html.contains("ZZ_BROKEN"),
            "the malformed template must not be loaded, got:\n{html}"
        );
    }

    /// A user template that `{% extends %}` another must load regardless of
    /// which file the per-file loader reaches first.
    #[test]
    fn test_per_file_loading_resolves_inheritance_regardless_of_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // `child.html` sorts before `zz_base.html`, so it is attempted first.
        std::fs::write(dir.join("child.html"), "{% extends \"zz_base.html\" %}").unwrap();
        std::fs::write(dir.join("zz_base.html"), "ZZ_BASE_OUTPUT").unwrap();
        std::fs::write(dir.join("busted.html"), "{% if never_closed %}oops").unwrap();

        let mut tera = crate::template_guard::new_engine();
        let (loaded, failed) = add_templates_per_file(&mut tera, collect_user_templates(dir));

        assert_eq!(loaded, ["zz_base.html", "child.html"]);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, "busted.html");

        assert_eq!(
            tera.render("child.html", &Context::new()).unwrap(),
            "ZZ_BASE_OUTPUT"
        );
        assert!(
            !tera.contains_template("busted.html"),
            "the malformed template should be skipped"
        );
    }

    // ------------------------------------------------------------------
    // Rendered `<body>` class attribute
    // ------------------------------------------------------------------

    /// Extracts the rendered `<body ...>` tag.
    fn body_tag(html: &str) -> &str {
        html.lines()
            .map(str::trim)
            .find(|line| line.starts_with("<body"))
            .unwrap_or_else(|| panic!("no <body> tag in:\n{html}"))
    }

    #[test]
    fn test_rendered_body_class_from_type_alone() {
        let html = render_page(
            SimpleMetadata::from([("type".to_string(), json!("slides"))]),
            HashMap::new(),
        );
        assert_eq!(body_tag(&html), r#"<body class="slides">"#);
    }

    #[test]
    fn test_rendered_body_class_from_type_and_style() {
        let html = render_page(
            SimpleMetadata::from([
                ("type".to_string(), json!("Meeting Notes")),
                ("style".to_string(), json!(["wide", "dark"])),
            ]),
            HashMap::new(),
        );
        assert_eq!(body_tag(&html), r#"<body class="meeting-notes wide dark">"#);
    }

    /// Arrays used to render as `[a, b]` and were patched up by a `replace`
    /// filter in `index.html`; the builder now hands the template a plain
    /// space-separated string, so no bracket may reach the attribute.
    #[test]
    fn test_rendered_body_class_from_style_array_has_no_brackets() {
        let html = render_page(
            SimpleMetadata::from([("style".to_string(), json!(["slides", "other"]))]),
            HashMap::new(),
        );
        assert_eq!(body_tag(&html), r#"<body class="slides other">"#);
    }

    #[test]
    fn test_rendered_body_class_gains_the_companion_on_request() {
        let html = render_page(
            SimpleMetadata::from([("type".to_string(), json!("daily"))]),
            HashMap::from([("calendar_companion".to_string(), json!(true))]),
        );
        assert_eq!(body_tag(&html), r#"<body class="daily mbr-has-companion">"#);

        let html = render_page(
            SimpleMetadata::new(),
            HashMap::from([("calendar_companion".to_string(), json!(true))]),
        );
        assert_eq!(body_tag(&html), r#"<body class="mbr-has-companion">"#);

        let html = render_page(
            SimpleMetadata::new(),
            HashMap::from([("calendar_companion".to_string(), json!(false))]),
        );
        assert_eq!(body_tag(&html), "<body>");
    }

    #[test]
    fn test_rendered_body_has_no_class_without_type_or_style() {
        let html = render_page(SimpleMetadata::new(), HashMap::new());
        assert_eq!(body_tag(&html), "<body>");
    }

    /// The `type` context variable must survive untouched: templates gate on
    /// `{% if type and type == "person" %}`, so folding a slug into it (or
    /// dropping it in favor of the body class) silently disables the person
    /// infobox and the genealogy element.
    #[test]
    fn test_type_context_variable_is_passed_through_unmodified() {
        let html = render_page(
            SimpleMetadata::from([
                ("type".to_string(), json!("person")),
                ("title".to_string(), json!("Ada Lovelace")),
                ("born".to_string(), json!("1815-12-10")),
            ]),
            HashMap::new(),
        );

        assert!(
            html.contains("<mbr-genealogy></mbr-genealogy>"),
            "genealogy element should render for `type: person`, got:\n{html}"
        );
        // …and the same value still reaches the body class.
        assert_eq!(body_tag(&html), r#"<body class="person">"#);
        assert_eq!(
            parse_js_value(&html, "\"frontmatter\": ")["type"],
            json!("person"),
            "frontmatter payload should carry the authored type"
        );
    }

    /// Renders a page from a real markdown file, so the frontmatter goes
    /// through the same simplifier the server and the build use.
    fn render_parsed(frontmatter: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("note.md");
        std::fs::write(&file, format!("---\n{frontmatter}---\nBody.\n")).unwrap();
        let parsed = crate::markdown::parse(&file).unwrap();
        render_page(parsed.frontmatter, HashMap::new())
    }

    /// `Type: person` gets the contact card (it reads keys case-insensitively),
    /// so every other gate has to see it too: the genealogy trigger, the body
    /// class and the `type` the page's scripts read.
    #[test]
    fn test_type_key_in_any_case_gates_like_lowercase_type() {
        let html = render_parsed("Type: person\nTitle: Ada\n");
        assert!(html.contains("<mbr-genealogy></mbr-genealogy>"), "{html}");
        assert_eq!(body_tag(&html), r#"<body class="person">"#);
        let fm = parse_js_value(&html, "\"frontmatter\": ");
        assert_eq!(fm["type"], json!("person"));
        assert!(fm.get("Type").is_none(), "one spelling only: {fm}");
        // Only the keys the contact hook owns are canonicalized.
        assert_eq!(fm["Title"], json!("Ada"));
    }

    /// Whitespace around `type` must gate every feature the same way: the
    /// contact card and the implied company edge already trim, so the
    /// templates' exact `type == "person"` has to see the trimmed value too.
    #[test]
    fn test_type_with_surrounding_whitespace_gates_like_the_trimmed_value() {
        let html = render_parsed("type: \" person\"\n");
        assert!(html.contains("<mbr-genealogy></mbr-genealogy>"), "{html}");
        assert!(
            html.contains("components/mbr-genealogy.min.js"),
            "prefetch: {html}"
        );
        assert_eq!(body_tag(&html), r#"<body class="person">"#);
        assert_eq!(
            parse_js_value(&html, "\"frontmatter\": ")["type"],
            json!("person")
        );

        let html = render_parsed("type: \"Meeting Notes \"\n");
        assert_eq!(body_tag(&html), r#"<body class="meeting-notes">"#);
        assert_eq!(
            parse_js_value(&html, "\"frontmatter\": ")["type"],
            json!("Meeting Notes")
        );

        let html = render_parsed("type: \"flashcard \"\n");
        assert_eq!(body_tag(&html), r#"<body class="flashcard">"#);

        let html = render_parsed("type: \"   \"\n");
        assert_eq!(body_tag(&html), "<body>");
        assert!(
            parse_js_value(&html, "\"frontmatter\": ")
                .get("type")
                .is_none()
        );
    }

    // ------------------------------------------------------------------
    // Contact card
    // ------------------------------------------------------------------

    /// Renders a page the way the server does for a contact note: simplified
    /// frontmatter plus the `contact` context built from the raw YAML.
    fn render_contact(yaml: &str, extra: &[(&str, serde_json::Value)]) -> String {
        render_contact_with(None, yaml, extra)
    }

    fn render_contact_with(
        user_index: Option<&str>,
        yaml: &str,
        extra: &[(&str, serde_json::Value)],
    ) -> String {
        render_contact_full(
            user_index,
            yaml,
            extra,
            &[],
            &crate::page_context::UrlMode::Absolute,
        )
    }

    fn render_contact_full(
        user_index: Option<&str>,
        yaml: &str,
        extra: &[(&str, serde_json::Value)],
        relationships: &[crate::relationships::ResolvedRelationship],
        url_mode: &crate::page_context::UrlMode,
    ) -> String {
        let doc = yaml_rust2::YamlLoader::load_from_str(yaml)
            .unwrap()
            .remove(0);
        let mut frontmatter = SimpleMetadata::new();
        for key in ["type", "title"] {
            if let Some(v) = doc[key].as_str() {
                frontmatter.insert(key.to_string(), json!(v));
            }
        }
        let mut context: HashMap<String, serde_json::Value> = HashMap::from([
            ("sidebar_style".to_string(), json!("auto")),
            ("has_h1".to_string(), json!(false)),
        ]);
        context.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        let backlinks = context
            .remove("contact_backlinks")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        crate::page_context::insert_contact(
            &mut context,
            crate::contact::Contact::from_yaml(&doc),
            relationships,
            &crate::relationships::RelationTypeRegistry::from_types(
                &crate::config::default_relationship_types(),
            ),
            backlinks,
            url_mode,
        );

        let tmp = tempfile::tempdir().unwrap();
        if let Some(index) = user_index {
            std::fs::create_dir_all(tmp.path().join(".mbr")).unwrap();
            std::fs::write(tmp.path().join(".mbr/index.html"), index).unwrap();
        }
        Templates::new(tmp.path(), None)
            .unwrap()
            .render_markdown("<p>body</p>", frontmatter, context)
            .expect("page should render")
    }

    const JANE: &str = concat!(
        "type: person\n",
        "title: Jane Doe\n",
        "job_title: VP Marketing\n",
        "department: Marketing\n",
        "company: Acme\n",
        "gender: Female\n",
        "aliases: [Mare, {maiden_name: Mary Smith}]\n",
        "phones:\n  - mobile: \"+1 (303) 555-0100 ext. 12\"\n",
        "emails: {work: jane@abc.example}\n",
        "urls:\n  homepage: https://jane.example\n  evil: \"javascript:alert(1)\"\n",
        "social: {twitter: \"@jdoe\"}\n",
        "addresses: {home: {street: 52 Rue Bonsergent, city: Paris, country: France}}\n",
        "born: 1927-03-19\n",
        "born_place: Boulder, CO\n",
        "dates: {anniversary: 06-10}\n",
    );

    #[test]
    fn test_contact_card_is_the_page_header() {
        let html = render_contact(JANE, &[]);
        assert!(html.contains(
            r#"<header class="mbr-contact-card" data-kind="person" data-gender="female">"#
        ));
        assert_eq!(html.matches("<h1").count(), 1, "one headline:\n{html}");
        assert!(html.contains(r#"<h1 class="mbr-contact-card-name">Jane Doe</h1>"#));
        assert!(html.contains("<span>VP Marketing</span><span>Marketing</span><span>Acme</span>"));
        assert!(html.contains("<span>aka Mare</span><span>née Mary Smith</span>"));
        // The default avatar, since there is no image.
        assert!(html.contains("mbr-contact-card-avatar-default"));
        // Card first, then the notes.
        assert!(html.find("mbr-contact-card").unwrap() < html.find("<p>body</p>").unwrap());
    }

    #[test]
    fn test_contact_card_links_are_allowlisted() {
        let html = render_contact(JANE, &[]);
        assert!(
            html.contains(r#"<a href="tel:+13035550100;ext=12">+1 (303) 555-0100 ext. 12</a>"#),
            "{html}"
        );
        assert!(html.contains(r#"<a href="mailto:jane@abc.example">jane@abc.example</a>"#));
        assert!(
            html.contains(r#"rel="noopener noreferrer">https://jane.example</a>"#),
            "{html}"
        );
        assert!(
            !html.contains(r#"href="javascript"#),
            "javascript: must never be a link"
        );
        assert!(html.contains("<span>javascript:alert(1)</span>"));
        assert!(html.contains("<span>@jdoe</span>"), "a handle stays text");
    }

    #[test]
    fn test_contact_card_address_and_dates() {
        let html = render_contact(JANE, &[]);
        assert!(html.contains("<address>52 Rue Bonsergent<br />Paris<br />France</address>"));
        assert!(html.contains(r#"<time datetime="1927-03-19">March 19, 1927</time><span class="mbr-contact-card-place">Boulder, CO</span>"#), "{html}");
        assert!(html.contains(r#"<time datetime="06-10">June 10</time>"#));
    }

    #[test]
    fn test_contact_card_yields_headline_to_an_authored_h1() {
        let html = render_contact(JANE, &[("has_h1", json!(true))]);
        assert!(!html.contains("mbr-contact-card-name"), "{html}");
        assert!(html.contains("mbr-contact-card"));
    }

    #[test]
    fn test_contact_card_backlink_chip_states() {
        let known = render_contact(JANE, &[("contact_backlinks", json!(3))]);
        assert!(known.contains(r#"<mbr-contact-backlinks count="3"><button type="button" class="mbr-contact-card-chip">Linked from 3 notes</button></mbr-contact-backlinks>"#));
        let one = render_contact(JANE, &[("contact_backlinks", json!(1))]);
        assert!(one.contains("Linked from 1 note</button>"));
        let none = render_contact(JANE, &[("contact_backlinks", json!(0))]);
        assert!(!none.contains("mbr-contact-backlinks"));
        let unknown = render_contact(JANE, &[]);
        assert!(unknown.contains("<mbr-contact-backlinks></mbr-contact-backlinks>"));
    }

    #[test]
    fn test_contact_card_relationships_section() {
        use crate::relationships::{Direction, ResolvedRelationship};
        let edge =
            |predicate: &str, name: &str, url: &str, label: Option<&str>| ResolvedRelationship {
                rel_type: predicate.into(),
                predicate: predicate.into(),
                neighbor: url.into(),
                neighbor_title: name.into(),
                neighbor_raw: name.into(),
                resolved: !url.is_empty(),
                direction: Direction::Outgoing,
                label: label.map(str::to_string),
                attributes: Default::default(),
                derived: true,
                implied: false,
            };
        let rels = [
            edge("child", "George", "/people/george/", None),
            edge("child", "<b>Mary</b>", "", Some("adopted")),
            edge("spouse", "Jane", "/people/jane/", None),
        ];
        let html = render_contact_full(
            None,
            JANE,
            &[],
            &rels,
            &crate::page_context::UrlMode::Absolute,
        );
        assert!(
            html.contains(r#"<section class="mbr-contact-card-section mbr-contact-card-relationships" aria-label="Relationships"><p class="mbr-contact-card-section-title">Relationships</p>"#),
            "{html}"
        );
        assert!(html.contains(concat!(
            r#"<li data-predicate="child"><span class="mbr-contact-card-label">Children</span>"#,
            r#"<span class="mbr-contact-card-relation"><a href="/people/george/">George</a></span>"#,
            r#"<span class="mbr-contact-card-relation"><span>&lt;b&gt;Mary&lt;/b&gt;</span> <span class="mbr-contact-card-relation-note">adopted</span></span></li>"#,
        )), "{html}");
        assert!(html.contains(r#"<span class="mbr-contact-card-label">Spouse</span>"#));
        assert!(
            !html.contains("<dl"),
            "theme.css turns `main dl` into a FAQ"
        );

        // Static builds get page-relative neighbour URLs.
        let html = render_contact_full(
            None,
            JANE,
            &[],
            &rels,
            &crate::page_context::UrlMode::RelativeToDepth(2),
        );
        assert!(
            html.contains(r#"<a href="../../people/george/">George</a>"#),
            "{html}"
        );

        // No relationships, no section.
        assert!(!render_contact(JANE, &[]).contains("mbr-contact-card-relationships"));
    }

    #[test]
    fn test_contact_card_escapes_frontmatter() {
        let html = render_contact(
            "type: person\ntitle: \"<script>x()</script>\"\njob_title: \"<b>boss</b>\"\n",
            &[],
        );
        assert!(!html.contains("<script>x()"));
        assert!(!html.contains("<b>boss</b>"));
    }

    #[test]
    fn test_contact_card_organization_and_name_parts() {
        let org = render_contact("type: organization\ncompany: Acme Corp\n", &[]);
        assert!(org.contains(r#"data-kind="organization""#));
        assert!(org.contains(r#"<h1 class="mbr-contact-card-name">Acme Corp</h1>"#));
        assert!(org.contains("<mbr-genealogy></mbr-genealogy>"));

        let parts = render_contact("type: person\nfirst_name: Ada\nlast_name: Lovelace\n", &[]);
        assert!(parts.contains(r#"<h1 class="mbr-contact-card-name">Ada Lovelace</h1>"#));
    }

    #[test]
    fn test_non_contact_pages_get_no_card() {
        let html = render_contact("type: event\ntitle: Party\n", &[]);
        assert!(!html.contains("mbr-contact-card"));
        assert!(html.contains("<h1>Party</h1>"));
    }

    /// A customized `index.html` written against the old infobox keeps its
    /// own generated `<h1>` and gets the card — once, without a second name.
    #[test]
    fn test_legacy_index_including_person_infobox_gets_the_card_once() {
        let legacy = concat!(
            "<html><body><main>",
            "{% if title and not has_h1 %}<h1>{{ title }}</h1>{% endif %}",
            "{% include \"_person_infobox.html\" %}{{ markdown | safe }}",
            "</main></body></html>",
        );
        let html = render_contact_with(Some(legacy), JANE, &[]);
        assert_eq!(html.matches("<h1").count(), 1, "{html}");
        assert!(html.contains("<h1>Jane Doe</h1>"));
        assert!(html.contains("mbr-contact-card"));
        assert!(html.contains("tel:+13035550100"));
    }

    // ------------------------------------------------------------------
    // Link partials: _page_header_links / _page_footer_links / _browse_footer
    // ------------------------------------------------------------------

    /// The three link partials, each with a marker an override writes.
    const LINK_OVERRIDES: [(&str, &str); 3] = [
        (
            "_page_header_links.html",
            r#"<li><a href="https://example.com/zz-header" aria-label="ZZ header">H</a></li>"#,
        ),
        (
            "_page_footer_links.html",
            r#"<li><a href="https://example.com/zz-footer">ZZ footer</a></li>"#,
        ),
        (
            "_browse_footer.html",
            r#"<a href="https://example.com/zz-browse">ZZ browse</a>"#,
        ),
    ];

    /// Every page template that carries the header, a page footer or a sidebar,
    /// rendered with `sidebar_style`, from a repository whose `.mbr/` holds
    /// `overrides`. Returns `(template, html)` pairs.
    fn render_link_pages(
        overrides: &[(&str, &str)],
        sidebar_style: &str,
    ) -> Vec<(&'static str, String)> {
        render_link_pages_with(overrides, sidebar_style, &[])
    }

    /// [`render_link_pages`] with `extra` added to every page's context.
    fn render_link_pages_with(
        overrides: &[(&str, &str)],
        sidebar_style: &str,
        extra: &[(&str, serde_json::Value)],
    ) -> Vec<(&'static str, String)> {
        let tmp = tempfile::tempdir().unwrap();
        let mbr_dir = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr_dir).unwrap();
        overrides
            .iter()
            .for_each(|(name, body)| std::fs::write(mbr_dir.join(name), body).unwrap());
        let templates = Templates::new(tmp.path(), None).expect("templates should build");

        let base = HashMap::from([
            ("sidebar_style".to_string(), json!(sidebar_style)),
            ("parent_path".to_string(), json!("/")),
            ("tag_source".to_string(), json!("tags")),
            ("tag_label".to_string(), json!("Tag")),
            ("tag_label_plural".to_string(), json!("Tags")),
            ("tag_display_value".to_string(), json!("rust")),
            ("tag_count".to_string(), json!(0)),
            ("page_count".to_string(), json!(0)),
            ("tags".to_string(), json!([])),
            ("pages".to_string(), json!([])),
            ("media_type".to_string(), json!("video")),
        ]);
        let base: HashMap<String, serde_json::Value> = base
            .into_iter()
            .chain(extra.iter().map(|(k, v)| (k.to_string(), v.clone())))
            .collect();
        let markdown = templates
            .render_markdown("<p>body</p>", SimpleMetadata::new(), base.clone())
            .expect("index.html should render");
        let render = |name: &str| {
            Templates::render_template_with_tera(&templates.tera.read(), name, base.clone())
                .unwrap_or_else(|e| panic!("{name} should render: {e:?}"))
        };
        vec![
            ("index.html", markdown),
            ("section.html", render("section.html")),
            ("home.html", render("home.html")),
            ("tag.html", render("tag.html")),
            ("tag_index.html", render("tag_index.html")),
            ("media_viewer.html", render("media_viewer.html")),
        ]
    }

    /// The text strictly between the first `start` and the next `end` after it.
    fn between<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
        let from = html
            .find(start)
            .unwrap_or_else(|| panic!("no {start:?} in:\n{html}"))
            + start.len();
        let len = html[from..]
            .find(end)
            .unwrap_or_else(|| panic!("no {end:?} after {start:?} in:\n{html}"));
        &html[from..from + len]
    }

    #[test]
    fn test_link_partials_default_to_nothing_visible() {
        for style in ["auto", "single"] {
            for (template, html) in render_link_pages(&[], style) {
                let header_tail = between(&html, "<mbr-search></mbr-search></li>", "</ul>");
                assert_eq!(
                    header_tail.trim(),
                    "",
                    "{template} ({style}): default header links must add nothing (Tera comments only)"
                );
                let footer = between(
                    &html,
                    r#"<nav class="mbr-footer-links" aria-label="Footer links"><ul>"#,
                    "</ul></nav>",
                );
                assert_eq!(
                    footer.trim(),
                    "",
                    "{template} ({style}): default footer links must add nothing (Tera comments only)"
                );
                let browse = if style == "single" {
                    between(&html, "<mbr-browse-single>", "</mbr-browse-single>")
                } else {
                    between(&html, "<mbr-browse>", "</mbr-browse>")
                };
                assert_eq!(
                    browse.trim(),
                    "",
                    "{template} ({style}): default browse footer must add nothing (Tera comments only)"
                );
            }
        }
    }

    /// `sidebar_max_items` reaches both sidebar elements as `max-items` (it
    /// used to reach neither), and a context without it emits no attribute.
    #[test]
    fn test_sidebar_max_items_is_written_on_the_sidebar_element() {
        for (style, tag) in [("auto", "<mbr-browse"), ("single", "<mbr-browse-single")] {
            for (template, html) in
                render_link_pages_with(&[], style, &[("sidebar_max_items", json!(25))])
            {
                assert!(
                    html.contains(&format!(r#"{tag} max-items="25">"#)),
                    "{template} ({style}): max-items on {tag}:\n{html}"
                );
            }
            for (template, html) in render_link_pages(&[], style) {
                assert!(
                    !html.contains("max-items"),
                    "{template} ({style}): no attribute without the option"
                );
            }
        }
    }

    #[test]
    fn test_link_partial_overrides_render_in_place() {
        let [header, footer, browse] = LINK_OVERRIDES.map(|(_, body)| body);
        for style in ["auto", "single"] {
            for (template, html) in render_link_pages(&LINK_OVERRIDES, style) {
                // Header: the end of the right-hand group, after search.
                let header_html = between(&html, "<header", "</header>");
                assert!(
                    between(header_html, "<mbr-search></mbr-search></li>", "</ul>")
                        .contains(header),
                    "{template} ({style}): header links belong after <mbr-search>:\n{html}"
                );
                // Footer: inside the page footer's links nav.
                let page_footer = between(
                    &html,
                    r#"<footer class="container" data-pagefind-ignore>"#,
                    "</footer>",
                );
                assert!(
                    between(page_footer, r#"class="mbr-footer-links""#, "</nav>").contains(footer),
                    "{template} ({style}): footer links belong in nav.mbr-footer-links:\n{html}"
                );
                // Sidebar: children of whichever browse element the style emits.
                let (inside, other) = if style == "single" {
                    (
                        between(&html, "<mbr-browse-single>", "</mbr-browse-single>"),
                        "<mbr-browse>",
                    )
                } else {
                    (
                        between(&html, "<mbr-browse>", "</mbr-browse>"),
                        "<mbr-browse-single>",
                    )
                };
                assert!(
                    inside.contains(browse),
                    "{template} ({style}): browse footer belongs inside the sidebar element:\n{html}"
                );
                assert!(!html.contains(other), "{template} ({style}): one sidebar");
                // Each appears exactly once.
                for marker in [header, footer, browse] {
                    assert_eq!(
                        html.matches(marker).count(),
                        1,
                        "{template} ({style}): {marker} once"
                    );
                }
            }
        }
    }

    /// The idiom the docs give for an internal link: site-absolute when the
    /// server leaves `relative_root` unset, page-relative in a static build.
    ///
    /// Under Tera 1, `| safe` was load-bearing (its escaper wrote `/` as
    /// `&#x2F;`, and the `default` literal was escaped twice). Tera 2 leaves
    /// `/` alone, so the idiom works with or without it; the docs keep it.
    #[test]
    fn test_header_link_relative_root_idiom() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mbr")).unwrap();
        std::fs::write(
            tmp.path().join(".mbr/_page_header_links.html"),
            r#"<li><a href="{{ relative_root | default(value="/") | safe }}about/">About</a></li>"#,
        )
        .unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        // The href as a browser reads it (character references decoded).
        let href = |extra: &[(&str, serde_json::Value)]| {
            let mut ctx = HashMap::from([("sidebar_style".to_string(), json!("auto"))]);
            ctx.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
            let html = templates
                .render_markdown("<p>body</p>", SimpleMetadata::new(), ctx)
                .unwrap();
            between(&html, r#"<li><a href=""#, r#"">About"#).to_string()
        };
        assert_eq!(href(&[]), "/about/");
        assert_eq!(href(&[("relative_root", json!(""))]), "about/");
        assert_eq!(href(&[("relative_root", json!("../../"))]), "../../about/");
    }

    // ---------------------- page templates ----------------------

    use crate::page_template::PageTemplate;
    use crate::vault::VaultPath;

    /// A page template at `path` with `source` and `siblings`.
    fn page_template(path: &str, source: &str, siblings: &[(&str, &str)]) -> PageTemplate {
        PageTemplate {
            authored: path.rsplit('/').next().unwrap().to_string(),
            path: VaultPath::new(path).unwrap(),
            source: source.to_string(),
            siblings: siblings
                .iter()
                .map(|(n, s)| (n.to_string(), s.to_string()))
                .collect(),
            pending_siblings: Vec::new(),
        }
    }

    /// Renders `template` over a repository whose `.mbr/` holds `overrides`.
    fn render_with_page_template(
        overrides: &[(&str, &str)],
        template: &PageTemplate,
        frontmatter: SimpleMetadata,
        extra: HashMap<String, serde_json::Value>,
    ) -> Result<String, PageTemplateError> {
        let tmp = tempfile::tempdir().unwrap();
        let mbr = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr).unwrap();
        for (name, source) in overrides {
            std::fs::write(mbr.join(name), source).unwrap();
        }
        let templates = Templates::new(tmp.path(), None).unwrap();
        templates.render_page_template(template, "<p>body</p>", frontmatter, extra)
    }

    /// Tera 2 reports a missing include when the template is added, not when
    /// it renders; a not-downloaded sibling must still be told apart from a
    /// broken template there.
    #[test]
    fn a_missing_include_of_a_pending_sibling_is_not_downloaded() {
        let mut template = page_template(
            "inv/invoice.html",
            "{% include \"lines.html\" %}{{ markdown | safe }}",
            &[],
        );
        template.pending_siblings = vec![(
            "lines.html".to_string(),
            VaultPath::new("inv/lines.html").unwrap(),
        )];
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(
            matches!(&err, PageTemplateError::NotDownloaded { files, .. } if files.len() == 1),
            "{err:?}"
        );

        // The same include of a file that is not there at all is an error.
        template.pending_siblings.clear();
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(matches!(err, PageTemplateError::Render { .. }), "{err:?}");
        assert!(
            err.to_string().contains("Unknown template `lines.html`"),
            "{err}"
        );
    }

    /// A sibling that does not load sinks the fast path's set, but the
    /// template renders when it does not use it.
    #[test]
    fn a_broken_unused_sibling_does_not_stop_the_template() {
        let template = page_template(
            "inv/invoice.html",
            "{% include \"ok.html\" %}|{{ markdown | safe }}",
            &[("ok.html", "OK"), ("broken.html", "{% if %}")],
        );
        let html = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap();
        assert_eq!(html, "OK|<p>body</p>");
    }

    #[test]
    fn every_mbr_template_is_also_registered_under_the_mbr_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mbr")).unwrap();
        std::fs::write(tmp.path().join(".mbr/_nav.html"), "USER NAV").unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        let tera = templates.tera.read();
        for (name, _) in DEFAULT_TEMPLATES {
            assert!(
                tera.contains_template(&format!("/.mbr/{name}")),
                "/.mbr/{name} should be registered"
            );
        }
        // The alias carries the override, not the default.
        let rendered = tera.render("/.mbr/_nav.html", &Context::new()).unwrap();
        assert_eq!(rendered, "USER NAV");
    }

    #[test]
    fn a_page_template_includes_mbr_partials_by_prefix() {
        let template = page_template(
            "inv/invoice.html",
            "<html><head>{% include \"/.mbr/_head.html\" %}</head><body>{{ markdown | safe }}</body></html>",
            &[],
        );
        let html = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap();
        assert!(html.contains("pico.min.css"), "mbr's head was included");
        assert!(html.contains("<p>body</p>"));
    }

    #[test]
    fn a_page_template_includes_and_extends_its_siblings() {
        let template = page_template(
            "inv/invoice.html",
            "{% extends \"base.html\" %}{% block main %}{% include \"lines.html\" %}{% endblock %}",
            &[
                ("base.html", "<main>{% block main %}{% endblock %}</main>"),
                ("lines.html", "<ul><li>{{ title }}</li></ul>"),
            ],
        );
        let mut fm = SimpleMetadata::new();
        fm.insert("title".into(), "Design".into());
        let html = render_with_page_template(&[], &template, fm, HashMap::new()).unwrap();
        assert_eq!(html, "<main><ul><li>Design</li></ul></main>");
    }

    #[test]
    fn a_sibling_never_shadows_an_mbr_template() {
        // A sibling named `_head.html` must not replace mbr's: the template's
        // own `_head.html` include gets mbr's, and so does mbr's `index.html`.
        let template = page_template(
            "inv/invoice.html",
            "{% include \"_head.html\" %}|{% include \"/.mbr/_head.html\" %}",
            &[("_head.html", "SIBLING HEAD")],
        );
        let html = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap();
        assert!(!html.contains("SIBLING HEAD"), "{html}");
        assert!(html.contains("pico.min.css"));
    }

    #[test]
    fn a_template_named_like_an_mbr_template_is_still_the_page_template() {
        // `template: index.html` names the repository's file, not mbr's.
        let template = page_template("letters/index.html", "MINE {{ title }}", &[]);
        let mut fm = SimpleMetadata::new();
        fm.insert("title".into(), "Hi".into());
        let html = render_with_page_template(&[], &template, fm, HashMap::new()).unwrap();
        assert_eq!(html, "MINE Hi");
    }

    #[test]
    fn a_broken_sibling_is_named_when_the_template_uses_it() {
        let template = page_template(
            "inv/invoice.html",
            "{% include \"lines.html\" %}",
            &[("lines.html", "{% if %}"), ("unused.html", "{% for %}")],
        );
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("invoice.html"), "{message}");
        assert!(message.contains("lines.html was not loaded"), "{message}");
        assert!(!message.contains("unused.html"), "{message}");
    }

    #[test]
    fn an_unused_broken_sibling_does_not_break_the_page() {
        let template = page_template("inv/invoice.html", "OK", &[("junk.html", "{% if %}")]);
        let html = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap();
        assert_eq!(html, "OK");
    }

    #[test]
    fn a_render_error_names_the_template_and_tera_s_reason() {
        let template = page_template("inv/invoice.html", "{{ missing.field }}", &[]);
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(matches!(err, PageTemplateError::Render { .. }));
        let message = err.to_string();
        assert!(message.contains("invoice.html"), "{message}");
        assert!(message.contains("missing"), "{message}");
    }

    /// The `frontmatter` variable is the lossless value, numbers stay numbers,
    /// and a frontmatter key named `frontmatter` cannot replace it.
    #[test]
    fn frontmatter_variable_is_lossless_and_cannot_be_clobbered() {
        let template = page_template(
            "inv/invoice.html",
            "{% for i in frontmatter.items %}{{ i.desc }}={{ i.qty * i.rate }};{% endfor %}\
             {{ frontmatter.client.name }}|{{ frontmatter.frontmatter }}|{{ frontmatter.paid is defined }}",
            &[],
        );
        let mut fm = SimpleMetadata::new();
        fm.insert("frontmatter".into(), "sneaky".into());
        let extra = HashMap::from([(
            FRONTMATTER_VARIABLE.to_string(),
            json!({
                "items": [{"desc": "Design", "qty": 2, "rate": 150.5}, {"desc": "Build", "qty": 3, "rate": 10}],
                "client": {"name": "Acme"},
                "frontmatter": "sneaky",
                "paid": null,
            }),
        )]);
        let html = render_with_page_template(&[], &template, fm, extra).unwrap();
        // A float product prints as a float under Tera 2 (`301.0`).
        assert_eq!(html, "Design=301.0;Build=30;Acme|sneaky|true");
    }

    #[test]
    fn index_html_gets_the_frontmatter_variable_too() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mbr")).unwrap();
        std::fs::write(
            tmp.path().join(".mbr/index.html"),
            "{{ frontmatter.client.name }}",
        )
        .unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        let extra = HashMap::from([(
            FRONTMATTER_VARIABLE.to_string(),
            json!({"client": {"name": "Acme"}}),
        )]);
        let html = templates
            .render_markdown("", SimpleMetadata::new(), extra)
            .unwrap();
        assert_eq!(html, "Acme");
    }

    #[test]
    fn without_a_lossless_value_frontmatter_is_the_simplified_map() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mbr")).unwrap();
        std::fs::write(
            tmp.path().join(".mbr/index.html"),
            "{{ frontmatter.title }}",
        )
        .unwrap();
        let templates = Templates::new(tmp.path(), None).unwrap();
        let mut fm = SimpleMetadata::new();
        fm.insert("title".into(), "T".into());
        fm.insert("frontmatter".into(), "sneaky".into());
        let html = templates.render_markdown("", fm, HashMap::new()).unwrap();
        assert_eq!(html, "T");
    }

    #[test]
    fn names_template_matches_whole_file_names_only() {
        assert!(names_template(
            "Template '[lines.html]' not found",
            "lines.html"
        ));
        assert!(names_template(
            "Template 'lines.html' not found",
            "lines.html"
        ));
        assert!(names_template("parent \"base.html\" missing", "base.html"));
        assert!(!names_template(
            "Template '[data.html]' not found",
            "a.html"
        ));
        assert!(!names_template(
            "Template 'x/lines.html' not found",
            "lines.html"
        ));
        assert!(!names_template("Template 'lines.html.bak'", "lines.html"));
    }

    /// A not-downloaded sibling the render names is `NotDownloaded` (the
    /// caller may fetch it); one the template never uses changes nothing.
    #[test]
    fn a_pending_sibling_is_not_downloaded_only_when_the_render_needs_it() {
        let mut template = page_template("inv/invoice.html", "{% include \"lines.html\" %}", &[]);
        template.pending_siblings = vec![
            (
                "lines.html".to_string(),
                VaultPath::new("inv/lines.html").unwrap(),
            ),
            (
                "unused.html".to_string(),
                VaultPath::new("inv/unused.html").unwrap(),
            ),
        ];
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert_eq!(
            err.not_downloaded_files(),
            Some(&[VaultPath::new("inv/lines.html").unwrap()][..])
        );

        template.source = "OK".to_string();
        let html = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap();
        assert_eq!(html, "OK");
    }

    #[test]
    fn site_url_matches_the_relative_root_idiom() {
        // Server and QuickLook: no relative_root.
        assert_eq!(site_url("/images/logo.png", None), "/images/logo.png");
        assert_eq!(site_url("images/logo.png", None), "/images/logo.png");
        // Static build: the root page and a page two levels down.
        assert_eq!(site_url("/images/logo.png", Some("")), "images/logo.png");
        assert_eq!(
            site_url("/images/logo.png", Some("../../")),
            "../../images/logo.png"
        );
        // Left alone.
        for external in [
            "https://x.test/a.png",
            "//cdn/a.png",
            "mailto:a@b",
            "#top",
            "?q",
            "",
        ] {
            assert_eq!(site_url(external, Some("../")), external);
        }
    }

    /// `url()` produces what the idiom produces in each mode, escaped once.
    #[test]
    fn url_function_renders_like_the_idiom_in_every_mode() {
        let source = "{{ url(path=\"/images/a b&c.png\") }}|{{ url(path=\"/x.png\") | safe }}|\
                      {{ relative_root | default(value=\"/\") | safe }}x.png";
        let template = page_template("inv/t.html", source, &[]);
        let render = |root: Option<&str>| {
            let extra = root
                .map(|r| HashMap::from([("relative_root".to_string(), json!(r))]))
                .unwrap_or_default();
            render_with_page_template(&[], &template, SimpleMetadata::new(), extra).unwrap()
        };
        // Server / QuickLook (no relative_root).
        assert_eq!(render(None), "/images/a b&amp;c.png|/x.png|/x.png");
        // Static build at depth 2 and at the root.
        assert_eq!(
            render(Some("../../")),
            "../../images/a b&amp;c.png|../../x.png|../../x.png"
        );
        assert_eq!(render(Some("")), "images/a b&amp;c.png|x.png|x.png");
    }

    /// QuickLook's own engine registers the helpers without a `Templates`.
    #[test]
    fn url_function_works_in_a_bare_engine() {
        let mut tera = Tera::default();
        register_template_helpers(&mut tera);
        tera.add_raw_template("t", "{{ url(path=\"/a.png\") }}")
            .unwrap();
        assert_eq!(tera.render("t", &Context::new()).unwrap(), "/a.png");
        assert!(
            tera.add_raw_template("u", "{{ url() }}").is_ok()
                && tera.render("u", &Context::new()).is_err(),
            "url() without a path is a render error"
        );
    }

    // ---------------------- host head ----------------------

    /// The context keys every page template reads.
    fn chrome() -> HashMap<String, serde_json::Value> {
        HashMap::from([("sidebar_style".to_string(), json!("auto"))])
    }

    fn host_head(theme: &[(&str, &str)], extra: Option<&str>) -> Option<HostHead> {
        let vars = theme
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        HostHead::new(extra, &vars).unwrap()
    }

    const THEME_STYLE: &str =
        "<style id=\"mbr-host-theme\">:root { --pico-primary: #7c3aed !important; }</style>";

    #[test]
    fn host_head_is_emitted_in_the_head_of_markdown_and_other_pages() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(host_head(
                &[("--pico-primary", "#7c3aed")],
                Some("<meta name=\"host\" content=\"invoicer\">"),
            ));
        let page = templates
            .render_markdown("<p>x</p>", SimpleMetadata::new(), chrome())
            .unwrap();
        let head_end = page.find("</head>").expect("a head");
        let style_at = page.find(THEME_STYLE).expect("the theme style");
        let meta_at = page
            .find("<meta name=\"host\" content=\"invoicer\">")
            .expect("the extra html");
        assert!(style_at < meta_at && meta_at < head_end, "{page}");
        // The theme comes after mbr's own stylesheets, so it overrides them,
        // and before the repository's user.css, so an `!important` there
        // overrides a host variable (MD5). The host's own HTML stays last.
        let theme_css_at = page.find("theme.css").unwrap();
        let user_css_at = page.find("id=\"mbr-user-css\"").unwrap();
        assert!(theme_css_at < style_at && style_at < user_css_at, "{page}");
        assert!(user_css_at < meta_at, "{page}");
        assert!(page.find("mbr-bootstrap.js").unwrap() < meta_at, "{page}");
        // Every other page template includes `_head.html` as well; the
        // server tests render them (error page, listing).
        let outside = templates.render_outside_link(chrome()).unwrap();
        assert!(outside.contains(THEME_STYLE), "{outside}");
    }

    #[test]
    fn without_a_host_head_the_page_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = Templates::new(tmp.path(), None).unwrap();
        let with_none = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(None);
        let render = |templates: &Templates| {
            templates
                .render_markdown("<p>x</p>", SimpleMetadata::new(), chrome())
                .unwrap()
        };
        let page = render(&plain);
        assert_eq!(page, render(&with_none));
        assert!(!page.contains("mbr-host-theme"));
        // The partial ends exactly as before the call was added.
        assert!(page.contains("</script>\n"), "{page}");
    }

    #[test]
    fn host_head_survives_a_template_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(host_head(&[("--pico-primary", "#7c3aed")], None));
        templates.reload().unwrap();
        let page = templates
            .render_markdown("<p>x</p>", SimpleMetadata::new(), chrome())
            .unwrap();
        assert!(page.contains(THEME_STYLE));
    }

    #[test]
    fn a_note_cannot_shadow_or_inject_the_host_head() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(host_head(&[("--pico-primary", "#7c3aed")], None));
        let frontmatter: SimpleMetadata =
            [("host_head".to_string(), json!("<script>alert(1)</script>"))]
                .into_iter()
                .collect();
        let page = templates
            .render_markdown("<p>x</p>", frontmatter, chrome())
            .unwrap();
        assert!(page.contains(THEME_STYLE));
        assert!(!page.contains("<script>alert(1)</script>"));
    }

    #[test]
    fn a_page_template_gets_the_host_head_through_mbrs_head_or_by_calling_it() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(host_head(&[("--pico-primary", "#7c3aed")], None));
        let render = |source: &str| {
            templates
                .render_page_template(
                    &page_template("inv/invoice.html", source, &[]),
                    "<p>body</p>",
                    SimpleMetadata::new(),
                    chrome(),
                )
                .unwrap()
        };
        let with_partial = render("<head>{% include \"/.mbr/_head.html\" %}</head>");
        assert!(with_partial.contains(THEME_STYLE), "{with_partial}");
        // A template with its own head calls the function itself...
        assert_eq!(
            render("<head>{{ host_head() }}</head>"),
            format!("<head>{THEME_STYLE}</head>")
        );
        // ...and one that does neither gets nothing.
        assert_eq!(render("<head></head>"), "<head></head>");
    }

    #[test]
    fn host_head_part_picks_the_theme_or_the_extra_html() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_host_head(host_head(
                &[("--pico-primary", "#7c3aed")],
                Some("<meta name=x>"),
            ));
        let render = |source: &str| {
            templates.render_page_template(
                &page_template("inv/invoice.html", source, &[]),
                "<p>body</p>",
                SimpleMetadata::new(),
                chrome(),
            )
        };
        assert_eq!(
            render("[{{ host_head(part=\"theme\") }}]").unwrap(),
            format!("[{THEME_STYLE}]")
        );
        assert_eq!(
            render("[{{ host_head(part=\"extra\") }}]").unwrap(),
            "[<meta name=x>]"
        );
        assert_eq!(
            render("[{{ host_head(part=\"all\") }}]").unwrap(),
            format!("[{THEME_STYLE}\n<meta name=x>]")
        );
        assert!(render("[{{ host_head(part=\"nope\") }}]").is_err());
    }

    #[test]
    fn page_shortcuts_are_on_unless_turned_off_and_survive_a_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let render = |templates: &Templates| {
            templates
                .render_markdown("<p>x</p>", SimpleMetadata::new(), chrome())
                .unwrap()
        };
        let on = render(&Templates::new(tmp.path(), None).unwrap());
        assert!(on.contains("\"pageShortcuts\": true"), "{on}");

        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_page_shortcuts(false);
        assert!(render(&templates).contains("\"pageShortcuts\": false"));
        templates.reload().unwrap();
        assert!(render(&templates).contains("\"pageShortcuts\": false"));

        // A note cannot turn them back on through its frontmatter.
        let frontmatter: SimpleMetadata = [("page_shortcuts".to_string(), json!(true))]
            .into_iter()
            .collect();
        let page = templates
            .render_markdown("<p>x</p>", frontmatter, chrome())
            .unwrap();
        assert!(page.contains("\"pageShortcuts\": false"), "{page}");
    }

    #[test]
    fn host_head_renders_nothing_in_a_bare_engine() {
        let mut tera = Tera::default();
        register_template_helpers(&mut tera);
        tera.add_raw_template(
            "t",
            "[{{ host_head() }}{{ host_head(part=\"theme\") }}{{ host_head(part=\"extra\") }}]",
        )
        .unwrap();
        assert_eq!(tera.render("t", &Context::new()).unwrap(), "[]");
    }

    /// A template that reads an environment variable through Tera 1's
    /// `get_env`, which Tera 2 does not have: no engine can load it.
    const GET_ENV: &str = r#"[{{ get_env(name="HOME", default="none") }}]"#;

    #[test]
    fn get_env_does_not_exist_in_the_page_engine_or_after_a_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let mbr = tmp.path().join(".mbr");
        std::fs::create_dir_all(&mbr).unwrap();
        std::fs::write(mbr.join("index.html"), GET_ENV).unwrap();
        // The override does not load; the built-in index.html is used.
        let falls_back = |templates: &Templates| {
            let html = templates
                .render_markdown("<p>x</p>", SimpleMetadata::new(), HashMap::new())
                .unwrap();
            assert!(html.contains("<main id=\"wrapper\""), "{html}");
            assert!(!html.starts_with('['), "{html}");
        };
        let templates = Templates::new(tmp.path(), None).unwrap();
        falls_back(&templates);

        std::fs::write(mbr.join("section.html"), GET_ENV).unwrap();
        templates.reload().unwrap();
        falls_back(&templates);
        assert!(
            !templates
                .render_section(HashMap::new())
                .unwrap()
                .starts_with('[')
        );
    }

    #[test]
    fn get_env_does_not_exist_in_page_templates_or_bare_engines() {
        let template = page_template("inv/invoice.html", GET_ENV, &[]);
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(
            err.to_string().contains("Unknown function `get_env`"),
            "{err}"
        );

        // A sibling it includes cannot load, so neither can the template.
        let template = page_template(
            "inv/invoice.html",
            "{% include \"env.html\" %}",
            &[("env.html", GET_ENV)],
        );
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unknown template `env.html`"), "{err}");
        assert!(err.contains("env.html was not loaded"), "{err}");
        assert!(err.contains("Unknown function `get_env`"), "{err}");

        // QuickLook's engine: `register_template_helpers` on a plain Tera.
        let mut tera = Tera::default();
        register_template_helpers(&mut tera);
        let err = tera.add_raw_template("t", GET_ENV).unwrap_err();
        assert!(error_chain(&err).contains("Unknown function `get_env`"));
    }

    #[test]
    fn a_huge_range_in_a_page_template_fails_fast() {
        let template = page_template(
            "inv/invoice.html",
            "{% for i in range(end=100000000) %}x{% endfor %}",
            &[],
        );
        let started = std::time::Instant::now();
        let err = render_with_page_template(&[], &template, SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let message = err.to_string();
        assert!(message.contains("`range`"), "{message}");
        assert!(message.contains("invoice.html"), "{message}");
    }

    /// A page template writing `n` times `x`.
    fn x_template(n: usize) -> PageTemplate {
        page_template(
            "inv/invoice.html",
            &format!("{{% for i in range(end={n}) %}}x{{% endfor %}}"),
            &[],
        )
    }

    #[test]
    fn output_over_the_limit_fails_with_the_size_error() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Templates::new(tmp.path(), None)
            .unwrap()
            .with_output_limit(1000);
        assert_eq!(templates.output_limit(), 1000);
        let render = |template: &PageTemplate| {
            templates.render_page_template(template, "", SimpleMetadata::new(), HashMap::new())
        };
        assert_eq!(render(&x_template(1000)).unwrap().len(), 1000);
        let message = render(&x_template(1001)).unwrap_err().to_string();
        assert!(message.contains("larger than 1000 bytes"), "{message}");
        assert!(message.contains("template_output_max_bytes"), "{message}");

        // mbr's own pages are capped too.
        let small = Templates::new(tmp.path(), None)
            .unwrap()
            .with_output_limit(100);
        let err = small
            .render_markdown("<p>x</p>", SimpleMetadata::new(), HashMap::new())
            .unwrap_err();
        assert!(error_chain(&err).contains("larger than 100 bytes"));
        assert!(small.render_section(HashMap::new()).is_err());
    }

    #[test]
    fn a_page_template_stopped_for_its_cost_is_not_rendered_again() {
        let tmp = tempfile::tempdir().unwrap();
        let small = Templates::new(tmp.path(), None)
            .unwrap()
            .with_output_limit(1000);
        // A clone shares the engine and the memo; with a larger cap a real
        // render of the same template would now succeed, so an error from it
        // can only come from the memo.
        let large = small.clone().with_output_limit(1_000_000);
        let template = x_template(5000);
        let render = |templates: &Templates, template: &PageTemplate, html: &str| {
            templates.render_page_template(template, html, SimpleMetadata::new(), HashMap::new())
        };

        let first = render(&small, &template, "<p>a</p>")
            .unwrap_err()
            .to_string();
        assert!(first.contains("larger than 1000 bytes"), "{first}");
        assert_eq!(small.remembered_cost_failures(), 1);
        let again = render(&large, &template, "<p>a</p>")
            .unwrap_err()
            .to_string();
        assert_eq!(again, first);

        // A changed note renders again.
        assert_eq!(render(&large, &template, "<p>b</p>").unwrap().len(), 5000);
        // So does a changed template.
        assert_eq!(
            render(&large, &x_template(4000), "<p>a</p>").unwrap().len(),
            4000
        );

        // An ordinary template error is not remembered: it is cheap to find
        // again, and a context change may fix it.
        let broken = page_template("inv/invoice.html", "{{ nope.nope }}", &[]);
        assert!(render(&small, &broken, "").is_err());
        assert_eq!(small.remembered_cost_failures(), 1);
    }
}

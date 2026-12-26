// Windows: a GUI-subsystem executable, so a double-click opens the window and
// no console beside it. `attach_parent_console` gives a terminal launch its
// output back. Debug builds stay console programs (the terminal waits for
// `cargo run`), as does a build without the GUI.
#![cfg_attr(
    all(windows, feature = "gui", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::path::Path;
use std::process::ExitCode;

#[cfg(feature = "gui")]
use mbr::browser::{self, BrowserContext};
use mbr::{ConfigError, MbrError, build::Builder, cli};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Check if the given path requires a folder picker dialog.
/// This is true when launched as an app without a valid working directory.
#[cfg(feature = "gui")]
fn needs_folder_picker(path: &Path) -> bool {
    // Try to canonicalize, fall back to the path as-is
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    #[cfg(unix)]
    {
        // On Unix, check if path is root "/" or has only one component
        canonical.components().count() <= 1
    }

    #[cfg(windows)]
    {
        let exe_dir = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        windows_launch_needs_picker(&canonical, exe_dir.as_deref())
    }
}

/// Windows: whether a GUI launch at `canonical` (the working directory or the
/// path argument, canonicalized) means "no folder was asked for": a drive
/// root, the Windows or Program Files folders (a Start Menu shortcut), or the
/// folder `mbr.exe` itself is in (a double-click on the exe, whose working
/// directory is its own folder — an unzipped download would otherwise open
/// as the repository).
///
/// `canonicalize` returns verbatim paths (`\\?\C:\…`), whose prefix never
/// matches a plain `C:\…` one, so the prefix is dropped before comparing.
#[cfg(all(feature = "gui", any(windows, test)))]
fn windows_launch_needs_picker(canonical: &Path, exe_dir: Option<&Path>) -> bool {
    let canonical = without_verbatim_prefix(canonical);
    exe_dir.is_some_and(|dir| without_verbatim_prefix(dir) == canonical)
        || canonical.parent().is_none()
        || [
            r"C:\Windows",
            r"C:\Program Files",
            r"C:\Program Files (x86)",
        ]
        .iter()
        .any(|system| starts_with_ignoring_case(&canonical, system))
}

/// `\\?\C:\x` → `C:\x`; anything else (a UNC or plain path) unchanged.
#[cfg(all(feature = "gui", any(windows, test)))]
fn without_verbatim_prefix(path: &Path) -> std::path::PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with(r"UNC\") => rest.into(),
        _ => path.to_path_buf(),
    }
}

/// Windows paths are case-insensitive; compares as text, by whole segments.
#[cfg(all(feature = "gui", any(windows, test)))]
fn starts_with_ignoring_case(path: &Path, prefix: &str) -> bool {
    let path = path.to_string_lossy().to_lowercase();
    let prefix = prefix.to_lowercase();
    path.strip_prefix(&prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// Runs mbr and turns a failure into a readable message and exit code 1.
///
/// Returning `Result` from `main` would make the standard library print the
/// error's `Debug` form (`Error: Config(EditingRequiresToken)`), which names
/// an enum variant instead of telling the user what to do.
#[tokio::main]
async fn main() -> ExitCode {
    #[cfg(all(windows, feature = "gui"))]
    attach_parent_console();
    let args = cli::Args::parse_checked();
    // `--check-links-only` reserves 1 for "broken links found", so a check
    // that could not run (bad configuration, unreadable root) is 2.
    // `--pdf` likewise: 1 is "the export failed", so not getting as far as
    // starting it (a missing note, a bad configuration) is 2, "refused".
    let failure = if args.check_links_only {
        ExitCode::from(LINK_CHECK_FAILED)
    } else if args.is_pdf() {
        ExitCode::from(PDF_REFUSED)
    } else {
        ExitCode::FAILURE
    };
    // A GUI launch from Explorer has no console, so on Windows its startup
    // error is also shown in a dialog (and would otherwise be invisible).
    #[cfg(all(windows, feature = "gui"))]
    let gui_mode = args.is_gui_mode();
    match run(args).await {
        Ok(code) => code,
        Err(e) => {
            let report = error_report(&e);
            eprintln!("{report}");
            #[cfg(all(windows, feature = "gui"))]
            if gui_mode {
                browser::show_startup_error_dialog(&report);
            }
            failure
        }
    }
}

/// Windows: attach to the console of the process that started mbr (a
/// terminal), if there is one, so `println!`/`eprintln!` and the log reach it.
///
/// `mbr.exe` is a GUI-subsystem program (see the `windows_subsystem`
/// attribute at the top), so Windows gives it no console of its own — that is
/// what keeps a double-click from opening a console window beside the GUI.
/// The tradeoff, in a terminal: the shell does not wait for a GUI program, so
/// its prompt comes back at once and mbr's output lands after it, and
/// `%ERRORLEVEL%`/`$LASTEXITCODE` are not mbr's unless the caller waits
/// (`start /wait mbr …`, PowerShell's `Start-Process -Wait`; a program run
/// through a pipe or by another program is always waited for).
///
/// Redirected handles are kept: whichever of stdin/stdout/stderr the parent
/// already gave mbr (`mbr --pdf note.md --output - > note.pdf`, a pipe from a
/// test harness) is put back after attaching, so only the missing ones point
/// at the console. Nothing is reopened.
#[cfg(all(windows, feature = "gui"))]
fn attach_parent_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    // SAFETY: plain Win32 calls with no pointers; every handle passed back to
    // `SetStdHandle` is one `GetStdHandle` returned for the same stream.
    unsafe {
        let inherited = streams.map(|stream| {
            let handle = GetStdHandle(stream);
            (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
        });
        if inherited.iter().all(Option::is_some) {
            // Everything redirected: a console would add nothing.
            return;
        }
        // Fails when there is no parent console (Explorer): nothing to do.
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        for (stream, handle) in streams.into_iter().zip(inherited) {
            if let Some(handle) = handle {
                SetStdHandle(stream, handle);
            }
        }
    }
}

/// `--check-links-only`: broken links were found.
const LINK_CHECK_FOUND_PROBLEMS: u8 = 1;
/// `--check-links-only`: the check itself failed.
const LINK_CHECK_FAILED: u8 = 2;
/// `--pdf`: refused before the export started (`pdf_cli::EXIT_REFUSED`).
const PDF_REFUSED: u8 = 2;

/// Formats an error and its `source()` chain for the terminal:
/// `Error: <message>` followed by one `  caused by: <message>` line per source.
///
/// A source whose message is already part of the line before it is skipped:
/// wrapper variants such as `MbrError::Config` print their inner error
/// (`"Configuration error: {0}"`) *and* expose it as the source, which would
/// otherwise print the same sentence twice.
fn error_report(error: &dyn std::error::Error) -> String {
    let mut report = format!("Error: {error}");
    let mut previous = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !previous.contains(&message) {
            report.push_str("\n  caused by: ");
            report.push_str(&message);
        }
        previous = message;
        source = cause.source();
    }
    report
}

async fn run(args: cli::Args) -> Result<ExitCode, MbrError> {
    // Suppress ffmpeg warnings/info messages from the metadata crate
    // These would otherwise clutter stdout/stderr when processing video files
    #[cfg(feature = "media-metadata")]
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Fatal);

    // Before any `Config::read`: the GUI reads configuration again for every
    // folder it opens, and none of those reads sees the command line.
    if args.no_symlink_mounts {
        mbr::config::disable_symlink_mounts_for_process();
    }
    if args.no_edit {
        mbr::config::disable_editing_for_process();
    }
    if args.no_global_config {
        mbr::global_config::disable_global_config_for_process();
    }

    // Initialize tracing/logging based on verbosity flags
    // Use try_init to allow server to re-configure if needed (it uses tower_http logging)
    let log_filter = args.log_level_filter();
    // The link report is stdout, and so may a PDF be (`--output -`); every
    // log line goes to stderr there.
    let log_writer = if args.check_links_only || args.is_pdf() {
        tracing_subscriber::fmt::writer::BoxMakeWriter::new(std::io::stderr)
    } else {
        tracing_subscriber::fmt::writer::BoxMakeWriter::new(std::io::stdout)
    };
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| log_filter.into()),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(log_writer))
        .try_init();

    // Generate-edit-token mode: prompt for a password (or auto-generate a
    // random token), print the token and the config line, then exit. This does
    // not need a valid path or config, so handle it before any path resolution.
    if args.generate_edit_token {
        let entered = rpassword::prompt_password(
            "Enter edit password (leave blank to auto-generate a random token): ",
        )
        .unwrap_or_default();
        let token = if entered.trim().is_empty() {
            mbr::edit_auth::generate_token()
        } else {
            entered
        };
        let hash = match mbr::edit_auth::hash_token(&token) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("Failed to hash token: {e}");
                std::process::exit(1);
            }
        };
        println!(
            "\nEditing token (give this to the client; sent as `Authorization: Bearer <token>`):\n"
        );
        println!("    {token}\n");
        println!("Add these lines to your repository's .mbr/config.toml:\n");
        println!("    edit_enabled = true");
        println!("    edit_token_hash = \"{hash}\"\n");
        println!(
            "For remote editing, put mbr behind a TLS-terminating reverse proxy — the token\n\
             is sent with every request and mbr itself serves plain HTTP.\n"
        );
        std::process::exit(0);
    }

    // GUI mode: none of --server, --stdout, --build, --check-links-only,
    // --pdf or the extract flags.
    #[cfg(feature = "gui")]
    let is_gui_mode = args.is_gui_mode();
    #[cfg(not(feature = "gui"))]
    let _is_gui_mode = false;

    // Whether a folder/file picker is needed: GUI mode with no meaningful CLI
    // path (`needs_folder_picker`). No repo config is loaded yet, so the
    // picker's file filter falls back to the compiled-in default markdown
    // extensions.
    #[cfg(feature = "gui")]
    let needs_picker = is_gui_mode && needs_folder_picker(&args.path);

    // Windows without the WebView2 Runtime cannot show a window: say what to
    // install (main shows it in a dialog) before a picker or a server starts.
    #[cfg(feature = "gui")]
    if is_gui_mode {
        browser::require_webview_runtime()?;
    }

    // macOS: a picker-eligible launch might really be Finder asking to open a
    // specific file ("Open With → MBR", or a plain double-click once MBR.app
    // is the default handler). That only reaches this process as a
    // `tao::event::Event::Opened`, and tao can only surface it once its event
    // loop is pumping — after this point in `main`, and after a picker shown
    // here would already be on screen. So on macOS the picker-or-not decision
    // (and the server start and window that follow from it) move into the
    // event loop itself; see `browser::InitialLaunch::Deferred` for the
    // launch-ordering guarantee this relies on. `launch_browser` does not
    // return except on setup failure, same as the ordinary GUI launch below.
    #[cfg(all(feature = "gui", target_os = "macos"))]
    if needs_picker {
        return browser::launch_browser(browser::InitialLaunch::Deferred {
            tokio_runtime: tokio::runtime::Handle::current(),
        })
        .map(|()| ExitCode::SUCCESS)
        .map_err(MbrError::from);
    }

    // Every other case resolves a concrete path synchronously, exactly as
    // before Finder integration existed: a real CLI path, or (off macOS,
    // where `Event::Opened` never fires and so there is nothing to race)
    // the picker dialog shown right here.
    #[cfg(all(feature = "gui", not(target_os = "macos")))]
    let input_path = if needs_picker {
        let default_markdown_extensions = mbr::Config::default().markdown_extensions;
        match mbr::open_picker::pick_file_or_folder(
            "Select a Markdown Folder or File",
            &default_markdown_extensions,
        ) {
            Some(path) => path,
            None => {
                // User cancelled - exit gracefully
                std::process::exit(0);
            }
        }
    } else {
        args.path.clone()
    };
    // `needs_picker` was handled by the early return above.
    #[cfg(all(feature = "gui", target_os = "macos"))]
    let input_path = args.path.clone();
    #[cfg(not(feature = "gui"))]
    let input_path = args.path.clone();

    let input_path_ref = Path::new(&input_path);
    let absolute_path =
        input_path_ref
            .canonicalize()
            .map_err(|e| ConfigError::CanonicalizeFailed {
                path: input_path_ref.to_path_buf(),
                source: e,
            })?;

    let is_directory = absolute_path.is_dir();

    // Apply CLI overrides (the highest-precedence configuration layer).
    // Lives in cli::apply_overrides so the wiring is testable.
    // The GUI starts from its own defaults (editing on); every other mode from
    // the compiled-in ones. `browser.rs` reads later folders the GUI way too.
    #[cfg(feature = "gui")]
    let gui_defaults = is_gui_mode;
    #[cfg(not(feature = "gui"))]
    let gui_defaults = false;
    let mut config = cli::read_config(&absolute_path, gui_defaults, &args)?;

    let path_relative_to_root =
        pathdiff::diff_paths(&absolute_path, &config.root_dir).ok_or_else(|| {
            ConfigError::RelativePathFailed {
                from: config.root_dir.clone(),
                to: absolute_path.clone(),
            }
        })?;

    tracing::info!(
        "Root dir: {}; File relative to root: {}",
        &config.root_dir.display(),
        &path_relative_to_root.display()
    );

    // Extract video metadata mode - extract cover/chapters/captions from video
    #[cfg(feature = "media-metadata")]
    if args.extract_video_metadata {
        if is_directory {
            eprintln!("Error: --extract-video-metadata requires a video file, not a directory.");
            eprintln!("Usage: mbr --extract-video-metadata /path/to/video.mp4");
            std::process::exit(1);
        }

        mbr::video_metadata::extract_and_save(&absolute_path)?;
        return Ok(ExitCode::SUCCESS);
    }

    // Extract PDF cover mode - extract cover images from PDFs
    #[cfg(feature = "media-metadata")]
    if args.extract_pdf_cover {
        use mbr::pdf_metadata::{extract_pdf_covers_recursive, save_cover};

        if is_directory {
            // Recursive directory mode
            let result = extract_pdf_covers_recursive(&absolute_path, |pdf_path, sidecar_path| {
                if let Some(sidecar) = sidecar_path {
                    println!(
                        "Extracting cover: {} -> {}",
                        pdf_path.display(),
                        sidecar.display()
                    );
                }
            });

            // Report failures to stderr
            for (path, error) in &result.failures {
                eprintln!("Error: {} - {}", path.display(), error);
            }

            // Print summary
            if result.failure_count > 0 && result.success_count > 0 {
                eprintln!(
                    "\u{26a0} {} PDFs failed, {} succeeded",
                    result.failure_count, result.success_count
                );
                std::process::exit(1); // Partial failure
            } else if result.failure_count > 0 && result.success_count == 0 {
                eprintln!(
                    "\u{26a0} {} PDFs failed, none succeeded",
                    result.failure_count
                );
                std::process::exit(2); // Total failure
            } else if result.success_count > 0 {
                println!("\u{2713} Created {} cover images", result.success_count);
                std::process::exit(0); // Success
            } else {
                println!("No PDF files found in directory.");
                std::process::exit(0);
            }
        } else {
            // Single file mode
            // Verify the file has a .pdf extension
            let extension = absolute_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());

            if extension.as_deref() != Some("pdf") {
                eprintln!(
                    "Error: {} is not a PDF file (expected .pdf extension)",
                    absolute_path.display()
                );
                std::process::exit(2);
            }

            match save_cover(&absolute_path) {
                Ok(sidecar_path) => {
                    println!(
                        "Extracting cover: {} -> {}",
                        absolute_path.display(),
                        sidecar_path.display()
                    );
                    println!("\u{2713} Created 1 cover image");
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Error: {} - {}", absolute_path.display(), e);
                    std::process::exit(2);
                }
            }
        }
    }

    if args.check_links_only {
        return check_links(&config, &args);
    }

    // PDF export: read like server mode (above: not the GUI's defaults), one
    // note, its own loopback server and a hidden window.
    #[cfg(feature = "gui")]
    if args.pdf {
        return Ok(mbr::pdf_cli::run(&args, &absolute_path, &path_relative_to_root, config).await);
    }

    if args.build {
        // Build mode - generate static site
        // Default oembed timeout to 0 (disabled) for fastest builds unless explicitly set via CLI.
        // In tests on a 3,000 note repo, oembed=1000ms took 10 minutes vs 12 seconds with oembed=0.
        if args.oembed_timeout_ms.is_none() {
            config.oembed_timeout_ms = 0;
        }

        let output = args.build_output_dir();
        let output_dir = if output.is_absolute() {
            output
        } else {
            std::env::current_dir()
                .map_err(ConfigError::CurrentDirFailed)?
                .join(&output)
        };

        tracing::info!("Building static site to: {}", output_dir.display());

        // `--skip-link-checks` short-circuits validation entirely, so
        // `broken_links` stays 0 and the `--fail-on-broken-links` gate below
        // can never fire. Asking for both is almost always a mistake in CI —
        // the build reports success over a repository nobody checked — and
        // until now it happened silently. Warn before the build rather than
        // after, so it is visible even when the build takes a while.
        // `config.skip_link_checks` (not `args`) because the value can also
        // arrive from `.mbr/config.toml` or `MBR_SKIP_LINK_CHECKS`, which is
        // the easier case to miss.
        if config.skip_link_checks && args.fail_on_broken_links {
            eprintln!(
                "Warning: --fail-on-broken-links has no effect because link checking is skipped; \
                 this build cannot fail on broken links. Drop --skip-link-checks (or the \
                 skip_link_checks config/MBR_SKIP_LINK_CHECKS setting) to enable the check."
            );
        }

        let builder = Builder::new(config, output_dir)?;
        let stats = builder.build().await?;

        if stats.broken_links > 0 {
            println!(
                "Build complete: {} markdown pages, {} section pages, {} assets linked, {} broken links in {:?}",
                stats.markdown_pages,
                stats.section_pages,
                stats.assets_linked,
                stats.broken_links,
                stats.duration
            );
        } else {
            println!(
                "Build complete: {} markdown pages, {} section pages, {} assets linked in {:?}",
                stats.markdown_pages, stats.section_pages, stats.assets_linked, stats.duration
            );
        }
        if args.fail_on_broken_links && stats.broken_links > 0 {
            eprintln!(
                "Error: {} broken internal link(s) detected; failing because --fail-on-broken-links was set.",
                stats.broken_links
            );
            std::process::exit(1);
        }
        return Ok(ExitCode::SUCCESS);
    } else if args.stdout {
        // CLI mode - render markdown to stdout (explicit -o/--stdout flag)
        if is_directory {
            eprintln!(
                "Cannot render a directory to stdout. Use -s to start a server or omit -o for GUI mode."
            );
            eprintln!("  mbr -s {}  # Start server", input_path.display());
            eprintln!("  mbr {}     # Open in GUI (default)", input_path.display());
            std::process::exit(1);
        }

        let html_output =
            mbr::standalone::render_note(&config, &absolute_path, &path_relative_to_root).await?;
        println!("{}", html_output);
    } else if args.server {
        // Server mode - HTTP server only, no GUI
        // Behind a `LiveServer`, so a changed `.mbr/config.toml` is applied
        // without a restart, read again exactly as above.
        let reader = cli::config_reader(absolute_path.clone(), false, args.clone());
        let server = mbr::live::LiveServer::init(config.clone(), false, reader)?;
        // In the background: prints one line beside the banner when a newer
        // version exists and the user turned the check on (never asks).
        #[cfg(feature = "update-check")]
        mbr::update_check::spawn_server_check();

        let url_path = mbr::launch_url::build_url_path(
            &path_relative_to_root,
            is_directory,
            &config.markdown_extensions,
        );
        warn_if_non_loopback_bind(&config.host);
        tracing::info!(
            "Server running at http://{}:{}/{}",
            config.host,
            config.port,
            url_path
        );

        server.start().await?;
    } else {
        // GUI mode - default when no flags specified (or explicit -g)
        #[cfg(feature = "gui")]
        {
            warn_if_non_loopback_bind(&config.host);
            // Behind a `LiveServer` so Cmd/Ctrl+R (and a changed
            // `.mbr/config.toml`) reloads the configuration on the same port.
            let reader = cli::config_reader(absolute_path.clone(), true, args.clone());
            // Looks for `ledgeline-reporter` in the background, for the button
            // on report pages.
            let customize = mbr::report_update::window::server_customizer(&config.root_dir);
            let live =
                match mbr::live::LiveServer::init_with(config.clone(), true, reader, customize) {
                    Ok(live) => live,
                    Err(e) => {
                        tracing::error!(
                            "Couldn't initialize the server: {e}. Try with -s for more info"
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                };
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<u16>();
            let serving = std::sync::Arc::clone(&live);
            let handle = tokio::spawn(async move {
                // Try up to 10 port increments if address is in use
                if let Err(e) = serving.start_with_port_retry(Some(ready_tx), 10).await {
                    tracing::error!("Server error: {e}");
                }
            });

            // Wait for server to be ready before opening browser
            let actual_port = match ready_rx.await {
                Ok(port) => port,
                Err(_) => {
                    tracing::error!("Server failed to start");
                    return Ok(ExitCode::SUCCESS);
                }
            };

            let base_url =
                url::Url::parse(format!("http://{}:{}/", config.host, actual_port).as_str())?;

            // Directory listing, media viewer or markdown page, whichever
            // `absolute_path` names — see `mbr::launch_url` for the branch.
            let url_path = mbr::launch_url::resolve_launch_url_path(
                &path_relative_to_root,
                is_directory,
                &config.markdown_extensions,
            );
            let url = base_url.join(&url_path)?;

            // Launch browser with full context for server management
            let ctx = BrowserContext {
                url: url.to_string(),
                server_handle: handle,
                server: live,
                config,
                tokio_runtime: tokio::runtime::Handle::current(),
            };

            browser::launch_browser(browser::InitialLaunch::Known(Box::new(ctx)))?;
            // Note: server handle is now managed by the browser context
            // It will be aborted when the browser window closes or when switching folders
        }
        #[cfg(not(feature = "gui"))]
        {
            // GUI mode not available - this shouldn't happen since is_gui_mode is always false
            // when the gui feature is disabled, but provide a clear error just in case
            tracing::error!(
                "GUI mode is not available in this build. Use -s for server mode or --stdout for stdout mode."
            );
            std::process::exit(1);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `--check-links-only`: scans the repository, checks every note's links as
/// the server's errors panel would, and prints the report on stdout (progress
/// on stderr). Writes nothing; oembed is never fetched.
fn check_links(config: &mbr::Config, args: &cli::Args) -> Result<ExitCode, MbrError> {
    let started = std::time::Instant::now();
    let checker = mbr::link_check::LinkChecker::scan(config).map_err(MbrError::Repo)?;
    if !args.quiet {
        eprintln!(
            "Checking links in {} notes under {}…",
            checker.note_count(),
            config.root_dir.display()
        );
    }
    let report = checker.check_all(config.build_concurrency);
    match args.format.unwrap_or_default() {
        cli::ReportFormat::Markdown => print!("{}", report.to_markdown()),
        cli::ReportFormat::Json => println!("{}", report.to_json()),
    }
    if !args.quiet {
        eprintln!(
            "Checked {} notes in {:.2?}: {} broken in {} files{}",
            report.summary.files_checked,
            started.elapsed(),
            report.summary.problems,
            report.summary.files_with_problems,
            if report.summary.unreadable > 0 {
                format!(", {} could not be read", report.summary.unreadable)
            } else {
                String::new()
            }
        );
    }
    Ok(if report.has_problems() {
        ExitCode::from(LINK_CHECK_FOUND_PROBLEMS)
    } else {
        ExitCode::SUCCESS
    })
}

/// Returns true if the given IPv4 octets represent a loopback address (127.0.0.0/8).
fn is_loopback_host(octets: [u8; 4]) -> bool {
    std::net::Ipv4Addr::from(octets).is_loopback()
}

/// Logs a security warning when the server is configured to bind to a
/// non-loopback address, since mbr has no authentication.
fn warn_if_non_loopback_bind(host: &mbr::config::IpArray) {
    if !is_loopback_host(host.0) {
        tracing::warn!(
            "Binding to {host} exposes this server beyond localhost: the entire markdown repository is readable by anyone who can reach this address, with no authentication, and expensive operations (search, video transcoding, PDF extraction) can be triggered remotely. Use --host 127.0.0.1 unless this is intended."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "gui")]
    use std::path::Path;

    #[test]
    fn test_error_report_uses_display_not_debug() {
        let report = error_report(&MbrError::Config(ConfigError::EditingRequiresToken));
        assert!(
            report.starts_with("Error: Configuration error: Editing is enabled"),
            "{report}"
        );
        assert!(!report.contains("EditingRequiresToken"), "{report}");
    }

    #[test]
    fn test_error_report_skips_a_source_repeated_by_its_wrapper() {
        let report = error_report(&MbrError::Config(ConfigError::EditingRequiresToken));
        assert!(!report.contains("caused by"), "{report}");
    }

    #[test]
    fn test_error_report_lists_each_distinct_source() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let err = mbr::errors::MarkdownError::ReadFailed {
            path: "notes/a.md".into(),
            source: io,
        };
        let report = error_report(&MbrError::Markdown(err));
        assert_eq!(
            report,
            "Error: Markdown error: Failed to read markdown file: notes/a.md\n  caused by: no such file"
        );
    }

    #[test]
    fn test_is_loopback_host_loopback_addresses() {
        assert!(is_loopback_host([127, 0, 0, 1]));
        assert!(is_loopback_host([127, 1, 2, 3]));
    }

    #[test]
    fn test_is_loopback_host_non_loopback_addresses() {
        assert!(!is_loopback_host([0, 0, 0, 0]));
        assert!(!is_loopback_host([192, 168, 1, 10]));
        assert!(!is_loopback_host([10, 0, 0, 1]));
    }

    #[test]
    #[cfg(feature = "gui")]
    fn test_needs_folder_picker_root() {
        assert!(needs_folder_picker(Path::new("/")));
    }

    #[test]
    #[cfg(feature = "gui")]
    fn test_needs_folder_picker_normal_path() {
        // A normal path like /Users/foo should not need folder picker
        assert!(!needs_folder_picker(Path::new("/Users/foo")));
    }

    #[test]
    #[cfg(feature = "gui")]
    fn test_windows_launch_needs_picker() {
        let exe_dir = Path::new(r"\\?\C:\Users\me\Downloads\mbr");
        let picker = |p: &str| windows_launch_needs_picker(Path::new(p), Some(exe_dir));
        // The verbatim form canonicalize returns, any case.
        assert!(picker(r"\\?\C:\Windows\System32"));
        assert!(picker(r"\\?\c:\program files\mbr"));
        assert!(picker(r"C:\Program Files (x86)\x"));
        // Double-click on the exe: its own folder.
        assert!(picker(r"\\?\C:\Users\me\Downloads\mbr"));
        assert!(picker(r"C:\Users\me\Downloads\mbr"));
        // A real folder, including one merely named like a system folder.
        assert!(!picker(r"\\?\C:\Users\me\notes"));
        assert!(!picker(r"\\?\C:\Windows-notes"));
        assert!(!picker(r"\\?\UNC\server\share\notes"));
        assert!(!windows_launch_needs_picker(
            Path::new(r"\\?\C:\Users\me\notes"),
            None
        ));
    }

    #[test]
    #[cfg(feature = "gui")]
    fn test_needs_folder_picker_current_dir() {
        // Current directory "." should not need folder picker when it resolves to a real path
        // This test depends on where it's run from
        let cwd = std::env::current_dir().unwrap();
        if cwd.components().count() > 1 {
            assert!(!needs_folder_picker(&cwd));
        }
    }
}

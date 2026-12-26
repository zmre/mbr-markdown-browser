extern crate image;
use crate::Config;
use crate::config::MenuBarVisibility;
use crate::errors::BrowserError;
use crate::external_open::{
    OutsideOpenRequest, SiteOrigin, apply_decision, decide_without_frame_info, gui_active,
    mark_gui_active, open_external, parse_ipc_open_outside_request, parse_ipc_open_request,
    parse_ipc_reveal_request, resolve_reveal_target, reveal_in_file_manager,
};
use crate::live::LiveServer;
use crate::pdf_config::PdfConfig;
use crate::pdf_export::{
    self, EditorState, ExportEvent, ExportSession, ExportSink, OutputTarget, PdfFlags, PdfOptions,
    PendingOutput, parse_editor_state,
};
use crate::report_update::flow::{Action, TOAST_MS};
use crate::report_update::request::parse_request;
use crate::report_update::window::{PressEvent, ReportUpdater};
use muda::{
    AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
    accelerator::{Accelerator, Code, Modifiers},
};
use parking_lot::RwLock;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use tao::{
    event::{ElementState, Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    keyboard::ModifiersState,
    window::{Icon, WindowBuilder},
};
// The two keyboard routes read different halves of a key event, and each half is
// dead weight on the other's platforms. Linux matches the key's *meaning*
// through `linux_shortcut_for`; everywhere else the lone Alt+arrow arm reads the
// raw key code.
#[cfg(target_os = "linux")]
use tao::keyboard::Key;
#[cfg(not(target_os = "linux"))]
use tao::keyboard::KeyCode;
use tokio::task::JoinHandle;
use wry::NewWindowResponse;
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;

use crate::webview_data::WebViewStorage;

// Scripts driving the GUI-only `<mbr-find-bar>` element from the native Edit menu.
//
// These are `&'static str` rather than a function returning `String` so the event loop
// never allocates to dispatch a keystroke.
//
// NOTE: a Rust line-continuation backslash strips the newline *and* all leading
// whitespace on the next line, so every JS statement below must end with `;`. There is
// no newline left for ASI to insert one.

/// Open the find bar, polling until the custom element has upgraded.
///
/// `templates/_scripts.html` loads the components bundle with `defer type="module"`, so
/// the element may not be defined yet when the first Cmd+F lands. The retry is bounded
/// (40 attempts x 25ms = 1s) and cancels itself on success. `open()` is idempotent on the
/// TS side, so a duplicate menu event cannot toggle the bar shut.
const FIND_OPEN_SCRIPT: &str = "(()=>{let n=0;const go=()=>{\
    const e=document.querySelector('mbr-find-bar');\
    if(e&&typeof e.open==='function'){e.open();return;}\
    if(++n<40)setTimeout(go,25);\
    };go();})()";

/// Advance to the next match. Single-shot: the bar must already be open to have matches.
const FIND_NEXT_SCRIPT: &str = "(()=>{\
    const e=document.querySelector('mbr-find-bar');\
    if(e&&typeof e.findNext==='function')e.findNext();\
    })()";

/// Step back to the previous match. Single-shot, as with `FIND_NEXT_SCRIPT`.
const FIND_PREV_SCRIPT: &str = "(()=>{\
    const e=document.querySelector('mbr-find-bar');\
    if(e&&typeof e.findPrevious==='function')e.findPrevious();\
    })()";

/// The page global the Edit menu's "Copy Page as …" items call
/// (`components/src/copy-content.ts`, `COPY_PAGE_GLOBAL`). It names a JS
/// function from a Rust string, so nothing checks it at compile time; a test
/// here and one in `copy-content.test.ts` pin both halves of the spelling.
#[cfg(test)]
const COPY_PAGE_GLOBAL: &str = "mbrCopyPage";

/// Copy the whole note as rich text (HTML + plain text) through
/// `window.mbrCopyPage`, polling while the deferred bundle loads, like
/// `FIND_OPEN_SCRIPT`. WKWebView runs `evaluateJavaScript` as a user gesture,
/// which the page's clipboard write needs; the first attempt is synchronous so
/// that holds whenever the bundle is already there.
const COPY_PAGE_RICH_SCRIPT: &str = "(()=>{let n=0;const go=()=>{\
    const f=window.mbrCopyPage;\
    if(typeof f==='function'){f('rich');return;}\
    if(++n<40)setTimeout(go,25);\
    };go();})()";

/// Copy the whole note as its markdown source (frontmatter dropped), or as
/// plain text where the page cannot read its source. See
/// `COPY_PAGE_RICH_SCRIPT`.
const COPY_PAGE_MARKDOWN_SCRIPT: &str = "(()=>{let n=0;const go=()=>{\
    const f=window.mbrCopyPage;\
    if(typeof f==='function'){f('markdown');return;}\
    if(++n<40)setTimeout(go,25);\
    };go();})()";

/// A transient message in the visible page: the page's own `.mbr-toast`
/// (theme.css's "Toast" section, the element `components/src/toast.ts`
/// creates), with a minimal inline style where a custom theme has none.
/// `message` travels as a JSON string literal, so it cannot break out of it.
fn toast_script(message: &str, duration_ms: u32) -> String {
    let text = serde_json::Value::from(message).to_string();
    format!(
        "(()=>{{document.querySelectorAll('.mbr-toast').forEach(e=>e.remove());\
         const t=document.createElement('div');t.className='mbr-toast';\
         t.setAttribute('role','status');t.setAttribute('aria-live','polite');\
         t.textContent={text};document.body.appendChild(t);\
         if(getComputedStyle(t).position==='static'){{Object.assign(t.style,{{position:'fixed',\
         bottom:'1.5rem',left:'50%',transform:'translateX(-50%)',padding:'.5rem 1rem',\
         borderRadius:'.5rem',background:'#333',color:'#fff',zIndex:'2147483647'}});}}\
         setTimeout(()=>t.remove(),{duration_ms});}})()"
    )
}

/// How long the Save as PDF toasts stay up.
const PDF_TOAST_MS: u32 = 3000;

/// Characters no file name may hold on some platform this runs on.
const FORBIDDEN_FILE_NAME_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// The Save as PDF dialog's suggested name: the page title made safe for a
/// file name, else the page's last URL segment (the note's stem), else
/// `page`; always ending `.pdf`.
fn default_pdf_file_name(title: &str, url: &str) -> String {
    let clean = |raw: &str| -> String {
        let words: Vec<&str> = raw
            .split(|c: char| {
                c.is_control() || c.is_whitespace() || FORBIDDEN_FILE_NAME_CHARS.contains(&c)
            })
            .filter(|w| !w.is_empty())
            .collect();
        let joined: String = words.join(" ").chars().take(120).collect();
        joined
            .trim_matches(|c: char| c == '.' || c.is_whitespace())
            .to_owned()
    };
    let from_url = || {
        url::Url::parse(url)
            .ok()
            .and_then(|u| {
                u.path_segments()?
                    .rfind(|segment| !segment.is_empty())
                    .map(|segment| {
                        percent_encoding::percent_decode_str(segment)
                            .decode_utf8_lossy()
                            .into_owned()
                    })
            })
            .map(|segment| clean(&segment))
            .filter(|name| !name.is_empty())
    };
    let stem = Some(clean(title))
        .filter(|name| !name.is_empty())
        .or_else(from_url)
        .unwrap_or_else(|| "page".to_owned());
    format!("{stem}.pdf")
}

/// Where the Save as PDF dialog opens: the folder used last, else
/// `~/Documents`, else wherever the platform likes.
fn pdf_dialog_directory(last: Option<&Path>) -> Option<PathBuf> {
    last.map(Path::to_path_buf)
        .filter(|dir| dir.is_dir())
        .or_else(|| {
            crate::config::home_dir()
                .map(|home| home.join("Documents"))
                .filter(|dir| dir.is_dir())
        })
}

/// A chosen save path, with `.pdf` added when the user typed none.
fn with_pdf_extension(mut path: PathBuf) -> PathBuf {
    let has_pdf = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    if !has_pdf {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".pdf");
        path.set_file_name(name);
    }
    path
}

/// The page Save as PDF… exports: the one on screen, without its fragment.
/// A fragment only scrolls on screen, and some are commands to the page
/// (`#mbr-edit` opens the editor), which the export view must not run.
fn pdf_export_url(on_screen: &str) -> String {
    on_screen
        .split_once('#')
        .map_or(on_screen, |(page, _)| page)
        .to_owned()
}

/// Shows an error dialog without blocking the event loop (a modal dialog
/// spins its own run loop, and this one is the loop it would spin inside).
fn show_error_dialog(title: &'static str, description: String) {
    std::thread::spawn(move || error_dialog(title, &description));
}

/// Refuses a GUI launch whose webview could not be created at all — Windows
/// without the WebView2 Runtime — before any window, picker or server, so the
/// startup error says what to install instead of "Failed to create webview".
pub fn require_webview_runtime() -> Result<(), BrowserError> {
    if crate::webview_data::webview_runtime_available() {
        Ok(())
    } else {
        Err(BrowserError::WebView2Missing)
    }
}

/// Shows an error dialog and waits for it to be dismissed. For a GUI launch
/// that failed before (or without) an event loop, where the dialog is the
/// only place the error shows: a Windows GUI-subsystem `mbr.exe` started
/// from Explorer has no console for stderr.
pub fn show_startup_error_dialog(description: &str) {
    error_dialog("mbr could not start", description);
}

pub(crate) fn error_dialog(title: &str, description: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(description)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Custom user events for the event loop
enum UserEvent {
    MenuEvent(MenuEvent),
    /// The user picked a folder or a markdown file to open, from
    /// [`spawn_open_picker`]. Which one it is gets sorted out by
    /// [`start_server_for`]/[`crate::launch_url::resolve_launch_url_path`],
    /// not here — the event loop only needs somewhere to land.
    PathSelected(PathBuf),
    /// A server asked for by `Open…` is listening.
    ///
    /// Carries the `JoinHandle` so the event loop — the only place that knows
    /// which server is current — can abort the one being replaced.
    ServerReady {
        handle: JoinHandle<()>,
        server: Arc<LiveServer>,
        url: String,
    },
    /// Cmd/Ctrl+R: reload the configuration, then the page
    /// ([`Shortcut::Reload`]).
    Reload,
    /// The configuration reload asked for by [`UserEvent::Reload`] is done
    /// (applied, unchanged or refused): reload the page on screen.
    ReloadPage,
    /// A server asked for by `Open…` never came up. The old one is still
    /// running, so the window keeps working; `path` is only for the message.
    ServerFailed {
        path: PathBuf,
    },
    /// The info panel's reveal button: show this repository-relative file in
    /// the platform's file manager. Validated by
    /// [`crate::external_open::parse_ipc_reveal_request`]; resolved against the
    /// *current* server's repository in the event loop, the only place that
    /// knows which one that is.
    Reveal(crate::vault::VaultPath),
    /// A report's "Update charts and tables" button: update this note of the
    /// open repository. Validated by
    /// [`crate::report_update::request::parse_request`]. `sender` is the page
    /// that asked, checked again when the event is handled: another folder may
    /// have opened since, and the path was not about that one.
    UpdateReport {
        path: crate::vault::VaultPath,
        sender: String,
    },
    /// News from the update asked for by [`UserEvent::UpdateReport`].
    ReportPress(PressEvent),
    /// File → Save as PDF… ([`Shortcut::SaveAsPdf`]): ask where, then export.
    SavePdf,
    /// The Save as PDF dialog closed: export `url` to `path` with `pdf`, or
    /// (`path` = `None`) the user cancelled.
    SavePdfTo {
        path: Option<PathBuf>,
        url: String,
        pdf: Box<PdfConfig>,
    },
    /// Progress of the running export ([`ExportSession::handle`]).
    Export(ExportEvent),
    /// The visible page started loading: the editor cannot be open there yet.
    PageLoading,
    /// The page's in-browser editor opened or closed (`mbr:editor-state:*`).
    EditorState(EditorState),
    /// The visible page finished loading (its URL): the first one starts the
    /// update check's startup flow, and a report just updated says so.
    PageLoaded(String),
    /// News from the update check's background flow.
    #[cfg(feature = "update-check")]
    Update(crate::update_check::gui::UpdateEvent),
}

/// Context needed to launch and manage the browser window
pub struct BrowserContext {
    pub url: String,
    pub server_handle: JoinHandle<()>,
    /// The server `server_handle` runs, for reloading its configuration.
    pub server: Arc<LiveServer>,
    pub config: Config,
    pub tokio_runtime: tokio::runtime::Handle,
}

/// What the initial window should show.
///
/// `Known` is every launch there has ever been until now: `main.rs` resolves
/// a URL and starts a server synchronously, before the window exists at all.
///
/// `Deferred` is macOS-only, and reachable in exactly the one case `Known`
/// cannot cover: `main::needs_folder_picker` found no meaningful CLI path,
/// which normally means "show the picker" — except the same launch may
/// really be Finder asking to open a specific file (right-click → Open
/// With, or a plain double-click once `MBR.app` claims the extension — see
/// `CFBundleDocumentTypes` in `macos/MBR.app-template/Contents/Info.plist`).
/// Finder's request reaches this process as a `tao::event::Event::Opened`,
/// wrapping `application(_:open:)`, which Apple documents as firing
/// *before* `applicationDidFinishLaunching`.
///
/// That ordering is what makes a race-free (no timeout, no "wait and see")
/// implementation possible, but only once one more fact is pinned down: tao
/// wires `application(_:open:)`/`applicationDidFinishLaunching:` straight
/// through to the callback installed by `AppState::set_callback`, which
/// `EventLoop::run` calls immediately before `[NSApp run]` — i.e. before
/// either can fire. So as long as a callback is installed (this function
/// always installs one, whether or not the target is known yet), tao
/// delivers `Event::Opened` synchronously ahead of
/// `Event::NewEvents(StartCause::Init)` when Finder asked for a file, and
/// only `Init` (with no preceding `Opened`) when it did not. A `Deferred`
/// launch builds its window on a placeholder page and lets the first tick of
/// the event loop decide between the two — see the `Event::Opened` /
/// `Event::NewEvents(StartCause::Init)` arms in [`launch_browser`] — then
/// hands off to the exact same `UserEvent::PathSelected` →
/// [`start_server_for`] → `UserEvent::ServerReady` pipeline `Open…`
/// already uses, so a Finder-opened file resolves to a URL through the one
/// path every other launch already goes through
/// ([`crate::launch_url::resolve_launch_url_path`]).
///
/// This type only covers the *first* decision. `Event::Opened` can arrive
/// again later, in either `Known` or `Deferred` process — see the
/// `Event::Opened` arm in [`launch_browser`] for why a later one repoints the
/// window instead of being ignored.
pub enum InitialLaunch {
    /// Boxed because `BrowserContext` (carrying the full [`Config`]) is far
    /// larger than the handful of bytes in `Deferred`, and `clippy` flags the
    /// gap.
    Known(Box<BrowserContext>),
    #[cfg(target_os = "macos")]
    Deferred {
        tokio_runtime: tokio::runtime::Handle,
    },
}

/// About metadata for the application
fn about_metadata() -> AboutMetadata {
    AboutMetadata {
        name: Some("mbr".to_string()),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        short_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        authors: Some(vec!["zmre".to_string()]),
        comments: Some("A markdown viewer and browser".to_string()),
        copyright: Some("Copyright © 2025".to_string()),
        license: Some("MIT".to_string()),
        website: Some("https://github.com/zmre/mbr".to_string()),
        website_label: Some("GitHub".to_string()),
        ..Default::default()
    }
}

/// Log (rather than panic on) a menu construction failure.
///
/// A failed append leaves that menu degraded or empty, which is a cosmetic
/// problem; crashing the GUI at startup would be far worse.
fn log_menu_result(what: &str, result: Result<(), muda::Error>) {
    if let Err(e) = result {
        tracing::error!("Failed to append {what}: {e}");
    }
}

/// Menu items for history navigation
struct HistoryMenuItems {
    back: MenuItem,
    forward: MenuItem,
}

/// Menu items for find-in-page
///
/// wry wraps a bare webview with no browser chrome, so nothing claims Cmd+F.
/// These items drive the GUI-only `<mbr-find-bar>` element via `evaluate_script`.
struct FindMenuItems {
    open: MenuItem,
    next: MenuItem,
    prev: MenuItem,
}

/// Edit menu items copying the whole note (`window.mbrCopyPage`).
struct CopyPageMenuItems {
    rich: MenuItem,
    markdown: MenuItem,
}

/// Handles to menu items needed for event matching after the menu bar is built
struct MenuHandles {
    menu_bar: Menu,
    open_item: MenuItem,
    reload_item: MenuItem,
    print_item: MenuItem,
    save_pdf_item: MenuItem,
    history_items: HistoryMenuItems,
    find_items: FindMenuItems,
    copy_page_items: CopyPageMenuItems,
    window_menu: Submenu,
    /// The update check's setup and its menu items (`None` where this copy
    /// never checks).
    #[cfg(feature = "update-check")]
    update: (
        crate::update_check::UpdateEnv,
        Option<crate::update_check::gui::UpdateMenu>,
    ),
}

/// Build the application menu bar with standard menus
/// On macOS, creates proper app menu with About, Services, Hide, Quit
/// On Windows/Linux, puts About in Help menu and Quit in File menu
fn build_menu_bar() -> MenuHandles {
    let menu_bar = Menu::new();

    // Check for Updates… and its startup toggle: the app menu on macOS, the
    // Help menu elsewhere; absent where this copy never checks (Nix, the env
    // switch). Building them reads no file.
    #[cfg(feature = "update-check")]
    let update_env = crate::update_check::UpdateEnv::detect();
    #[cfg(feature = "update-check")]
    let update_menu = crate::update_check::gui::UpdateMenu::new(&update_env);

    // macOS: First menu is the app menu (named after the app)
    // Contains About, Services, Hide, Hide Others, Show All, Quit
    #[cfg(target_os = "macos")]
    let app_menu = {
        let app_menu = Submenu::new("mbr", true);
        log_menu_result(
            "app menu items",
            app_menu.append_items(&[
                &PredefinedMenuItem::about(None, Some(about_metadata())),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::services(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::hide(None),
                &PredefinedMenuItem::hide_others(None),
                &PredefinedMenuItem::show_all(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::quit(None),
            ]),
        );
        #[cfg(feature = "update-check")]
        if let Some(update_menu) = &update_menu {
            let [check_now, at_startup] = update_menu.items();
            log_menu_result(
                "update menu items",
                app_menu.insert_items(
                    &[check_now, at_startup, &PredefinedMenuItem::separator()],
                    2,
                ),
            );
        }
        app_menu
    };

    // File menu
    let file_menu = Submenu::new("&File", true);

    // The "command" modifier: Cmd on macOS, Ctrl elsewhere.
    //
    // `Modifiers::META` is Cmd on macOS but the *Super/Windows* key on Linux and
    // Windows, where it belongs to the desktop — a tiling compositor such as
    // Hyprland binds nearly the whole Super range, so a menu item accelerated
    // with it is not merely non-standard, it never fires. Every accelerator that
    // is Cmd-something on macOS has to make this choice; the ones below that
    // already spell it out inline predate this constant.
    #[cfg(target_os = "macos")]
    let command_modifier = Modifiers::META;
    #[cfg(not(target_os = "macos"))]
    let command_modifier = Modifiers::CONTROL;

    let open_item = MenuItem::with_id(
        "open",
        "&Open...",
        true,
        Some(Accelerator::new(command_modifier, Code::KeyO)),
    );

    let reload_item = MenuItem::with_id(
        "reload",
        "&Reload",
        true,
        Some(Accelerator::new(command_modifier, Code::KeyR)),
    );

    // Print is Cmd+P on macOS but **Ctrl+Shift+P** elsewhere. Plain Ctrl+P is
    // "previous item" in mbr's own lists (the readline pair with Ctrl+N), and a
    // native accelerator would take it away from the page it belongs to.
    #[cfg(target_os = "macos")]
    let print_modifier = command_modifier;
    #[cfg(not(target_os = "macos"))]
    let print_modifier = Modifiers::CONTROL | Modifiers::SHIFT;

    let print_item = MenuItem::with_id(
        "print",
        "&Print…",
        true,
        Some(Accelerator::new(print_modifier, Code::KeyP)),
    );

    // Save as PDF is Cmd+Shift+P on macOS and **Ctrl+Alt+P** elsewhere, where
    // Ctrl+Shift+P is already Print (see above). Disabled where the platform
    // has no export backend yet; toggled with the editor afterwards.
    #[cfg(target_os = "macos")]
    let save_pdf_modifier = Modifiers::META | Modifiers::SHIFT;
    #[cfg(not(target_os = "macos"))]
    let save_pdf_modifier = Modifiers::CONTROL | Modifiers::ALT;

    let save_pdf_item = MenuItem::with_id(
        "save_pdf",
        "Save as P&DF…",
        pdf_export::BACKEND_AVAILABLE,
        Some(Accelerator::new(save_pdf_modifier, Code::KeyP)),
    );

    #[cfg(target_os = "macos")]
    log_menu_result(
        "file menu items",
        file_menu.append_items(&[
            &open_item,
            &PredefinedMenuItem::separator(),
            &reload_item,
            &PredefinedMenuItem::separator(),
            &print_item,
            &save_pdf_item,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::close_window(Some("Close Window")),
        ]),
    );

    #[cfg(not(target_os = "macos"))]
    log_menu_result(
        "file menu items",
        file_menu.append_items(&[
            &open_item,
            &PredefinedMenuItem::separator(),
            &reload_item,
            &PredefinedMenuItem::separator(),
            &print_item,
            &save_pdf_item,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::close_window(Some("Close Window")),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::quit(None),
        ]),
    );

    // Find uses Cmd+F / Cmd+G / Shift+Cmd+G on macOS, Ctrl+F / F3 / Shift+F3 elsewhere.
    // F3 rather than Ctrl+G off macOS: Ctrl+G is already the info panel's binding.
    #[cfg(target_os = "macos")]
    let find_accelerator = Accelerator::new(Modifiers::META, Code::KeyF);
    #[cfg(not(target_os = "macos"))]
    let find_accelerator = Accelerator::new(Modifiers::CONTROL, Code::KeyF);

    #[cfg(target_os = "macos")]
    let find_next_accelerator = Accelerator::new(Modifiers::META, Code::KeyG);
    #[cfg(not(target_os = "macos"))]
    let find_next_accelerator = Accelerator::new(Modifiers::empty(), Code::F3);

    #[cfg(target_os = "macos")]
    let find_prev_accelerator = Accelerator::new(Modifiers::META | Modifiers::SHIFT, Code::KeyG);
    #[cfg(not(target_os = "macos"))]
    let find_prev_accelerator = Accelerator::new(Modifiers::SHIFT, Code::F3);

    let find_item = MenuItem::with_id("find", "&Find…", true, Some(find_accelerator));
    let find_next_item =
        MenuItem::with_id("find_next", "Find &Next", true, Some(find_next_accelerator));
    let find_prev_item = MenuItem::with_id(
        "find_prev",
        "Find &Previous",
        true,
        Some(find_prev_accelerator),
    );

    // No accelerators: every Cmd/Ctrl+Shift+C/Option+C chord is already
    // somebody's (devtools, the page), and these are occasional.
    let copy_page_rich_item =
        MenuItem::with_id("copy_page_rich", "Copy Page as &Rich Text", true, None);
    let copy_page_markdown_item =
        MenuItem::with_id("copy_page_markdown", "Copy Page as &Markdown", true, None);

    // Edit menu with standard clipboard operations
    let edit_menu = Submenu::new("&Edit", true);
    log_menu_result(
        "edit menu items",
        edit_menu.append_items(&[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
            &PredefinedMenuItem::separator(),
            &copy_page_rich_item,
            &copy_page_markdown_item,
            &PredefinedMenuItem::separator(),
            &find_item,
            &find_next_item,
            &find_prev_item,
        ]),
    );

    // View menu
    let view_menu = Submenu::new("&View", true);
    // Cmd+Option+I on macOS, Ctrl+Shift+I elsewhere -- the inspector shortcut
    // every browser uses on that platform.
    #[cfg(target_os = "macos")]
    let devtools_modifiers = Modifiers::META | Modifiers::ALT;
    #[cfg(not(target_os = "macos"))]
    let devtools_modifiers = Modifiers::CONTROL | Modifiers::SHIFT;

    let devtools_item = MenuItem::with_id(
        "devtools",
        "Toggle Developer Tools",
        true,
        Some(Accelerator::new(devtools_modifiers, Code::KeyI)),
    );
    log_menu_result(
        "view menu items",
        view_menu.append_items(&[
            &PredefinedMenuItem::fullscreen(None),
            &PredefinedMenuItem::separator(),
            &devtools_item,
        ]),
    );

    // History menu with Back/Forward navigation
    let history_menu = Submenu::new("&History", true);
    // Cmd+[ / Cmd+] is the macOS convention; Alt+arrow is everyone else's, and
    // is also what the keyboard route below already answers, so the menu now
    // advertises the key that actually works there.
    #[cfg(target_os = "macos")]
    let (back_accelerator, forward_accelerator) = (
        Accelerator::new(Modifiers::META, Code::BracketLeft),
        Accelerator::new(Modifiers::META, Code::BracketRight),
    );
    #[cfg(not(target_os = "macos"))]
    let (back_accelerator, forward_accelerator) = (
        Accelerator::new(Modifiers::ALT, Code::ArrowLeft),
        Accelerator::new(Modifiers::ALT, Code::ArrowRight),
    );

    let back_item = MenuItem::with_id("back", "&Back", true, Some(back_accelerator));
    let forward_item = MenuItem::with_id("forward", "&Forward", true, Some(forward_accelerator));
    log_menu_result(
        "history menu items",
        history_menu.append_items(&[&back_item, &forward_item]),
    );

    let history_items = HistoryMenuItems {
        back: back_item,
        forward: forward_item,
    };

    // Window menu
    let window_menu = Submenu::new("&Window", true);
    log_menu_result(
        "window menu items",
        window_menu.append_items(&[
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::maximize(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::bring_all_to_front(None),
        ]),
    );

    // Help menu - only needed on non-macOS for About
    #[cfg(not(target_os = "macos"))]
    let help_menu = {
        let help_menu = Submenu::new("&Help", true);
        log_menu_result(
            "help menu items",
            help_menu.append_items(&[&PredefinedMenuItem::about(None, Some(about_metadata()))]),
        );
        #[cfg(feature = "update-check")]
        if let Some(update_menu) = &update_menu {
            let [check_now, at_startup] = update_menu.items();
            log_menu_result(
                "update menu items",
                help_menu.prepend_items(&[check_now, at_startup, &PredefinedMenuItem::separator()]),
            );
        }
        help_menu
    };

    // Build menu bar - order matters, especially on macOS
    #[cfg(target_os = "macos")]
    log_menu_result(
        "menus to menu bar",
        menu_bar.append_items(&[
            &app_menu,
            &file_menu,
            &edit_menu,
            &view_menu,
            &history_menu,
            &window_menu,
        ]),
    );

    #[cfg(not(target_os = "macos"))]
    log_menu_result(
        "menus to menu bar",
        menu_bar.append_items(&[
            &file_menu,
            &edit_menu,
            &view_menu,
            &history_menu,
            &window_menu,
            &help_menu,
        ]),
    );

    // On macOS, set the Window menu as the windows menu for proper window management
    #[cfg(target_os = "macos")]
    window_menu.set_as_windows_menu_for_nsapp();

    let find_items = FindMenuItems {
        open: find_item,
        next: find_next_item,
        prev: find_prev_item,
    };

    let copy_page_items = CopyPageMenuItems {
        rich: copy_page_rich_item,
        markdown: copy_page_markdown_item,
    };

    MenuHandles {
        menu_bar,
        open_item,
        reload_item,
        print_item,
        save_pdf_item,
        history_items,
        find_items,
        copy_page_items,
        window_menu,
        #[cfg(feature = "update-check")]
        update: (update_env, update_menu),
    }
}

/// Hand an off-site URL to the operating system's default handler.
///
/// A failure is logged rather than surfaced: the in-window navigation has
/// already been refused by the time we get here, and there is nothing useful a
/// dialog could offer for "no application claims `zoommtg:`".
fn open_with_system_handler(url: &str) {
    tracing::debug!("Opening {url} with the system default handler");
    if let Err(e) = open_external(url) {
        tracing::warn!("Could not open {url} externally: {e}");
    }
}

/// Spawn a thread to show the open picker and send the result via the event
/// loop proxy.
///
/// A thread, not a direct call, because the picker must not block the tao
/// event loop thread while the user is looking at the dialog — the window
/// backing it (and every other window's paint/input) is pumped from here.
/// `crate::open_picker::pick_file_or_folder` is itself safe to call off the
/// main thread on every platform: its macOS path already dispatches through
/// rfd's `run_on_main`, which this code relied on even before there was a
/// combined file-or-folder picker to call.
fn spawn_open_picker(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let markdown_extensions = Config::default().markdown_extensions;
        if let Some(path) = crate::open_picker::pick_file_or_folder(
            "Open a Markdown Folder or File",
            &markdown_extensions,
        ) {
            let _ = proxy.send_event(UserEvent::PathSelected(path));
        }
    });
}

/// Shows the Save as PDF dialog on a thread of its own (it must not block the
/// event loop; rfd hands it to the main thread where the platform needs it),
/// with the `[pdf]` configuration the current server applies, and reports the
/// answer as [`UserEvent::SavePdfTo`].
fn spawn_pdf_save_dialog(
    proxy: EventLoopProxy<UserEvent>,
    server: Option<Arc<LiveServer>>,
    runtime: tokio::runtime::Handle,
    url: String,
    file_name: String,
    directory: Option<PathBuf>,
) {
    std::thread::spawn(move || {
        // A plain thread, not a runtime one, so blocking on the runtime is
        // allowed; the lock is held for a clone.
        let pdf = server
            .map(|server| runtime.block_on(server.config()).pdf)
            .unwrap_or_default();
        let mut dialog = rfd::FileDialog::new()
            .set_title("Save as PDF")
            .set_file_name(file_name)
            .add_filter("PDF", &["pdf"]);
        if let Some(directory) = directory {
            dialog = dialog.set_directory(directory);
        }
        let path = dialog.save_file();
        let _ = proxy.send_event(UserEvent::SavePdfTo {
            path,
            url,
            pdf: Box::new(pdf),
        });
    });
}

/// Shows a note in the platform's file manager, if it is a file the current
/// server serves (see [`resolve_reveal_target`]). Anything else is refused
/// quietly: the request came from page content.
fn reveal_note(server: Option<&LiveServer>, path: &crate::vault::VaultPath) {
    let Some(server) = server else {
        return;
    };
    let current = server.current();
    let repo = current.repo();
    let Some(target) =
        resolve_reveal_target(repo.vault().as_ref(), repo.exempt_hidden_dirs(), path)
    else {
        tracing::debug!("Refusing to reveal {path}: not a file this repository serves");
        return;
    };
    if let Err(e) = reveal_in_file_manager(&target) {
        tracing::warn!("Could not reveal {}: {e}", target.display());
    }
}

/// Whether an outside link's Open… panel is up. A page can post the request
/// as often as it likes; this keeps it to one panel at a time.
static OUTSIDE_PICKER_OPEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Shows the Open… panel for an outside link (`/.mbr/outside/`), starting where
/// the link points, and opens whatever the user picks exactly as Open…/Cmd+O
/// does — replacing the current folder. Cancelling does nothing.
///
/// The request only positions the panel (see
/// [`crate::external_open::parse_ipc_open_outside_request`]); a second request
/// while one panel is up is dropped.
fn spawn_outside_open_picker(proxy: EventLoopProxy<UserEvent>, request: OutsideOpenRequest) {
    use std::sync::atomic::Ordering;
    if OUTSIDE_PICKER_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        tracing::debug!("Ignoring an outside-link Open… while its panel is up");
        return;
    }
    std::thread::spawn(move || {
        let markdown_extensions = Config::default().markdown_extensions;
        let picked = crate::open_picker::pick_file_or_folder_from(
            "Open a Markdown Folder or File",
            &markdown_extensions,
            Some(&request.directory),
            request.file_name.as_deref(),
        );
        OUTSIDE_PICKER_OPEN.store(false, Ordering::Release);
        if let Some(path) = picked {
            let _ = proxy.send_event(UserEvent::PathSelected(path));
        }
    });
}

/// Start a server for `path` and resolve once it is listening.
///
/// **Async on purpose.** This used to be a synchronous `reinit_server` that
/// spawned the server and then called `Handle::block_on` to wait for its port —
/// from the tao event-loop callback, which `main` runs *inside* `#[tokio::main]`'s
/// runtime. Blocking a runtime thread on that runtime is an immediate panic:
///
/// > Cannot start a runtime from within a runtime. This happens because a
/// > function (like `block_on`) attempted to block the current thread while the
/// > thread is being used to drive asynchronous tasks.
///
/// so **Open… aborted the process on every platform**, the moment a folder
/// was chosen. The port now comes back through the event loop instead
/// ([`UserEvent::ServerReady`]), which also keeps the window responsive while a
/// large repository is scanned.
///
/// `path` may now name a markdown file as well as a folder — the picker
/// behind `Open…` can return either — so the returned URL is not always the
/// bare repository root: [`crate::launch_url::resolve_launch_url_path`] picks
/// the same directory/media-viewer/markdown-page URL `main.rs` resolves for
/// the initial launch, so a picked file opens directly rather than dropping
/// the user at the repository root they'd have to navigate away from.
async fn start_server_for(path: PathBuf) -> Result<StartedServer, BrowserError> {
    let absolute_path = path.canonicalize().map_err(|e| {
        tracing::error!("Failed to canonicalize path: {e}");
        BrowserError::ServerStartFailed
    })?;

    // The GUI's defaults (editing on), like the first folder `main` opened.
    // Read the same way again on every configuration reload.
    let reader_path = absolute_path.clone();
    let read_config: crate::live::ConfigReader =
        Arc::new(move || Config::read_for_gui(&reader_path));
    let config = read_config().map_err(|e| {
        tracing::error!("Failed to read config: {e}");
        BrowserError::ServerStartFailed
    })?;

    let is_directory = absolute_path.is_dir();
    // `find_root_dir` (via `Config::read`) always derives `root_dir` from an
    // ancestor of `absolute_path`, so this can only fail if that invariant is
    // ever broken — treated as "no meaningful relative path" rather than a
    // hard error, since a wrong root URL is far less disruptive than refusing
    // to open the folder at all.
    let relative_path = pathdiff::diff_paths(&absolute_path, &config.root_dir).unwrap_or_default();

    let customize = crate::report_update::window::server_customizer(&config.root_dir);
    let server =
        LiveServer::init_with(config.clone(), true, read_config, customize).map_err(|e| {
            tracing::error!("Server init failed: {e}");
            BrowserError::ServerStartFailed
        })?;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<u16>();
    let serving = Arc::clone(&server);
    let handle = tokio::spawn(async move {
        // A failed bind drops `ready_tx`, which is what tells the awaiter
        // below that this will never be ready.
        if let Err(e) = serving.start_with_port_retry(Some(ready_tx), 10).await {
            tracing::error!("Server error: {e}");
        }
    });

    let port = ready_rx.await.map_err(|_| {
        // The task dropped the sender, so it has already logged the cause.
        handle.abort();
        BrowserError::ServerStartFailed
    })?;

    let url_path = crate::launch_url::resolve_launch_url_path(
        &relative_path,
        is_directory,
        &config.markdown_extensions,
    );
    let base_url = url::Url::parse(&format!("http://{}:{}/", config.host, port)).map_err(|e| {
        tracing::error!("Failed to build server URL: {e}");
        BrowserError::ServerStartFailed
    })?;
    let url = base_url.join(&url_path).map_err(|e| {
        tracing::error!("Failed to build launch URL: {e}");
        BrowserError::ServerStartFailed
    })?;

    Ok(StartedServer {
        handle,
        server,
        url: url.to_string(),
    })
}

/// A server [`start_server_for`] brought up: the task serving it, the server
/// (for reloading its configuration) and the URL to open.
struct StartedServer {
    handle: JoinHandle<()>,
    server: Arc<LiveServer>,
    url: String,
}

/// Reloads the page on screen — not the URL the window was opened on, which
/// may be pages ago. Falls back to `fallback` when the webview has no URL to
/// give (no page yet).
fn reload_page(webview: &wry::WebView, fallback: &str) {
    let url = webview
        .url()
        .ok()
        .filter(|url| !url.is_empty() && url != "about:blank")
        .unwrap_or_else(|| fallback.to_owned());
    if let Err(e) = webview.load_url(&url) {
        tracing::warn!("Could not reload {url}: {e}");
    }
}

/// Carries out what a report update asks of the page on screen.
fn perform_report_actions(webview: &wry::WebView, actions: impl IntoIterator<Item = Action>) {
    for action in actions {
        let done = match action {
            // Not `reload_page`: loading a URL with a fragment again may only
            // scroll.
            Action::Reload => webview.reload(),
            Action::Finish => webview.evaluate_script(crate::report_update::FINISH_SCRIPT),
            Action::Toast(text) => webview.evaluate_script(&toast_script(text, TOAST_MS)),
        };
        if let Err(e) = done {
            tracing::warn!("Could not show the result of a report update: {e}");
        }
    }
}

/// Whether the platform shows the menu bar by default under
/// [`MenuBarVisibility::Auto`].
///
/// False on Linux and true everywhere else, because the *cost* of the bar
/// differs by platform rather than its usefulness. macOS renders the menu in
/// the system-wide bar at the top of the screen, which the window does not pay
/// for; Windows treats an in-window bar as the native convention. Only on Linux
/// is it a `GtkMenuBar` stacked above the page — chrome no other GTK app of this
/// shape has shown since the header-bar era, and under a tiling Wayland
/// compositor there is no global-menu protocol to move it to.
const MENU_BAR_AUTO_VISIBLE: bool = !cfg!(target_os = "linux");

/// Resolve `gui_menu_bar` against the platform default.
///
/// `auto` is a parameter rather than a read of [`MENU_BAR_AUTO_VISIBLE`] so the
/// mapping is testable for both platforms on either one.
fn menu_bar_starts_visible(setting: MenuBarVisibility, auto: bool) -> bool {
    match setting {
        MenuBarVisibility::Auto => auto,
        MenuBarVisibility::Always => true,
        MenuBarVisibility::Never => false,
    }
}

/// Whether F10 may reveal or dismiss the bar at runtime.
///
/// Linux-only, like the key it guards: macOS hangs the menu off the application
/// and Windows keeps its bar unconditionally, so neither has a toggle to gate.
///
/// `never` means never: a user who has turned the bar off in `config.toml` did
/// not ask for a key that brings it back. `auto` and `always` both toggle, so
/// the Linux default — hidden — is still one keystroke from discoverable.
#[cfg(target_os = "linux")]
fn menu_bar_toggle_allowed(setting: MenuBarVisibility) -> bool {
    !matches!(setting, MenuBarVisibility::Never)
}

/// Show or hide the GTK menu bar attached to `window`.
///
/// Hiding the bar does **not** disable any of its actions. `muda` adds its
/// `GtkAccelGroup` to the *window* in `init_for_gtk_window` and never removes it
/// in `hide_for_gtk_window`, so Ctrl+O, Ctrl+P, Ctrl+R, Ctrl+F and the rest keep
/// firing with nothing on screen. That is the entire argument for hiding by
/// default rather than dropping the menu.
///
/// `set_no_show_all(true)` is what makes a hide durable. `gtk_widget_show_all`
/// recurses through the whole tree, so any later `show_all()` on the window —
/// tao's, a theme reload's — would undo a plain `hide()`. The flag is cleared
/// again when showing, so the bar's own `show_all()` in `muda` still works.
/// A window action reachable both from a menu item and from a key.
///
/// One enum for both routes so each action has exactly one implementation in
/// [`perform_shortcut`]. The menu route exists on every platform; the keyboard
/// route is Linux-only, for the reason given on [`linux_shortcut_for`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    /// Opens the picker, which can return either a folder or a markdown file
    /// — see [`spawn_open_picker`].
    Open,
    Reload,
    Print,
    /// File → Save as PDF…; see [`UserEvent::SavePdf`].
    SaveAsPdf,
    Back,
    Forward,
    FindOpen,
    FindNext,
    FindPrev,
    CopyPageRich,
    CopyPageMarkdown,
    /// Quit, or close the only window — the same thing in a one-window app.
    ///
    /// Linux-only, and the one variant with no menu item behind it: Quit and
    /// Close Window are `PredefinedMenuItem`s that the platform activates
    /// itself. It exists because those items go down with a hidden menu bar
    /// along with everything else on it, so the keyboard route has to carry
    /// them — and nothing else does.
    #[cfg(target_os = "linux")]
    Quit,
}

/// The menu-item ids that map to a [`Shortcut`].
///
/// `Quit` has no entry: it is a `PredefinedMenuItem`, which the platform
/// activates itself and which never reaches our handler. It is in `Shortcut`
/// only because the keyboard route has to cover it when the bar is hidden.
struct ShortcutIds {
    open: muda::MenuId,
    reload: muda::MenuId,
    print: muda::MenuId,
    save_pdf: muda::MenuId,
    back: muda::MenuId,
    forward: muda::MenuId,
    find: muda::MenuId,
    find_next: muda::MenuId,
    find_prev: muda::MenuId,
    copy_page_rich: muda::MenuId,
    copy_page_markdown: muda::MenuId,
}

fn shortcut_for_menu_id(id: &muda::MenuId, ids: &ShortcutIds) -> Option<Shortcut> {
    let table = [
        (&ids.open, Shortcut::Open),
        (&ids.reload, Shortcut::Reload),
        (&ids.print, Shortcut::Print),
        (&ids.save_pdf, Shortcut::SaveAsPdf),
        (&ids.back, Shortcut::Back),
        (&ids.forward, Shortcut::Forward),
        (&ids.find, Shortcut::FindOpen),
        (&ids.find_next, Shortcut::FindNext),
        (&ids.find_prev, Shortcut::FindPrev),
        (&ids.copy_page_rich, Shortcut::CopyPageRich),
        (&ids.copy_page_markdown, Shortcut::CopyPageMarkdown),
    ];
    table
        .into_iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, shortcut)| shortcut)
}

/// Carry out an action, whichever route asked for it.
///
/// `evaluate_script` failures are dropped the way the menu handler always has:
/// a webview that cannot run `history.back()` has already gone, and there is
/// nothing a message could offer the user.
fn perform_shortcut(
    shortcut: Shortcut,
    webview: &wry::WebView,
    proxy: &EventLoopProxy<UserEvent>,
    // Read by the `Quit` arm alone, which is Linux-only: everywhere else Quit and
    // Close Window are `PredefinedMenuItem`s the platform activates itself, so
    // nothing that reaches this function ends the event loop. Scoped to this one
    // parameter rather than the whole function, so a genuinely unused argument
    // added later is still a hard error.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] control_flow: &mut ControlFlow,
) {
    match shortcut {
        Shortcut::Open => {
            tracing::debug!("Open requested");
            spawn_open_picker(proxy.clone());
        }
        Shortcut::Reload => {
            // The configuration first, off the event loop; the page follows
            // as `UserEvent::ReloadPage`.
            tracing::debug!("Reload requested");
            let _ = proxy.send_event(UserEvent::Reload);
        }
        Shortcut::Print => {
            tracing::debug!("Print requested");
            if let Err(e) = webview.print() {
                tracing::error!("Print failed: {e}");
            }
        }
        Shortcut::SaveAsPdf => {
            // The event loop holds the state (editor open, an export already
            // running), so the decision is made there.
            tracing::debug!("Save as PDF requested");
            let _ = proxy.send_event(UserEvent::SavePdf);
        }
        Shortcut::Back => {
            tracing::debug!("History back requested");
            let _ = webview.evaluate_script("history.back()");
        }
        Shortcut::Forward => {
            tracing::debug!("History forward requested");
            let _ = webview.evaluate_script("history.forward()");
        }
        Shortcut::FindOpen => {
            tracing::debug!("Find requested");
            let _ = webview.evaluate_script(FIND_OPEN_SCRIPT);
        }
        Shortcut::FindNext => {
            tracing::debug!("Find next requested");
            let _ = webview.evaluate_script(FIND_NEXT_SCRIPT);
        }
        Shortcut::FindPrev => {
            tracing::debug!("Find previous requested");
            let _ = webview.evaluate_script(FIND_PREV_SCRIPT);
        }
        Shortcut::CopyPageRich => {
            tracing::debug!("Copy page as rich text requested");
            let _ = webview.evaluate_script(COPY_PAGE_RICH_SCRIPT);
        }
        Shortcut::CopyPageMarkdown => {
            tracing::debug!("Copy page as markdown requested");
            let _ = webview.evaluate_script(COPY_PAGE_MARKDOWN_SCRIPT);
        }
        #[cfg(target_os = "linux")]
        Shortcut::Quit => {
            tracing::debug!("Quit requested");
            *control_flow = ControlFlow::Exit;
        }
    }
}

/// The action a key press should perform **while the menu bar is hidden**.
///
/// This table exists because hiding a `GtkMenuBar` disables every accelerator
/// hanging off it. `gtk_menu_item_can_activate_accel` chains up the widget
/// ancestry and refuses when any ancestor is not visible, so a hidden bar takes
/// Ctrl+O, Ctrl+R, Ctrl+P, Ctrl+F, F3 and Ctrl+Q down with it — the accelerator
/// group stays attached to the window, but nothing on it will activate.
/// Confirmed by measurement, not by reading: with the bar hidden a synthesised
/// Ctrl+O produced no menu event, and the identical keystroke after F10 did.
///
/// So on Linux the keyboard has to be handled twice over, and the caller picks
/// which half is live by menu-bar visibility — never both, or every shortcut
/// would fire twice the moment the bar came back.
///
/// Pure, and takes the modifier state as a parameter, so the whole table is
/// unit-testable without a window.
#[cfg(target_os = "linux")]
fn linux_shortcut_for(key: &Key<'_>, modifiers: ModifiersState) -> Option<Shortcut> {
    // Exact comparisons, not `contains`: Ctrl+Shift+O is not Ctrl+O, and a
    // shortcut that fires on any superset would steal keys from the page.
    let ctrl = modifiers == ModifiersState::CONTROL;
    let ctrl_shift = modifiers == ModifiersState::CONTROL | ModifiersState::SHIFT;
    let ctrl_alt = modifiers == ModifiersState::CONTROL | ModifiersState::ALT;
    let alt = modifiers == ModifiersState::ALT;
    let shift = modifiers == ModifiersState::SHIFT;
    let bare = modifiers.is_empty();

    match key {
        // `logical_key` is the keyval, which Ctrl does not alter, so this is
        // still `Character("o")` with Ctrl held. Lowercased anyway: Caps Lock
        // reaches the keyval, and Ctrl+O should not depend on it.
        Key::Character(c) if ctrl => match c.to_ascii_lowercase().as_str() {
            "o" => Some(Shortcut::Open),
            "r" => Some(Shortcut::Reload),
            "f" => Some(Shortcut::FindOpen),
            // Close Window and Quit are the same thing in a one-window app, and
            // both are `PredefinedMenuItem`s, so both are lost with the bar.
            "w" | "q" => Some(Shortcut::Quit),
            _ => None,
        },
        // Shift is part of the chord *and* of the keyval, so this arrives as
        // `Character("P")`; the lowercasing below is what makes the two spellings
        // one case. Plain Ctrl+P is left to the page, where it means "previous".
        Key::Character(c) if ctrl_shift && c.eq_ignore_ascii_case("p") => Some(Shortcut::Print),
        // Ctrl+Alt+P: the keyval is still `p` (Alt does not change it on the
        // layouts this targets); case-folded like the rest.
        Key::Character(c) if ctrl_alt && c.eq_ignore_ascii_case("p") => Some(Shortcut::SaveAsPdf),
        Key::F3 if bare => Some(Shortcut::FindNext),
        Key::F3 if shift => Some(Shortcut::FindPrev),
        Key::ArrowLeft if alt => Some(Shortcut::Back),
        Key::ArrowRight if alt => Some(Shortcut::Forward),
        _ => None,
    }
}

/// Stop GTK from claiming F10 for menu-bar traversal.
///
/// `gtk-menu-bar-accel` defaults to `F10`, and a `GtkMenuBar` that is *visible*
/// consumes that key to move focus into itself. That leaves the toggle working
/// in one direction only — F10 reveals the bar, and the next F10 opens the File
/// menu instead of putting it away. Clearing the setting hands the key back, so
/// the same press means the same thing in both states.
///
/// What is given up is GTK's keyboard route *into* a visible menu bar. The bar
/// is still reachable by pointer, every item still has its own accelerator, and
/// on this application the setting is otherwise unused, so the trade is one
/// consistent toggle against a traversal shortcut nothing else here depends on.
///
/// The property is deprecated in GTK 3.10 and unwrapped by gtk-rs, hence the
/// string form; `find_property` first because `set_property` panics on a name
/// the object does not have, and a future GTK that finally drops it should
/// change nothing here.
#[cfg(target_os = "linux")]
fn release_gtk_menu_bar_accel() {
    use gtk::prelude::*;

    let Some(settings) = gtk::Settings::default() else {
        return;
    };
    if settings.find_property("gtk-menu-bar-accel").is_some() {
        settings.set_property("gtk-menu-bar-accel", None::<String>);
    }
}

#[cfg(target_os = "linux")]
fn set_gtk_menu_bar_visible(menu_bar: &Menu, window: &tao::window::Window, visible: bool) {
    use gtk::prelude::WidgetExt;
    use tao::platform::unix::WindowExtUnix;

    let gtk_window = window.gtk_window();

    // `gtk_menubar_for_gtk_window` consumes the `Menu`; `Menu` is a handle
    // around a shared inner, so the clone is a refcount bump, not a rebuild.
    if let Some(bar) = menu_bar.clone().gtk_menubar_for_gtk_window(gtk_window) {
        bar.set_no_show_all(!visible);
    }

    let result = if visible {
        menu_bar.show_for_gtk_window(gtk_window)
    } else {
        menu_bar.hide_for_gtk_window(gtk_window)
    };
    if let Err(e) = result {
        tracing::warn!("Failed to set menu bar visibility: {e}");
    }
}

/// Launch the browser window.
///
/// `launch` decides what the window shows first — see [`InitialLaunch`] for
/// the macOS-only ambiguity that requires deferring the decision into the
/// event loop itself.
pub fn launch_browser(launch: InitialLaunch) -> Result<(), BrowserError> {
    // The only place in the codebase that arms `open_external`. Until this runs,
    // handing a URL to the operating system fails closed with
    // `ExternalOpenError::GuiOnly`, so a server-mode process — which links this
    // same code, since the `gui` feature is on by default — cannot be talked
    // into starting an application on its host no matter who calls the launcher.
    //
    // Set here rather than next to the handlers so it is unambiguously before
    // the WebView exists: every request to launch something originates in that
    // WebView, so nothing can ask before the latch is set.
    mark_gui_active();

    // Create event loop with user events for menu handling
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // Set up menu event handler
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = proxy.send_event(UserEvent::MenuEvent(event));
    })));

    // Build the menu bar
    let MenuHandles {
        menu_bar,
        open_item,
        reload_item,
        print_item,
        save_pdf_item,
        history_items,
        find_items,
        copy_page_items,
        window_menu: _window_menu,
        #[cfg(feature = "update-check")]
            update: (update_env, update_menu),
    } = build_menu_bar();

    // Initialize menu for macOS (global app menu)
    #[cfg(target_os = "macos")]
    menu_bar.init_for_nsapp();

    // Resolved before the window exists so both the initial state and the F10
    // handler read one decision. For a `Known` launch this is the merged
    // config, so an `MBR_GUI_MENU_BAR` env var and `.mbr/config.toml` are
    // already folded in. A `Deferred` launch has no config yet — nothing has
    // been read from disk, because no path is known yet either — so it falls
    // back to the compiled-in default, the same bootstrapping value
    // `main::needs_folder_picker`'s own picker already uses for its file
    // filter. That value never changes once the real config is known, which
    // matches `Open…`: a repoint already leaves this setting where the
    // *original* launch left it.
    //
    // The rest of the initial state — server handle, URL, and the runtime
    // used to start a server for it — comes from the same match. A
    // `Deferred` launch has no server yet, so it starts with a placeholder
    // page and an already-finished no-op task in `server_handle`'s place;
    // `UserEvent::ServerReady`'s unconditional `server_handle.abort()` is a
    // harmless no-op against a task that has already completed, so nothing
    // downstream needs to know the difference.
    let (
        menu_bar_setting,
        initial_url,
        initial_server_handle,
        initial_server,
        tokio_runtime,
        mut awaiting_open_decision,
    ) = match launch {
        InitialLaunch::Known(ctx) => (
            ctx.config.gui_menu_bar,
            ctx.url,
            ctx.server_handle,
            Some(ctx.server),
            ctx.tokio_runtime,
            false,
        ),
        #[cfg(target_os = "macos")]
        InitialLaunch::Deferred { tokio_runtime } => {
            let placeholder_handle = tokio_runtime.spawn(async {});
            (
                Config::default().gui_menu_bar,
                "about:blank".to_string(),
                placeholder_handle,
                None,
                tokio_runtime,
                true,
            )
        }
    };
    let mut menu_bar_visible = menu_bar_starts_visible(menu_bar_setting, MENU_BAR_AUTO_VISIBLE);

    let icon = load_icon()?;
    let window = WindowBuilder::new()
        .with_title("mbr")
        .with_window_icon(Some(icon))
        .build(&event_loop)
        .map_err(BrowserError::WindowCreationFailed)?;

    // Only the Linux path consults these: macOS hangs the menu off the
    // application, not the window, and Windows has no equivalent of
    // `hide_for_hwnd` wired up here.
    #[cfg(not(target_os = "linux"))]
    let _ = (menu_bar_setting, &mut menu_bar_visible);

    // Initialize menu for Windows (per-window menu bar)
    #[cfg(target_os = "windows")]
    unsafe {
        use tao::platform::windows::WindowExtWindows;
        if let Err(e) = menu_bar.init_for_hwnd(window.hwnd()) {
            tracing::warn!("Failed to attach menu bar to window: {e}");
        }
    }

    // Initialize menu for Linux (GTK-based).
    //
    // The bar is packed into `default_vbox()` — the `GtkBox` tao puts inside the
    // window — and so is the WebView further down. That is not a preference:
    // a `GtkApplicationWindow` is a `GtkBin` and holds exactly one child, which
    // is already that box. Adding either widget to the window itself makes GTK
    // refuse the second one with
    //
    //   Gtk-WARNING: Attempting to add a widget with type WebKitWebView to a
    //   GtkApplicationWindow, but as a GtkBin subclass [it] can only contain one
    //   widget at a time; it already contains a widget of type GtkBox
    //
    // and the window then shows the menu bar with no page under it. `muda`
    // `reorder_child`s the bar to position 0, so the box orders itself.
    #[cfg(target_os = "linux")]
    {
        use tao::platform::unix::WindowExtUnix;
        if let Err(e) = menu_bar.init_for_gtk_window(window.gtk_window(), window.default_vbox()) {
            tracing::warn!("Failed to attach menu bar to window: {e}");
        }
        // `init_for_gtk_window` always `show()`s the bar, so a hidden start is a
        // hide immediately after. `set_no_show_all` is the part that makes it
        // stick: GTK's `show_all()` walks the whole widget tree, and anything
        // that calls it on the window later — tao, or a theme change — would
        // otherwise bring the bar back.
        release_gtk_menu_bar_accel();
        set_gtk_menu_bar_visible(&menu_bar, &window, menu_bar_visible);
    }

    // Shared because the policy has to follow the server: `Open…` restarts
    // it, usually on a different port, and a stale origin would send every
    // internal link to the system browser.
    let site_origin = Arc::new(RwLock::new(SiteOrigin::new(&initial_url)));
    let new_window_origin = Arc::clone(&site_origin);
    let ipc_origin = Arc::clone(&site_origin);
    let ipc_proxy = event_loop.create_proxy();
    let load_proxy = event_loop.create_proxy();
    // The page's `document.title`, for Save as PDF…'s suggested file name.
    // Only touched on this thread: wry calls the handler on the UI thread.
    let page_title = Rc::new(RefCell::new(String::new()));
    let title_sink = Rc::clone(&page_title);

    // Kept until the webview is built. On Windows it names the per-user
    // WebView2 data folder (see `webview_data`).
    let mut webview_storage = WebViewStorage::new();
    let webview_data_dir = webview_storage.data_dir();
    let builder = webview_storage
        .builder()
        .with_devtools(true)
        .with_url(&initial_url)
        // Without a handler wry allows every navigation, so an application
        // scheme silently did nothing: WKWebView, unlike UIKit, does not fall
        // back to NSWorkspace for a scheme it cannot render.
        //
        // `decide_without_frame_info` is the weaker of the two policies in
        // `external_open`, and its doc comment explains why at length. The short
        // version: wry hands this closure a URL and nothing else, and WebKit
        // calls it for `<iframe>` loads as well as document navigations, so it
        // deliberately lets *all* http(s) through — cancelling cross-origin
        // http(s) here would blank YouTube embeds. Clicked cross-origin links
        // are caught by the IPC handler below instead.
        .with_navigation_handler(|url| {
            apply_decision(
                decide_without_frame_info(&url),
                &url,
                open_with_system_handler,
            )
        })
        // The full origin-aware policy *is* safe here: this handler is only
        // consulted for window.open()/target="_blank", never for a frame.
        // Same-origin popups keep their linked webview so the Reveal.js
        // speaker-notes view stays in sync with its opener, while an external
        // one would otherwise open a second mbr-chrome window around somebody
        // else's site.
        //
        // The origin is copied out rather than read through a held guard: the
        // hand-off calls into AppKit/GTK, and nothing that can spin a run loop
        // should run while a lock this event loop also writes is held. One small
        // allocation per popup, which is a user action.
        .with_new_window_req_handler(move |url, _features| {
            let origin = new_window_origin.read().clone();
            if apply_decision(origin.decide(&url), &url, open_with_system_handler) {
                NewWindowResponse::Allow
            } else {
                NewWindowResponse::Deny
            }
        })
        // The other half of the external-link fix. `mbr-link-enhancement.ts`
        // runs only in GUI mode and only in the main frame, so it can tell a
        // clicked link from an embed — which the navigation handler cannot. It
        // cancels the click and posts the resolved URL here.
        //
        // The payload is page-controlled: anything that can run script in the
        // webview can post to this channel, including raw HTML in somebody
        // else's markdown. `parse_ipc_open_request` therefore re-runs the full
        // policy instead of trusting it.
        .with_ipc_handler(move |request| {
            let origin = ipc_origin.read().clone();
            let sender = request.uri().to_string();
            if let Some(url) = parse_ipc_open_request(&origin, request.body()) {
                open_with_system_handler(url);
            } else if let Some(outside) = parse_ipc_open_outside_request(
                gui_active(),
                request.body(),
                crate::config::home_dir().as_deref(),
            ) {
                // Only positions a native panel; see `spawn_outside_open_picker`.
                spawn_outside_open_picker(ipc_proxy.clone(), outside);
            } else if let Some(path) = parse_ipc_reveal_request(gui_active(), request.body()) {
                let _ = ipc_proxy.send_event(UserEvent::Reveal(path));
            } else if let Some(path) = parse_request(gui_active(), &origin, &sender, request.body())
            {
                // Only asks: nothing runs until the reader allows it in a
                // system dialog (see `report_update`).
                let _ = ipc_proxy.send_event(UserEvent::UpdateReport { path, sender });
            } else if let Some(state) = parse_editor_state(request.body()) {
                // Page-controlled, but all it can do is grey out one menu item.
                let _ = ipc_proxy.send_event(UserEvent::EditorState(state));
            } else {
                tracing::debug!("Ignoring unrecognized IPC message from the page");
            }
        })
        // Save as PDF… is re-enabled on every new page (no editor is open on
        // one yet) and disabled by `mbr:editor-state:open`.
        .with_on_page_load_handler(move |event, url| match event {
            wry::PageLoadEvent::Started => {
                let _ = load_proxy.send_event(UserEvent::PageLoading);
            }
            wry::PageLoadEvent::Finished => {
                let _ = load_proxy.send_event(UserEvent::PageLoaded(url));
            }
        })
        .with_document_title_changed_handler(move |title| {
            *title_sink.borrow_mut() = title;
        });

    #[cfg(not(target_os = "linux"))]
    let webview = builder
        .build(&window)
        .map_err(|source| BrowserError::WebViewCreationFailed {
            data_dir: webview_data_dir,
            source,
        })?;
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        // Into the vbox, next to the menu bar — see the comment on
        // `init_for_gtk_window` above for why the window itself will not take it.
        // `build_gtk` recognises a `gtk::Box` and packs with
        // `pack_start(webview, true, true, 0)`, so the page expands and the menu
        // bar (packed `false, false`) keeps its natural height.
        //
        // `default_vbox()` is `None` only when the window was built with
        // `with_default_vbox(false)`, which this code never does; falling back to
        // the window keeps the match exhaustive without a panic.
        match window.default_vbox() {
            Some(vbox) => builder.build_gtk(vbox),
            None => builder.build_gtk(window.gtk_window()),
        }
        .map_err(|source| BrowserError::WebViewCreationFailed {
            data_dir: webview_data_dir,
            source,
        })?
    };

    // Store menu item IDs for event matching
    let shortcut_ids = ShortcutIds {
        open: open_item.id().clone(),
        reload: reload_item.id().clone(),
        print: print_item.id().clone(),
        save_pdf: save_pdf_item.id().clone(),
        back: history_items.back.id().clone(),
        forward: history_items.forward.id().clone(),
        find: find_items.open.id().clone(),
        find_next: find_items.next.id().clone(),
        find_prev: find_items.prev.id().clone(),
        copy_page_rich: copy_page_items.rich.id().clone(),
        copy_page_markdown: copy_page_items.markdown.id().clone(),
    };

    // Track modifier state for Alt+arrow handling
    let mut modifiers = ModifiersState::empty();

    // Mutable state for server management
    let mut server_handle = initial_server_handle;
    // The server `server_handle` runs, for Cmd/Ctrl+R's configuration reload.
    // `None` only before a deferred launch has opened anything.
    let mut live_server: Option<Arc<LiveServer>> = initial_server;
    let mut current_url = initial_url;

    // Create proxy for the open picker
    let event_proxy = event_loop.create_proxy();

    // Save as PDF… state. One export at a time: `pdf_busy` covers the save
    // dialog as well as the export itself.
    let mut editor_open = false;
    let mut pdf_busy = false;
    let mut pdf_session: Option<ExportSession> = None;
    let mut last_pdf_dir: Option<PathBuf> = None;
    let export_proxy = parking_lot::Mutex::new(event_loop.create_proxy());
    let export_sink: ExportSink = Arc::new(move |event| {
        let _ = export_proxy.lock().send_event(UserEvent::Export(event));
    });

    // "Update charts and tables" on a report: one press at a time, its dialog
    // and the tool on a thread of its own.
    let mut report_updater = {
        let press_proxy = parking_lot::Mutex::new(event_loop.create_proxy());
        ReportUpdater::new(
            Arc::new(move |event| {
                let _ = press_proxy.lock().send_event(UserEvent::ReportPress(event));
            }),
            tokio_runtime.clone(),
        )
    };

    // The update check: dialogs and requests on threads of their own, news
    // back through the event loop.
    #[cfg(feature = "update-check")]
    let mut update_ui = {
        let update_proxy = parking_lot::Mutex::new(event_loop.create_proxy());
        let sink: crate::update_check::gui::UpdateSink = Arc::new(move |event| {
            let _ = update_proxy.lock().send_event(UserEvent::Update(event));
        });
        crate::update_check::gui::UpdateUi::new(
            update_env,
            update_menu,
            sink,
            tokio_runtime.clone(),
        )
    };

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(UserEvent::MenuEvent(menu_event)) => {
                #[cfg(feature = "update-check")]
                if update_ui.menu_event(&menu_event.id) {
                    return;
                }
                // `PredefinedMenuItem` events (quit, close, clipboard, about)
                // are activated by the platform and never arrive here.
                if let Some(shortcut) = shortcut_for_menu_id(&menu_event.id, &shortcut_ids) {
                    perform_shortcut(shortcut, &webview, &event_proxy, control_flow);
                }
            }
            Event::UserEvent(UserEvent::PageLoaded(url)) => {
                #[cfg(feature = "update-check")]
                update_ui.page_loaded(&url);
                perform_report_actions(&webview, report_updater.page_loaded(&url));
            }
            #[cfg(feature = "update-check")]
            Event::UserEvent(UserEvent::Update(update_event)) => update_ui.handle(update_event),
            Event::UserEvent(UserEvent::PathSelected(new_path)) => {
                tracing::info!("Opening: {}", new_path.display());

                // Hand the work to the runtime and return to the event loop
                // immediately; the result arrives as `ServerReady`/`ServerFailed`.
                // Waiting here is what used to abort the process — see
                // `start_server_for`.
                //
                // The current server is deliberately left running. It is aborted
                // only once a replacement is listening, so a path that fails to
                // open leaves the window exactly as it was — which is what the
                // error message below has always claimed.
                let proxy = event_proxy.clone();
                tokio_runtime.spawn(async move {
                    let event = match start_server_for(new_path.clone()).await {
                        Ok(StartedServer {
                            handle,
                            server,
                            url,
                        }) => UserEvent::ServerReady {
                            handle,
                            server,
                            url,
                        },
                        Err(e) => {
                            tracing::error!("Failed to open {}: {e}", new_path.display());
                            UserEvent::ServerFailed { path: new_path }
                        }
                    };
                    // Fails only once the event loop is gone, which means the
                    // window is closing and nothing wants this result.
                    let _ = proxy.send_event(event);
                });
            }
            Event::UserEvent(UserEvent::ServerReady {
                handle,
                server,
                url,
            }) => {
                server_handle.abort();
                server_handle = handle;
                live_server = Some(server);
                current_url = url;
                // The new server rarely lands on the old port, and the
                // navigation handler compares against this.
                *site_origin.write() = SiteOrigin::new(&current_url);
                tracing::info!("Server restarted at {}", current_url);
                let _ = webview.load_url(&current_url);
            }
            Event::UserEvent(UserEvent::Reload) => match &live_server {
                // Re-read `.mbr/config.toml` (and templates) on the runtime,
                // never on the event loop; an unchanged configuration makes
                // this a few milliseconds, so the page reload still feels
                // instant. The page follows whatever the outcome: a refused
                // configuration shows on the page's error panel.
                Some(server) => {
                    let server = Arc::clone(server);
                    let proxy = event_proxy.clone();
                    tokio_runtime.spawn(async move {
                        let outcome = server.reload().await;
                        tracing::debug!("Configuration reload: {outcome:?}");
                        let reloaded = Arc::clone(&server);
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::report_update::window::look_again(&reloaded);
                        })
                        .await;
                        let _ = proxy.send_event(UserEvent::ReloadPage);
                    });
                }
                None => reload_page(&webview, &current_url),
            },
            Event::UserEvent(UserEvent::ReloadPage) => reload_page(&webview, &current_url),
            Event::UserEvent(UserEvent::Reveal(path)) => reveal_note(live_server.as_deref(), &path),
            Event::UserEvent(UserEvent::UpdateReport { path, sender }) => {
                if let Some(server) = &live_server
                    && site_origin.read().is_own_page(&sender)
                {
                    let url = webview.url().unwrap_or_default();
                    perform_report_actions(&webview, report_updater.press(server, path, &url));
                }
            }
            Event::UserEvent(UserEvent::ReportPress(press)) => {
                let url = webview.url().unwrap_or_default();
                let actions =
                    report_updater.handle(press, live_server.as_ref(), &url, editor_open);
                perform_report_actions(&webview, actions);
            }
            Event::UserEvent(UserEvent::PageLoading) => {
                editor_open = false;
                save_pdf_item.set_enabled(pdf_export::BACKEND_AVAILABLE);
            }
            Event::UserEvent(UserEvent::EditorState(state)) => {
                editor_open = state == EditorState::Open;
                save_pdf_item.set_enabled(pdf_export::BACKEND_AVAILABLE && !editor_open);
            }
            Event::UserEvent(UserEvent::SavePdf) => {
                // The keyboard route (Linux, menu bar hidden) reaches here
                // whatever the item's state, so the item's rules are checked
                // again: unsaved editor content would not be in the export,
                // which loads the page from the server.
                if !pdf_export::BACKEND_AVAILABLE || editor_open {
                    tracing::debug!("Save as PDF is unavailable right now");
                } else if pdf_busy {
                    let _ = webview.evaluate_script(&toast_script(
                        "A PDF is already being saved",
                        PDF_TOAST_MS,
                    ));
                } else {
                    pdf_busy = true;
                    let url = pdf_export_url(
                        &webview
                            .url()
                            .ok()
                            .filter(|url| url.starts_with("http"))
                            .unwrap_or_else(|| current_url.clone()),
                    );
                    let file_name = default_pdf_file_name(&page_title.borrow(), &url);
                    spawn_pdf_save_dialog(
                        event_proxy.clone(),
                        live_server.clone(),
                        tokio_runtime.clone(),
                        url,
                        file_name,
                        pdf_dialog_directory(last_pdf_dir.as_deref()),
                    );
                }
            }
            Event::UserEvent(UserEvent::SavePdfTo { path, url, pdf }) => {
                let Some(path) = path else {
                    pdf_busy = false;
                    return;
                };
                let path = with_pdf_extension(path);
                last_pdf_dir = path.parent().map(Path::to_path_buf);
                let options = PdfOptions::resolve(
                    &pdf,
                    &PdfFlags::default(),
                    pdf_export::default_paper,
                );
                let started = PendingOutput::prepare(OutputTarget::File(path.clone())).and_then(
                    |output| {
                        ExportSession::start(target, &url, options, output, Arc::clone(&export_sink))
                    },
                );
                match started {
                    Ok(session) => {
                        tracing::info!("Saving {url} as {}", path.display());
                        let _ = webview.evaluate_script(&toast_script("Saving PDF…", 60_000));
                        pdf_session = Some(session);
                    }
                    Err(e) => {
                        pdf_busy = false;
                        show_error_dialog("Could Not Save PDF", e.to_string());
                    }
                }
            }
            Event::UserEvent(UserEvent::Export(export_event)) => {
                let finished = pdf_session
                    .as_mut()
                    .and_then(|session| session.handle(export_event, &mut std::io::sink()));
                if let Some(result) = finished {
                    // Closes the hidden export window.
                    pdf_session = None;
                    pdf_busy = false;
                    match result {
                        Ok(exported) => {
                            for warning in &exported.warnings {
                                tracing::warn!("PDF export: {warning}");
                            }
                            let name = match &exported.target {
                                OutputTarget::File(path) => path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                OutputTarget::Stdout => String::new(),
                            };
                            let message = match exported.warnings.len() {
                                0 => format!("Saved {name}"),
                                1 => format!("Saved {name} (1 warning: {})", exported.warnings[0]),
                                n => format!("Saved {name} ({n} warnings; see the log)"),
                            };
                            let _ = webview.evaluate_script(&toast_script(&message, PDF_TOAST_MS));
                        }
                        Err(e) => {
                            let _ = webview.evaluate_script(
                                "document.querySelectorAll('.mbr-toast').forEach(e=>e.remove())",
                            );
                            show_error_dialog("Could Not Save PDF", e.to_string());
                        }
                    }
                }
            }
            Event::UserEvent(UserEvent::ServerFailed { path }) => {
                show_error_dialog(
                    "Failed to Open",
                    format!(
                        "Could not open: {}\n\nThe current folder will remain active.",
                        path.display()
                    ),
                );
            }
            // macOS only in practice: tao's Windows and Linux backends never
            // construct `Event::Opened`, so `awaiting_open_decision` is always
            // `false` there (only `InitialLaunch::Known` exists off macOS) and
            // the `awaiting_open_decision` branch below never runs. See
            // `InitialLaunch::Deferred` for the launch-ordering guarantee the
            // *first* `Event::Opened` relies on: if one is coming at all for
            // this launch, it is delivered before this event loop ever sees
            // `Event::NewEvents(StartCause::Init)` below — never after, so
            // there is no race to lose.
            //
            // This arm is not one-shot, and that is deliberate, not an
            // oversight: measured on this system, `open -a MBR.app <file>`
            // against an *already-running* mbr — even with
            // `LSMultipleInstancesProhibited` explicitly `false` — does not
            // always launch a second process. It sometimes redelivers the
            // request to the running one as a second `Event::Opened`
            // (`open`'s own `-n` flag, "open a new instance even if one is
            // already running", only makes sense because its absence is a
            // real, observed code path). A second `Event::Opened` therefore
            // has to do something other than silently vanish, so past the
            // initial decision this behaves exactly like `Open…`/Cmd+O: hand
            // the path to the same `PathSelected` pipeline and repoint this
            // window, rather than dropping a click the user can see happen.
            Event::Opened { urls } => match crate::macos_open::first_local_path(&urls) {
                Some(path) => {
                    awaiting_open_decision = false;
                    tracing::info!("Finder asked to open: {}", path.display());
                    let _ = event_proxy.send_event(UserEvent::PathSelected(path));
                }
                // No usable local file: fall back to the picker only if this
                // was the launch decision. A later `Opened` with nothing
                // openable (a bare `mbr://` deep link, say) has no window
                // state to change, so it is ignored rather than reopening the
                // picker out of nowhere on an already-running window.
                None if awaiting_open_decision => {
                    awaiting_open_decision = false;
                    tracing::warn!(
                        "Received Event::Opened with no local file among {urls:?}; showing the picker instead"
                    );
                    spawn_open_picker(event_proxy.clone());
                }
                None => {
                    tracing::debug!("Ignoring Event::Opened with no local file: {urls:?}");
                }
            },
            // Fires exactly once, right after `applicationDidFinishLaunching`
            // — the deterministic "no `Opened` is coming" signal a `Deferred`
            // launch waits for before showing the picker. Reaching here with
            // `awaiting_open_decision` still `true` means Finder did not ask
            // for a file, so this is the ordinary "open the picker" launch
            // path, just resolved one tick later than every other launch mode.
            Event::NewEvents(StartCause::Init) => {
                if awaiting_open_decision {
                    awaiting_open_decision = false;
                    tracing::debug!(
                        "No Event::Opened arrived by the end of launch; showing the open picker"
                    );
                    spawn_open_picker(event_proxy.clone());
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                tracing::debug!("The close button was pressed; stopping");
                *control_flow = ControlFlow::Exit
            }
            Event::WindowEvent {
                event: WindowEvent::ModifiersChanged(new_modifiers),
                ..
            } => {
                modifiers = new_modifiers;
            }
            // F10 reveals or dismisses the Linux menu bar. F10 is the GTK
            // convention for exactly this (Firefox, Nautilus, and every app that
            // ships `gtk-menu-bar-accel` unchanged), so it needs no teaching.
            //
            // Placed before the Alt+arrow arm because match arms are tried in
            // order and that arm's guard would otherwise be the only keyboard
            // branch consulted. Bare F10 only: a modified F10 belongs to the page.
            //
            // Acts on **release**, not press. WebKitGTK hands a key press to the
            // web process and, when the page leaves it unhandled, re-dispatches
            // the same press to the toplevel so window accelerators still work —
            // so a `Pressed` arm here fires *twice* for exactly the keys nothing
            // in the page claims, and a toggle would land back where it started.
            // Measured on this stack: a page-ignored key arrives as two
            // `Pressed` and one `Released`; a page-handled one as one of each.
            // The release is the event that arrives exactly once either way.
            //
            // Matched on `logical_key`, not `physical_key`. What we want is the
            // key's *meaning*, which is what a user reads off their keycap and
            // what survives a remapped layout; `physical_key` is tao's mapping of
            // the raw hardware keycode, and any input source that synthesises
            // events on a keymap of its own (a virtual keyboard, a remote-desktop
            // agent, `wtype`) fills it with whatever slot it happened to use —
            // observed reporting `Escape` for both F10 and `f`, while
            // `logical_key` stayed correct for both.
            #[cfg(target_os = "linux")]
            Event::WindowEvent {
                event:
                    WindowEvent::KeyboardInput {
                        event: key_event, ..
                    },
                ..
            } if key_event.state == ElementState::Released
                && key_event.logical_key == Key::F10
                && modifiers.is_empty()
                && menu_bar_toggle_allowed(menu_bar_setting) =>
            {
                menu_bar_visible = !menu_bar_visible;
                tracing::debug!("Menu bar toggled to visible={menu_bar_visible} via F10");
                set_gtk_menu_bar_visible(&menu_bar, &window, menu_bar_visible);
            }
            // Everything else the menu bar offers, while the menu bar is not
            // there to offer it.
            //
            // Gated on `!menu_bar_visible` because both routes are live on
            // Linux: with the bar on screen GTK's accelerator group activates
            // the menu item, and handling the key here as well would perform
            // every action twice. See `linux_shortcut_for` for why the bar's
            // visibility decides this at all.
            #[cfg(target_os = "linux")]
            Event::WindowEvent {
                event:
                    WindowEvent::KeyboardInput {
                        event: key_event, ..
                    },
                ..
            } if key_event.state == ElementState::Released
                && !menu_bar_visible
                && linux_shortcut_for(&key_event.logical_key, modifiers).is_some() =>
            {
                // The guard proved this is `Some`; the table is consulted twice
                // rather than restructured because a match guard cannot bind.
                if let Some(shortcut) = linux_shortcut_for(&key_event.logical_key, modifiers) {
                    perform_shortcut(shortcut, &webview, &event_proxy, control_flow);
                }
            }
            // History navigation off Linux, where the menu bar is always present
            // and only the Alt+arrow pair has no accelerator of its own.
            #[cfg(not(target_os = "linux"))]
            Event::WindowEvent {
                event:
                    WindowEvent::KeyboardInput {
                        event: key_event, ..
                    },
                ..
            } if key_event.state == ElementState::Released && modifiers.alt_key() => {
                match key_event.physical_key {
                    KeyCode::ArrowLeft => {
                        perform_shortcut(
                            Shortcut::Back,
                            &webview,
                            &event_proxy,
                            control_flow,
                        );
                    }
                    KeyCode::ArrowRight => {
                        perform_shortcut(
                            Shortcut::Forward,
                            &webview,
                            &event_proxy,
                            control_flow,
                        );
                    }
                    _ => {}
                }
            }
            _ => (),
        }
    });
}

fn load_icon() -> Result<Icon, BrowserError> {
    let (icon_rgba, icon_width, icon_height) = {
        let image_bytes = include_bytes!("../mbr-icon.png");
        let image = image::load_from_memory(image_bytes)
            .map_err(|e| BrowserError::IconLoadFailed(e.to_string()))?
            .into_rgba8();
        let (width, height) = image.dimensions();
        let rgba = image.into_raw();
        (rgba, width, height)
    };
    Icon::from_rgba(icon_rgba, icon_width, icon_height).map_err(BrowserError::IconCreationFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The menu names `window.mbrCopyPage` in a string; `copy-content.ts`
    /// defines it. `copy-content.test.ts` pins the other half.
    #[test]
    fn copy_page_scripts_call_the_page_global_with_their_format() {
        for (script, format) in [
            (COPY_PAGE_RICH_SCRIPT, "'rich'"),
            (COPY_PAGE_MARKDOWN_SCRIPT, "'markdown'"),
        ] {
            assert!(script.contains(&format!("window.{COPY_PAGE_GLOBAL};")));
            assert!(script.contains(&format!("f({format})")));
        }
    }

    #[test]
    fn pdf_file_name_comes_from_the_title_made_safe() {
        let url = "http://127.0.0.1:5200/docs/markdown/diagrams/";
        assert_eq!(
            default_pdf_file_name("MBR Docs | Mermaid Diagrams", url),
            "MBR Docs Mermaid Diagrams.pdf"
        );
        assert_eq!(
            default_pdf_file_name("a/b\\c:d*e?f\"g<h>i\n\tj", url),
            "a b c d e f g h i j.pdf"
        );
        assert_eq!(default_pdf_file_name("..hidden..", url), "hidden.pdf");
        let long = "x".repeat(500);
        assert_eq!(default_pdf_file_name(&long, url).len(), 124);
    }

    #[test]
    fn pdf_file_name_falls_back_to_the_url_then_page() {
        assert_eq!(
            default_pdf_file_name("", "http://127.0.0.1:5200/notes/My%20Note/"),
            "My Note.pdf"
        );
        assert_eq!(
            default_pdf_file_name("  ", "http://127.0.0.1:5200/notes/a%2Fb/"),
            "a b.pdf"
        );
        assert_eq!(
            default_pdf_file_name("", "http://127.0.0.1:5200/"),
            "page.pdf"
        );
        assert_eq!(default_pdf_file_name("", "not a url"), "page.pdf");
    }

    #[test]
    fn the_export_url_drops_the_fragment() {
        assert_eq!(
            pdf_export_url("http://127.0.0.1:5200/a/#mbr-edit"),
            "http://127.0.0.1:5200/a/"
        );
        assert_eq!(
            pdf_export_url("http://127.0.0.1:5200/a/?q=1#x"),
            "http://127.0.0.1:5200/a/?q=1"
        );
        assert_eq!(
            pdf_export_url("http://127.0.0.1:5200/a/"),
            "http://127.0.0.1:5200/a/"
        );
    }

    #[test]
    fn a_save_path_without_pdf_gains_it() {
        assert_eq!(
            with_pdf_extension(PathBuf::from("/x/note")),
            PathBuf::from("/x/note.pdf")
        );
        assert_eq!(
            with_pdf_extension(PathBuf::from("/x/note.PDF")),
            PathBuf::from("/x/note.PDF")
        );
        assert_eq!(
            with_pdf_extension(PathBuf::from("/x/v1.2")),
            PathBuf::from("/x/v1.2.pdf")
        );
    }

    /// The message is a JSON string literal inside the script: quotes and
    /// script-looking text stay text.
    #[test]
    fn toast_script_embeds_the_message_as_a_string_literal() {
        let script = toast_script("Saved \"a\".pdf');alert(1);//", 3000);
        assert!(
            script.contains(r#"t.textContent="Saved \"a\".pdf');alert(1);//";"#),
            "{script}"
        );
        assert!(script.contains("className='mbr-toast'"));
        assert!(script.contains("setTimeout(()=>t.remove(),3000)"));
    }

    // `auto` is passed in rather than read from `MENU_BAR_AUTO_VISIBLE`, so both
    // platform conventions are covered no matter which host runs the suite.
    #[test]
    fn auto_follows_the_platform_convention() {
        assert!(!menu_bar_starts_visible(MenuBarVisibility::Auto, false));
        assert!(menu_bar_starts_visible(MenuBarVisibility::Auto, true));
    }

    #[test]
    fn always_and_never_ignore_the_platform() {
        for auto in [false, true] {
            assert!(menu_bar_starts_visible(MenuBarVisibility::Always, auto));
            assert!(!menu_bar_starts_visible(MenuBarVisibility::Never, auto));
        }
    }

    #[test]
    fn linux_is_the_only_platform_that_hides_by_default() {
        assert_eq!(MENU_BAR_AUTO_VISIBLE, !cfg!(target_os = "linux"));
    }

    // `never` is a decision, not a starting position: F10 must not undo it.
    // Linux-gated with the function it exercises.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_never_refuses_the_f10_toggle() {
        assert!(menu_bar_toggle_allowed(MenuBarVisibility::Auto));
        assert!(menu_bar_toggle_allowed(MenuBarVisibility::Always));
        assert!(!menu_bar_toggle_allowed(MenuBarVisibility::Never));
    }

    // Regression test for the crash that made `Open…` unusable on every
    // platform: the old synchronous `reinit_server` called `Handle::block_on`
    // from the event-loop callback, which `main` runs inside `#[tokio::main]`'s
    // runtime, and tokio aborts the process for that.
    //
    // `#[tokio::test]` reproduces the condition exactly — this body runs *on* a
    // runtime — so the old code panicked here and the new code cannot.
    #[tokio::test]
    async fn start_server_for_does_not_block_its_own_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("index.md"), "# hi\n").expect("write");

        let super::StartedServer { handle, url, .. } =
            super::start_server_for(dir.path().to_path_buf())
                .await
                .expect("server should come up for a plain markdown folder");

        assert!(
            url.starts_with("http://"),
            "expected an http url, got {url}"
        );
        // A real port, not the placeholder: the URL is built from the port the
        // server reported through the readiness channel.
        let port: u16 = url
            .rsplit(':')
            .next()
            .and_then(|p| p.trim_end_matches('/').parse().ok())
            .unwrap_or_else(|| panic!("no port in {url}"));
        assert!(port > 0);

        handle.abort();
    }

    // A path that cannot be canonicalized must come back as an error the caller
    // can turn into a dialog, not a panic and not a hang on the readiness
    // channel.
    #[tokio::test]
    async fn start_server_for_reports_a_missing_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("no-such-folder");

        assert!(super::start_server_for(missing).await.is_err());
    }

    // The keyboard table only exists on Linux, and only it can reach these
    // actions while the bar is hidden -- so every entry is worth pinning.
    #[cfg(target_os = "linux")]
    mod shortcuts {
        use super::super::*;

        fn look(key: Key<'_>, modifiers: ModifiersState) -> Option<Shortcut> {
            linux_shortcut_for(&key, modifiers)
        }

        const CTRL: ModifiersState = ModifiersState::CONTROL;
        const ALT: ModifiersState = ModifiersState::ALT;
        const SHIFT: ModifiersState = ModifiersState::SHIFT;
        const NONE: ModifiersState = ModifiersState::empty();

        #[test]
        fn every_menu_shortcut_has_a_keyboard_route() {
            assert_eq!(look(Key::Character("o"), CTRL), Some(Shortcut::Open));
            assert_eq!(look(Key::Character("r"), CTRL), Some(Shortcut::Reload));
            assert_eq!(
                look(Key::Character("P"), CTRL | SHIFT),
                Some(Shortcut::Print)
            );
            assert_eq!(look(Key::Character("f"), CTRL), Some(Shortcut::FindOpen));
            assert_eq!(look(Key::F3, NONE), Some(Shortcut::FindNext));
            assert_eq!(look(Key::F3, SHIFT), Some(Shortcut::FindPrev));
            assert_eq!(look(Key::ArrowLeft, ALT), Some(Shortcut::Back));
            assert_eq!(look(Key::ArrowRight, ALT), Some(Shortcut::Forward));
            assert_eq!(
                look(Key::Character("p"), CTRL | ALT),
                Some(Shortcut::SaveAsPdf)
            );
        }

        // Ctrl+Alt+P is Save as PDF, Ctrl+Shift+P stays Print, and neither
        // takes a third modifier.
        #[test]
        fn save_as_pdf_is_ctrl_alt_p_only() {
            assert_eq!(
                look(Key::Character("P"), CTRL | ALT),
                Some(Shortcut::SaveAsPdf)
            );
            assert_eq!(look(Key::Character("p"), CTRL | ALT | SHIFT), None);
            assert_eq!(look(Key::Character("p"), ALT), None);
        }

        // Both are `PredefinedMenuItem`s, so both stop working with the bar.
        #[test]
        fn close_and_quit_both_quit() {
            assert_eq!(look(Key::Character("w"), CTRL), Some(Shortcut::Quit));
            assert_eq!(look(Key::Character("q"), CTRL), Some(Shortcut::Quit));
        }

        // Caps Lock reaches the keyval, and Ctrl+O should not depend on it.
        #[test]
        fn character_matching_ignores_case() {
            assert_eq!(look(Key::Character("O"), CTRL), Some(Shortcut::Open));
        }

        // A superset of the modifiers is a *different* chord, and claiming it
        // would steal a key the page may want.
        // Ctrl+P is "previous item" in mbr's lists; the native menu must not
        // take it. Shift-less Ctrl+P has to reach the page.
        #[test]
        fn plain_ctrl_p_is_left_to_the_page() {
            assert_eq!(look(Key::Character("p"), CTRL), None);
            // And the print chord works whichever case the keyval carries.
            assert_eq!(
                look(Key::Character("p"), CTRL | SHIFT),
                Some(Shortcut::Print)
            );
        }

        #[test]
        fn extra_modifiers_do_not_match() {
            assert_eq!(look(Key::Character("o"), CTRL | SHIFT), None);
            assert_eq!(look(Key::ArrowLeft, ALT | CTRL), None);
            assert_eq!(look(Key::F3, ALT), None);
        }

        #[test]
        fn bare_letters_are_left_to_the_page() {
            // `o` alone is not Open; the document may bind it.
            assert_eq!(look(Key::Character("o"), NONE), None);
            assert_eq!(look(Key::Character("z"), CTRL), None);
            assert_eq!(look(Key::ArrowLeft, NONE), None);
        }

        // F10 is deliberately absent: it toggles the bar and must keep working
        // in *both* states, so it has its own ungated arm.
        #[test]
        fn f10_is_not_in_the_gated_table() {
            assert_eq!(look(Key::F10, NONE), None);
        }
    }

    // A config that pins the bar off should still start hidden after a toggle
    // check, and one that pins it on should start shown regardless of platform.
    #[cfg(target_os = "linux")]
    #[test]
    fn starting_state_and_toggle_permission_agree_for_never() {
        let setting = MenuBarVisibility::Never;
        assert!(!menu_bar_starts_visible(setting, true));
        assert!(!menu_bar_toggle_allowed(setting));
    }
}

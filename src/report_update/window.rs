//! What connects the update to mbr's window: a thread per press, the
//! system dialogs, and the page flag. The event loop (`browser`) forwards
//! events here and carries out the [`Action`]s that come back.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mbr_core::vault::VaultPath;
use mbr_server::live::{LiveServer, ServerCustomizer};
use mbr_server::server::{ReportUpdates, ServerConfig};
use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};

use super::approve::Approvals;
use super::find::{Found, Places};
use super::flow::{Action, MayAsk, Outcome, Page, Presses, Question, Shown, update};
use super::request::resolve_note;
use super::run::{Invocation, TIME_LIMIT, update_note};

/// Whether the dialog can label its own buttons (macOS). Elsewhere it has
/// Yes and No, as `update_check`'s dialogs do, and the text explains them.
const CUSTOM_BUTTONS: bool = cfg!(target_os = "macos");
const ALLOW: &str = "Allow";
const CANCEL: &str = "Cancel";

/// News from a press's thread for the event loop.
pub enum PressEvent {
    /// It is decided what the page shows.
    Outcome {
        server: Arc<LiveServer>,
        folder: PathBuf,
        outcome: Outcome,
        shown: Shown,
    },
    /// Any dialog about it is closed too.
    Finished,
}

/// Delivers a [`PressEvent`] to the event loop.
pub type PressSink = Arc<dyn Fn(PressEvent) + Send + Sync>;

/// The approvals in this user's global configuration file.
fn global_approvals() -> Approvals {
    Approvals::new(mbr_core::global_config::global_config_path())
}

/// Looks for the tool for the repository at `root`.
fn look(root: &Path, approvals: &Approvals) -> (Places, Found) {
    let places = Places::from_env(root, approvals.setting());
    let found = places.find();
    (places, found)
}

/// Looks for the tool and sets the page flag to match.
fn offer(root: &Path, offered: &ReportUpdates) {
    let started = Instant::now();
    let (_, found) = look(root, &global_approvals());
    offered.offer(found.tool().is_some());
    let took = started.elapsed();
    match found {
        Found::Tool(tool) => tracing::info!("Reports use {} ({took:?})", tool.display()),
        Found::Off => tracing::info!("Updating reports is turned off"),
        Found::Missing => tracing::info!("ledgeline-reporter was not found ({took:?})"),
        Found::BadSetting(why) => {
            tracing::warn!(
                "Updating reports is off; the ledgeline-reporter setting is wrong: {why}"
            );
        }
    }
}

/// The customizer for a server behind mbr's own window: its report pages show
/// the button once the tool is found. The search runs on its own thread, so
/// opening a folder never waits for it; it starts before the server does and
/// takes well under a millisecond, so the first page normally has the answer.
pub fn server_customizer(root: &Path) -> ServerCustomizer {
    let offered = ReportUpdates::default();
    let found = offered.clone();
    let root = root.to_path_buf();
    std::thread::spawn(move || offer(&root, &found));
    Arc::new(move |config| ServerConfig {
        report_updates: offered.clone(),
        ..config
    })
}

/// Looks for the tool again, for Cmd/Ctrl+R: a reader who just installed it or
/// changed its path should not have to restart mbr. Touches a few files, so
/// not for the event loop.
pub fn look_again(server: &LiveServer) {
    let current = server.current();
    offer(current.repo().vault().root(), current.report_updates());
}

/// The updates of one window.
pub struct ReportUpdater {
    presses: Presses,
    approvals: Arc<Approvals>,
    sink: PressSink,
    runtime: tokio::runtime::Handle,
}

impl ReportUpdater {
    pub fn new(sink: PressSink, runtime: tokio::runtime::Handle) -> Self {
        Self {
            presses: Presses::default(),
            approvals: Arc::new(global_approvals()),
            sink,
            runtime,
        }
    }

    /// A page on screen at `url` asks to update the note at `path` of the
    /// repository `server` serves ([`super::request::parse_request`]).
    pub fn press(&mut self, server: &Arc<LiveServer>, path: VaultPath, url: &str) -> Vec<Action> {
        // The vault's root is canonical, which is how approvals name a folder.
        let folder = server.current().repo().vault().root().to_path_buf();
        let may_ask = match self.presses.begin(&folder, url, Instant::now()) {
            Ok(may_ask) => may_ask,
            Err(actions) => return actions,
        };
        let press = Press {
            server: Arc::clone(server),
            folder,
            path,
            may_ask,
            approvals: Arc::clone(&self.approvals),
            runtime: self.runtime.clone(),
        };
        let sink = Arc::clone(&self.sink);
        std::thread::spawn(move || {
            // Sent even if the press panics: the slot must not stay taken.
            let _finished = Finished(Arc::clone(&sink));
            press.go(&sink);
        });
        Vec::new()
    }

    /// Handles news from a press's thread.
    pub fn handle(
        &mut self,
        event: PressEvent,
        current: Option<&Arc<LiveServer>>,
        url: &str,
        editor_open: bool,
    ) -> Vec<Action> {
        match event {
            PressEvent::Outcome {
                server,
                folder,
                outcome,
                shown,
            } => {
                let page = Page {
                    url,
                    same_server: current.is_some_and(|current| Arc::ptr_eq(current, &server)),
                    editor_open,
                };
                self.presses
                    .outcome(&folder, &outcome, &shown, page, Instant::now())
            }
            PressEvent::Finished => {
                self.presses.finished();
                Vec::new()
            }
        }
    }

    /// A page finished loading.
    pub fn page_loaded(&mut self, url: &str) -> Option<Action> {
        self.presses.page_loaded(url, Instant::now())
    }
}

/// Reports the end of a press when dropped.
struct Finished(PressSink);

impl Drop for Finished {
    fn drop(&mut self) {
        (self.0)(PressEvent::Finished);
    }
}

/// One press, on a thread of its own.
struct Press {
    server: Arc<LiveServer>,
    folder: PathBuf,
    path: VaultPath,
    may_ask: MayAsk,
    approvals: Arc<Approvals>,
    runtime: tokio::runtime::Handle,
}

impl Press {
    fn go(self, sink: &PressSink) {
        let outcome = self.update(TIME_LIMIT, ask);
        tracing::info!("Updating {}: {outcome:?}", self.path);
        let shown = outcome.shown(cfg!(target_os = "macos"));
        let dialog = shown.dialog.clone();
        sink(PressEvent::Outcome {
            server: self.server,
            folder: self.folder,
            outcome,
            shown,
        });
        // The page first, then the messages; the press lasts until they are
        // dismissed, so failures cannot pile up either.
        if let Some((title, text)) = dialog {
            crate::browser::error_dialog(title, &text);
        }
    }

    fn update(&self, limit: Duration, ask: impl FnOnce(&Question) -> bool) -> Outcome {
        update(
            &self.folder,
            &self.approvals,
            self.may_ask,
            || self.ready(),
            ask,
            |ready| {
                // Held while the tool runs, so an editor save or a ticked
                // checkbox waits for it instead of colliding.
                let _writing = self.server.current().lock_note_blocking(&ready.note);
                update_note(
                    Invocation {
                        tool: &ready.tool,
                        note: &ready.note,
                        path: ready.places.path_for_tool().as_ref(),
                    },
                    limit,
                )
            },
        )
    }

    /// The note and tool as they are now: editing is on (`--no-edit` and a
    /// configuration reload included), the note is one mbr would edit, and the
    /// tool is there.
    fn ready(&self) -> Result<Ready, Outcome> {
        // A plain thread, not a runtime one, so blocking on the runtime is
        // allowed; the lock inside is held for a clone.
        let config = self.runtime.block_on(self.server.config());
        let note = config
            .edit_enabled
            .then(|| {
                let current = self.server.current();
                resolve_note(current.repo(), &config.markdown_extensions, &self.path)
            })
            .flatten()
            .ok_or(Outcome::Refused)?;
        let (places, found) = look(&self.folder, &self.approvals);
        let tool = found.tool().ok_or(Outcome::NoTool)?.to_path_buf();
        Ok(Ready { note, tool, places })
    }
}

struct Ready {
    note: PathBuf,
    tool: PathBuf,
    places: Places,
}

/// Shows the approval dialog and waits for the answer.
fn ask(question: &Question) -> bool {
    // Cancel first: the first button is the one Return presses, and a page
    // decides when this dialog appears.
    let (buttons, text) = if CUSTOM_BUTTONS {
        (
            MessageButtons::OkCancelCustom(CANCEL.into(), ALLOW.into()),
            question.text.clone(),
        )
    } else {
        (
            MessageButtons::YesNo,
            format!("{}\n\nYes: allow. No: cancel.", question.text),
        )
    };
    let answer = MessageDialog::new()
        .set_level(MessageLevel::Warning)
        .set_title(&question.title)
        .set_description(text)
        .set_buttons(buttons)
        .show();
    is_allow(&answer)
}

/// Only an explicit **Allow** (or Yes) is one. Closing the dialog is not.
fn is_allow(answer: &MessageDialogResult) -> bool {
    match answer {
        MessageDialogResult::Custom(label) => label == ALLOW,
        MessageDialogResult::Yes => !CUSTOM_BUTTONS,
        MessageDialogResult::Ok | MessageDialogResult::No | MessageDialogResult::Cancel => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_allow_button_allows() {
        assert!(is_allow(&MessageDialogResult::Custom(ALLOW.into())));
        assert_eq!(is_allow(&MessageDialogResult::Yes), !CUSTOM_BUTTONS);
        for no in [
            MessageDialogResult::Custom(CANCEL.into()),
            MessageDialogResult::Ok,
            MessageDialogResult::No,
            MessageDialogResult::Cancel,
        ] {
            assert!(!is_allow(&no), "{no:?}");
        }
    }
}

/// Presses against a real server, with the stand-in tool.
#[cfg(all(test, unix))]
mod press_tests {
    use super::super::run::{Ran, fake};
    use super::*;
    use crate::Config;
    use std::cell::Cell;

    struct Window {
        _dirs: [tempfile::TempDir; 2],
        root: PathBuf,
        settings: PathBuf,
        server: Arc<LiveServer>,
        runtime: tokio::runtime::Runtime,
    }

    fn window(edit_enabled: bool) -> Window {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let root = dirs[0].path().canonicalize().unwrap();
        let settings = dirs[1].path().join("config.toml");
        let path = toml_edit::Value::from(fake::tool().to_str().unwrap());
        std::fs::write(&settings, format!("[ledgeline_reporter]\npath = {path}\n")).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = Config {
            root_dir: root.clone(),
            edit_enabled,
            ..Config::default()
        };
        let server = {
            let _in_runtime = runtime.enter();
            let reader = config.clone();
            LiveServer::init(config, true, Arc::new(move || Ok(reader.clone()))).unwrap()
        };
        Window {
            _dirs: dirs,
            root,
            settings,
            server,
            runtime,
        }
    }

    impl Window {
        fn press(&self, note: &str, ask: impl FnOnce(&Question) -> bool) -> Outcome {
            Press {
                server: Arc::clone(&self.server),
                folder: self.root.clone(),
                path: VaultPath::new(note).unwrap(),
                may_ask: MayAsk::Yes,
                approvals: Arc::new(Approvals::new(Some(self.settings.clone()))),
                runtime: self.runtime.handle().clone(),
            }
            .update(Duration::from_secs(60), ask)
        }
    }

    fn allow(_: &Question) -> bool {
        std::thread::sleep(super::super::flow::MIN_READING_TIME * 2);
        true
    }

    fn never(_: &Question) -> bool {
        panic!("asked")
    }

    #[test]
    fn the_tool_runs_only_once_the_folder_is_allowed() {
        let window = window(true);
        let note = fake::note(&window.root, "updated");
        let name = "updated report.md";
        assert_eq!(window.press(name, |_| false), Outcome::Declined);
        assert_eq!(fake::runs(&note), 0, "it ran without permission");

        let asked_before_running = Cell::new(false);
        let outcome = window.press(name, |question| {
            asked_before_running.set(fake::runs(&note) == 0);
            let folder = window.root.file_name().unwrap().to_str().unwrap();
            assert!(question.title.contains(folder), "{}", question.title);
            allow(question)
        });
        assert_eq!(outcome, Outcome::Ran(Ran::Updated));
        assert!(asked_before_running.get());

        // Saved, so neither this window nor the next one asks again.
        assert_eq!(window.press(name, never), Outcome::Ran(Ran::Updated));
        assert_eq!(fake::runs(&note), 2);
    }

    #[test]
    fn nothing_is_asked_or_run_with_editing_off_or_for_another_file() {
        let read_only = window(false);
        let note = fake::note(&read_only.root, "updated");
        assert_eq!(
            read_only.press("updated report.md", never),
            Outcome::Refused
        );
        assert_eq!(fake::runs(&note), 0);

        let editing = window(true);
        std::fs::write(editing.root.join("2026.journal"), "").unwrap();
        std::fs::write(editing.root.join(".hidden.md"), "").unwrap();
        for other in ["missing.md", "2026.journal", ".hidden.md", ""] {
            assert_eq!(editing.press(other, never), Outcome::Refused, "{other}");
        }
    }

    #[test]
    fn a_tool_that_went_away_is_not_asked_about() {
        let window = window(true);
        fake::note(&window.root, "updated");
        std::fs::write(&window.settings, "[ledgeline_reporter]\npath = \"off\"\n").unwrap();
        assert_eq!(window.press("updated report.md", never), Outcome::NoTool);
    }

    #[test]
    fn the_run_waits_for_a_save_in_progress() {
        let window = window(true);
        let note = fake::note(&window.root, "updated");
        Approvals::new(Some(window.settings.clone())).add(&window.root);
        let saving = window.server.current().lock_note_blocking(&note);
        std::thread::scope(|threads| {
            let press = threads.spawn(|| window.press("updated report.md", never));
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(fake::runs(&note), 0, "it ran during the save");
            drop(saving);
            assert_eq!(press.join().unwrap(), Outcome::Ran(Ran::Updated));
        });
    }
}

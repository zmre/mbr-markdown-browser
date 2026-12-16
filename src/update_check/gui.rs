//! The GUI half of the update check: the two menu items, the consent and
//! "newer version" dialogs, and the state the window's event loop keeps.
//!
//! Every dialog and request runs on a thread of its own (a modal dialog spins
//! its own run loop; rfd hands it to the main thread where the platform needs
//! it), so the event loop only ever flips a menu item. One flow at a time
//! ([`UpdateUi::busy`]): a second **Check for Updates…** while a dialog is up
//! is dropped.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use muda::{CheckMenuItem, IsMenuItem, MenuId, MenuItem};
use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};

use super::{
    CURRENT_VERSION, Channel, PrefChange, Release, StartupAction, UpdateEnv, Verdict,
    current_version, evaluate, latest_release,
};

/// Whether the platform's message dialog draws custom button labels. rfd
/// does on macOS; on Windows only with comctl32 v6 (a manifest mbr does not
/// ship), and the Linux backends vary, so elsewhere the dialogs use Yes/No/
/// Cancel and say what each button does.
const CUSTOM_BUTTONS: bool = cfg!(target_os = "macos");

const YES_CHECK: &str = "Yes, check";
const NO: &str = "No";
const OPEN_RELEASE_PAGE: &str = "Open release page";
const SKIP_THIS_VERSION: &str = "Skip this version";
const NOT_NOW: &str = "Not now";

/// The consent question and its explanation.
pub const CONSENT_TITLE: &str = "Check for new versions of mbr at startup?";
pub const CONSENT_DETAIL: &str =
    "mbr asks GitHub for the latest version number. Nothing about you or your notes is sent.";

/// **Check for Updates…** and **Check for Updates at Startup**: in the app
/// menu on macOS, the Help menu elsewhere. Only built where the channel can
/// check ([`UpdateMenu::new`]).
pub struct UpdateMenu {
    pub check_now: MenuItem,
    pub at_startup: CheckMenuItem,
}

impl UpdateMenu {
    /// The items, or `None` when this copy never checks (Nix, the env
    /// switch). The startup item starts unchecked and disabled without a
    /// global config file to keep the answer in; its real state arrives once
    /// the first page has loaded ([`UpdateUi::page_loaded`]), so building the
    /// menu reads no file.
    pub fn new(env: &UpdateEnv) -> Option<Self> {
        env.channel.can_check().then(|| Self {
            check_now: MenuItem::with_id("check_for_updates", "Check for &Updates…", true, None),
            at_startup: CheckMenuItem::with_id(
                "check_for_updates_at_startup",
                "Check for Updates at &Startup",
                env.prefs_path.is_some(),
                false,
                None,
            ),
        })
    }

    /// The two items, in menu order.
    pub fn items(&self) -> [&dyn IsMenuItem; 2] {
        [&self.check_now, &self.at_startup]
    }
}

/// What a background flow tells the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateEvent {
    /// The saved `check_on_startup` answer (read, or just given): the
    /// startup item's checkmark.
    StartupPref(bool),
}

/// Delivers an [`UpdateEvent`] to the window's event loop.
pub type UpdateSink = Arc<dyn Fn(UpdateEvent) + Send + Sync>;

/// The update check's state in the window's event loop.
pub struct UpdateUi {
    env: Arc<UpdateEnv>,
    menu: Option<UpdateMenu>,
    sink: UpdateSink,
    runtime: tokio::runtime::Handle,
    /// The first page has loaded (the startup flow ran or was skipped).
    started: bool,
    /// The startup item's state as last saved.
    startup_on: bool,
    /// A dialog or request is in flight.
    busy: Arc<AtomicBool>,
}

impl UpdateUi {
    pub fn new(
        env: UpdateEnv,
        menu: Option<UpdateMenu>,
        sink: UpdateSink,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            env: Arc::new(env),
            menu,
            sink,
            runtime,
            started: false,
            startup_on: false,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A page finished loading. The first time it is a real page (not the
    /// deferred launch's `about:blank`), the startup flow runs: the saved
    /// answer is read, then the question is asked or the check made.
    pub fn page_loaded(&mut self, url: &str) {
        if self.started || !url.starts_with("http") || self.menu.is_none() {
            return;
        }
        self.started = true;
        let Some(busy) = BusyGuard::claim(&self.busy) else {
            return;
        };
        let env = Arc::clone(&self.env);
        let sink = Arc::clone(&self.sink);
        let runtime = self.runtime.clone();
        std::thread::spawn(move || {
            let _busy = busy;
            let prefs = env.prefs();
            sink(UpdateEvent::StartupPref(
                prefs.check_on_startup == Some(true),
            ));
            let action = super::startup_action(
                super::Mode::Gui,
                env.channel,
                env.prefs_path.is_some(),
                prefs.check_on_startup,
            );
            let skipped = prefs.skipped_version;
            match action {
                StartupAction::Nothing => {}
                StartupAction::Ask => {
                    let yes = ask_consent();
                    env.write(&PrefChange::CheckOnStartup(yes));
                    sink(UpdateEvent::StartupPref(yes));
                    if yes {
                        check_and_report(&env, &runtime, CheckKind::Startup { skipped });
                    }
                }
                StartupAction::Check => {
                    check_and_report(&env, &runtime, CheckKind::Startup { skipped })
                }
            }
        });
    }

    /// A menu item was chosen; `true` when it was one of these.
    pub fn menu_event(&mut self, id: &MenuId) -> bool {
        let Some(menu) = &self.menu else {
            return false;
        };
        if id == menu.check_now.id() {
            let Some(busy) = BusyGuard::claim(&self.busy) else {
                tracing::debug!("Check for Updates: a check is already running");
                return true;
            };
            let env = Arc::clone(&self.env);
            let runtime = self.runtime.clone();
            std::thread::spawn(move || {
                let _busy = busy;
                check_and_report(&env, &runtime, CheckKind::Manual);
            });
            true
        } else if id == menu.at_startup.id() {
            // Kept here rather than read back from the item: whether a check
            // item has already toggled itself when its event arrives differs
            // between platforms, and setting it explicitly agrees with both.
            let on = !self.startup_on;
            self.startup_on = on;
            menu.at_startup.set_checked(on);
            let env = Arc::clone(&self.env);
            std::thread::spawn(move || env.write(&PrefChange::CheckOnStartup(on)));
            true
        } else {
            false
        }
    }

    /// An event from a background flow.
    pub fn handle(&mut self, event: UpdateEvent) {
        match event {
            UpdateEvent::StartupPref(on) => {
                self.startup_on = on;
                if let Some(menu) = &self.menu {
                    menu.at_startup.set_checked(on);
                }
            }
        }
    }
}

/// Holds [`UpdateUi::busy`] for one flow, released when dropped (also on a
/// panic in the flow's thread).
struct BusyGuard(Arc<AtomicBool>);

impl BusyGuard {
    fn claim(busy: &Arc<AtomicBool>) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(busy)))
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Who asked for a check.
enum CheckKind {
    /// The launch: silent unless something newer and not skipped exists.
    Startup { skipped: Option<String> },
    /// **Check for Updates…**: a skipped version is shown anyway (asking is a
    /// reason to see it), and "up to date" and failures are reported.
    Manual,
}

/// Checks (blocking this thread on the runtime) and reports: a newer version
/// opens the dialog.
fn check_and_report(env: &UpdateEnv, runtime: &tokio::runtime::Handle, kind: CheckKind) {
    let (manual, skipped) = match kind {
        CheckKind::Startup { skipped } => (false, skipped),
        CheckKind::Manual => (true, None),
    };
    match runtime.block_on(latest_release()) {
        Ok(release) => match evaluate(&current_version(), release, skipped.as_deref()) {
            Verdict::Available(release) => match ask_available(&release, env.channel) {
                AvailableChoice::Open => {
                    if let Err(e) = crate::external_open::open_external(&release.url) {
                        tracing::warn!("Could not open {}: {e}", release.url);
                    }
                }
                AvailableChoice::Skip => env.write(&PrefChange::SkippedVersion(release.tag)),
                AvailableChoice::NotNow => {}
            },
            Verdict::Skipped(release) => {
                tracing::debug!("Update check: {} is skipped", release.tag);
            }
            Verdict::UpToDate => {
                tracing::debug!("Update check: up to date");
                if manual {
                    message(
                        MessageLevel::Info,
                        "You're up to date",
                        &format!("mbr {CURRENT_VERSION} is the latest version."),
                    );
                }
            }
        },
        Err(e) => {
            tracing::debug!("Update check failed: {e}");
            if manual {
                message(
                    MessageLevel::Warning,
                    "Couldn't check for updates",
                    &e.to_string(),
                );
            }
        }
    }
}

fn message(level: MessageLevel, title: &str, description: &str) {
    MessageDialog::new()
        .set_level(level)
        .set_title(title)
        .set_description(description)
        .set_buttons(MessageButtons::Ok)
        .show();
}

/// The consent dialog; `true` = check at startup. Closing it is No.
fn ask_consent() -> bool {
    let buttons = if CUSTOM_BUTTONS {
        MessageButtons::OkCancelCustom(YES_CHECK.into(), NO.into())
    } else {
        MessageButtons::YesNo
    };
    let result = MessageDialog::new()
        .set_level(MessageLevel::Info)
        .set_title(CONSENT_TITLE)
        .set_description(CONSENT_DETAIL)
        .set_buttons(buttons)
        .show();
    consent_from(&result)
}

/// The consent dialog's answer: only an explicit yes is a yes.
fn consent_from(result: &MessageDialogResult) -> bool {
    match result {
        MessageDialogResult::Yes | MessageDialogResult::Ok => true,
        MessageDialogResult::Custom(label) => label == YES_CHECK,
        MessageDialogResult::No | MessageDialogResult::Cancel => false,
    }
}

/// What the user chose in the "newer version" dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvailableChoice {
    Open,
    Skip,
    NotNow,
}

/// The "newer version" dialog's text: what is available, the channel's
/// upgrade hint, and (without custom labels) what each button does.
fn available_message(current: &str, release: &Release, channel: Channel, legend: bool) -> String {
    let mut text = format!("mbr {} is available (you have {current}).", release.tag);
    if let Some(hint) = channel.upgrade_hint() {
        text.push_str("\n\n");
        text.push_str(hint);
    }
    if legend {
        text.push_str("\n\nYes: open the release page. No: skip this version. Cancel: not now.");
    }
    text
}

fn ask_available(release: &Release, channel: Channel) -> AvailableChoice {
    let buttons = if CUSTOM_BUTTONS {
        MessageButtons::YesNoCancelCustom(
            OPEN_RELEASE_PAGE.into(),
            SKIP_THIS_VERSION.into(),
            NOT_NOW.into(),
        )
    } else {
        MessageButtons::YesNoCancel
    };
    let result = MessageDialog::new()
        .set_level(MessageLevel::Info)
        .set_title("A new version of mbr is available")
        .set_description(available_message(
            CURRENT_VERSION,
            release,
            channel,
            !CUSTOM_BUTTONS,
        ))
        .set_buttons(buttons)
        .show();
    available_choice(&result)
}

/// The "newer version" dialog's answer, from custom labels or the plain
/// Yes/No/Cancel. Closing it is "Not now".
fn available_choice(result: &MessageDialogResult) -> AvailableChoice {
    match result {
        MessageDialogResult::Custom(label) if label == OPEN_RELEASE_PAGE => AvailableChoice::Open,
        MessageDialogResult::Custom(label) if label == SKIP_THIS_VERSION => AvailableChoice::Skip,
        MessageDialogResult::Yes | MessageDialogResult::Ok => AvailableChoice::Open,
        MessageDialogResult::No => AvailableChoice::Skip,
        MessageDialogResult::Custom(_) | MessageDialogResult::Cancel => AvailableChoice::NotNow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_needs_an_explicit_yes() {
        assert!(consent_from(&MessageDialogResult::Custom(YES_CHECK.into())));
        assert!(consent_from(&MessageDialogResult::Yes));
        assert!(!consent_from(&MessageDialogResult::Custom(NO.into())));
        assert!(!consent_from(&MessageDialogResult::No));
        assert!(!consent_from(&MessageDialogResult::Cancel));
    }

    #[test]
    fn available_dialog_answers() {
        use AvailableChoice::*;
        let cases = [
            (MessageDialogResult::Custom(OPEN_RELEASE_PAGE.into()), Open),
            (MessageDialogResult::Custom(SKIP_THIS_VERSION.into()), Skip),
            (MessageDialogResult::Custom(NOT_NOW.into()), NotNow),
            (MessageDialogResult::Yes, Open),
            (MessageDialogResult::No, Skip),
            (MessageDialogResult::Cancel, NotNow),
        ];
        for (result, expected) in cases {
            assert_eq!(available_choice(&result), expected, "{result:?}");
        }
    }

    #[test]
    fn available_text_names_versions_hint_and_buttons() {
        let release = Release {
            tag: "0.9.2".into(),
            version: super::super::parse_version("0.9.2"),
            url: super::super::LATEST_RELEASE_PAGE.into(),
        };
        assert_eq!(
            available_message("0.9.1", &release, Channel::Packaged, false),
            "mbr 0.9.2 is available (you have 0.9.1)."
        );
        let text = available_message("0.9.1", &release, Channel::Homebrew, true);
        assert!(text.contains("brew upgrade --cask mbr"), "{text}");
        assert!(text.contains("Yes: open the release page"), "{text}");
    }

    #[test]
    fn menu_only_where_the_channel_checks() {
        let env = |channel| UpdateEnv {
            channel,
            prefs_path: None,
        };
        // Building a muda item needs no window, but on macOS it must be on the
        // main thread; only the `None` cases are checked here.
        assert!(UpdateMenu::new(&env(Channel::Nix)).is_none());
        assert!(UpdateMenu::new(&env(Channel::Disabled)).is_none());
    }
}

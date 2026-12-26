//! The steps of one press, in order, and the bookkeeping around them. No
//! window, dialog or thread here: [`super::window`] supplies those, tests
//! supply stand-ins.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::approve::Approvals;
use super::run::Ran;

/// After **Cancel**, how long until the same folder may be asked about again,
/// so a page cannot put the dialog straight back up.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

/// How many times **Cancel** is taken before mbr stops asking about a folder
/// until it is restarted.
const MAX_REFUSALS: u32 = 3;

/// An **Allow** given sooner than this was not read: a key already on its way
/// down when a page put the dialog up. It counts as **Cancel**.
pub const MIN_READING_TIME: Duration = Duration::from_millis(600);

/// How long a message stays on the page.
pub const TOAST_MS: u32 = 3000;

/// What came of one press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Editing is off, or the path is not a note mbr would edit.
    Refused,
    /// The tool is turned off or not installed (any more).
    NoTool,
    /// The reader chose **Cancel**.
    Declined,
    /// The folder is not approved and was refused too recently, or too often,
    /// to ask again.
    NotAsked,
    Ran(Ran),
}

/// Whether the reader can be asked about a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MayAsk {
    Yes,
    No,
}

/// Takes one press through its steps. Nothing runs before the folder is
/// approved, and nothing is asked before it is certain there is something to
/// run.
///
/// - `ready` answers what would run now: the note and tool, or why not. It is
///   asked again after the dialog, which may have been up for a long time.
/// - `ask` shows the dialog and waits for the answer.
/// - `run` runs the tool.
pub fn update<T>(
    folder: &Path,
    approvals: &Approvals,
    may_ask: MayAsk,
    ready: impl Fn() -> Result<T, Outcome>,
    ask: impl FnOnce(&Question) -> bool,
    run: impl FnOnce(T) -> Ran,
) -> Outcome {
    let first = match ready() {
        Ok(ready) => ready,
        Err(outcome) => return outcome,
    };
    if approvals.contains(folder) {
        return Outcome::Ran(run(first));
    }
    if may_ask == MayAsk::No {
        return Outcome::NotAsked;
    }
    let asked = Instant::now();
    if !ask(&Question::about(folder, approvals.can_save(folder)))
        || asked.elapsed() < MIN_READING_TIME
    {
        return Outcome::Declined;
    }
    approvals.add(folder);
    match ready() {
        Ok(ready) => Outcome::Ran(run(ready)),
        Err(outcome) => outcome,
    }
}

/// The dialog asking to update reports in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub title: String,
    pub text: String,
}

impl Question {
    /// The question about `folder`, whose name and path come from the open
    /// repository, never from a page. `saved` is whether **Allow** will be
    /// remembered.
    pub fn about(folder: &Path, saved: bool) -> Self {
        let path = mbr_core::outside_link::display_path(folder);
        let name = folder
            .file_name()
            .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
        let mut text = format!(
            "mbr will run ledgeline-reporter on reports in this folder. A report can read any \
             ledger file your account can read and copy its data into the note. Only allow this \
             for folders whose notes you trust.\n\nFolder: {}",
            one_line(&path, 300)
        );
        if !saved {
            text.push_str(
                "\n\nmbr cannot save your answer, because its global config file is turned off or \
                 cannot be changed. It will ask again after you restart mbr.",
            );
        }
        Self {
            title: format!("Let mbr update reports in \"{}\"?", one_line(&name, 80)),
            text,
        }
    }
}

/// How an outcome is shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    /// The note was written: reload it.
    pub reload: bool,
    /// A short message on the page.
    pub toast: Option<&'static str>,
    /// A system dialog, as title and text.
    pub dialog: Option<(&'static str, String)>,
}

impl Outcome {
    /// What the reader sees. Only a run they approved can put up a dialog, so
    /// a page in a folder they did not approve cannot. `macos` adds where to
    /// lift a privacy refusal.
    pub fn shown(&self, macos: bool) -> Shown {
        let toast = |text| Shown {
            toast: Some(text),
            ..Shown::default()
        };
        let dialog = |reload, title, text: &str| Shown {
            reload,
            toast: None,
            dialog: Some((title, dialog_text(text, macos))),
        };
        let ran = match self {
            Self::Refused => return toast("This note cannot be updated from here"),
            Self::NoTool => return toast("mbr did not find ledgeline-reporter"),
            Self::Declined => return Shown::default(),
            Self::NotAsked => {
                return toast("Not allowed. Wait a moment, or restart mbr to be asked again");
            }
            Self::Ran(ran) => ran,
        };
        const NOT_UPDATED: &str = "Could Not Update Report";
        match ran {
            Ran::Updated => Shown {
                reload: true,
                ..toast("Report updated")
            },
            Ran::Unchanged => toast("Report is already up to date"),
            Ran::BlocksFailed { updated, messages } => {
                dialog(*updated, "Some Blocks Could Not Be Updated", messages)
            }
            Ran::ChangedMeanwhile => dialog(
                false,
                NOT_UPDATED,
                "Another program changed the note while it was being updated. Nothing was \
                 written. Try again.",
            ),
            Ran::Failed(messages) => dialog(false, NOT_UPDATED, messages),
            Ran::TimedOut => dialog(
                false,
                NOT_UPDATED,
                "ledgeline-reporter was still running after two minutes, so mbr stopped it.",
            ),
            Ran::CouldNotStart(why) => dialog(
                false,
                NOT_UPDATED,
                &format!("ledgeline-reporter could not be started: {why}"),
            ),
        }
    }
}

/// The tool's messages, short enough for a dialog.
fn dialog_text(messages: &str, macos: bool) -> String {
    const LINES: usize = 12;
    const LINE: usize = 400;
    let mut lines = messages.lines().filter(|line| !line.trim().is_empty());
    let mut text: Vec<String> = lines
        .by_ref()
        .take(LINES)
        .map(|line| one_line(line, LINE))
        .collect();
    match lines.count() {
        0 => {}
        more => text.push(format!("… and {more} more lines")),
    }
    if macos && messages.contains("Operation not permitted") {
        text.push(
            "\nmacOS did not let mbr read a file. You can allow it in System Settings, Privacy & \
             Security, Files and Folders."
                .to_owned(),
        );
    }
    text.join("\n")
}

/// `text` without control or direction-changing characters, at most `max`
/// characters long.
fn one_line(text: &str, max: usize) -> String {
    let shown = |c: &char| {
        !c.is_control()
            && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    let mut chars = text.chars().filter(shown);
    let mut line: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        line.push('…');
    }
    line
}

/// What the window does with its page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Load the page on screen again.
    Reload,
    /// Tell the button its run is over ([`super::FINISH_SCRIPT`]).
    Finish,
    Toast(&'static str),
}

/// The window's state: at most one press at a time, whatever a page posts.
#[derive(Debug, Default)]
pub struct Presses {
    /// The page the press being handled came from.
    current: Option<String>,
    refusals: HashMap<PathBuf, (u32, Instant)>,
    /// A message to show once the reloaded page is up.
    notice: Option<Notice>,
}

#[derive(Debug)]
struct Notice {
    page: String,
    toast: &'static str,
    first_shown: Option<Instant>,
}

/// The page itself, without the fragment that only scrolls it.
fn page_of(url: &str) -> String {
    url.split_once('#').map_or(url, |(page, _)| page).to_owned()
}

impl Presses {
    /// A page on screen at `url` asks for an update in `folder`. `Ok` claims
    /// the one slot until [`Self::finished`]; `Err` is what to tell the page,
    /// and nothing is queued.
    pub fn begin(&mut self, folder: &Path, url: &str, now: Instant) -> Result<MayAsk, Vec<Action>> {
        if self.current.is_some() {
            return Err(vec![
                Action::Finish,
                Action::Toast("A report is already being updated"),
            ]);
        }
        self.current = Some(page_of(url));
        Ok(match self.refusals.get(folder) {
            Some((times, last))
                if *times >= MAX_REFUSALS || now.duration_since(*last) < ASK_AGAIN_AFTER =>
            {
                MayAsk::No
            }
            _ => MayAsk::Yes,
        })
    }

    /// The press led to `outcome`: what to do with the page now on screen at
    /// `url`. `same_server` is whether the window still shows the repository
    /// the press came from, `editor_open` whether a reload would lose edits.
    ///
    /// The slot stays taken until [`Self::finished`], since a dialog may
    /// still be up.
    pub fn outcome(
        &mut self,
        folder: &Path,
        outcome: &Outcome,
        shown: &Shown,
        page: Page<'_>,
        now: Instant,
    ) -> Vec<Action> {
        if *outcome == Outcome::Declined {
            let (times, last) = self
                .refusals
                .entry(folder.to_path_buf())
                .or_insert((0, now));
            *times += 1;
            *last = now;
        }
        if !page.same_server {
            return Vec::new();
        }
        let page_now = page_of(page.url);
        let same_page = self.current.as_deref() == Some(page_now.as_str());
        if shown.reload && same_page && !page.editor_open {
            self.notice = shown.toast.map(|toast| Notice {
                page: page_now,
                toast,
                first_shown: None,
            });
            return vec![Action::Reload];
        }
        std::iter::once(Action::Finish)
            .chain(shown.toast.map(Action::Toast))
            .collect()
    }

    /// The press is over, its dialog (if any) dismissed.
    pub fn finished(&mut self) {
        self.current = None;
    }

    /// A page finished loading: the message waiting for it, if any.
    ///
    /// The watcher sees the tool's write too and may reload the page at the
    /// same moment, so the message is given again to any load of the page
    /// that finishes while it should still be on screen.
    pub fn page_loaded(&mut self, url: &str, now: Instant) -> Option<Action> {
        let notice = self.notice.as_mut()?;
        let shown = *notice.first_shown.get_or_insert(now);
        let on_screen = Duration::from_millis(u64::from(TOAST_MS));
        if notice.page != page_of(url) || now.duration_since(shown) >= on_screen {
            self.notice = None;
            return None;
        }
        Some(Action::Toast(notice.toast))
    }
}

/// The page on screen when a run ends.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    pub url: &'a str,
    pub same_server: bool,
    pub editor_open: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const PAGE: &str = "http://127.0.0.1:5220/books/july/";

    /// Runs one press, recording the order of its steps.
    fn press(
        approvals: &Approvals,
        may_ask: MayAsk,
        ready: impl Fn(usize) -> Result<(), Outcome>,
        answer: bool,
        reading: Duration,
    ) -> (Outcome, Vec<&'static str>) {
        let steps = RefCell::new(Vec::new());
        let asked = Cell::new(0);
        let outcome = update(
            Path::new("/books"),
            approvals,
            may_ask,
            || {
                asked.set(asked.get() + 1);
                ready(asked.get())
            },
            |_| {
                steps.borrow_mut().push("ask");
                std::thread::sleep(reading);
                answer
            },
            |()| {
                steps.borrow_mut().push("run");
                Ran::Updated
            },
        );
        (outcome, steps.into_inner())
    }

    const READ: Duration = Duration::from_millis(650);

    #[test]
    fn nothing_runs_before_allow() {
        let approvals = Approvals::new(None);
        let ok = |_| Ok(());
        let (outcome, steps) = press(&approvals, MayAsk::Yes, ok, false, READ);
        assert_eq!((outcome, steps), (Outcome::Declined, vec!["ask"]));
        assert!(
            !approvals.contains(Path::new("/books")),
            "Cancel is not kept"
        );

        let (outcome, steps) = press(&approvals, MayAsk::Yes, ok, true, READ);
        assert_eq!(outcome, Outcome::Ran(Ran::Updated));
        assert_eq!(steps, ["ask", "run"]);

        let (_, steps) = press(&approvals, MayAsk::Yes, ok, true, READ);
        assert_eq!(steps, ["run"], "asked once per folder");
    }

    #[test]
    fn an_allow_nobody_could_have_read_does_not_count() {
        let approvals = Approvals::new(None);
        let (outcome, steps) = press(&approvals, MayAsk::Yes, |_| Ok(()), true, Duration::ZERO);
        assert_eq!((outcome, steps), (Outcome::Declined, vec!["ask"]));
        assert!(!approvals.contains(Path::new("/books")));
    }

    #[test]
    fn what_cannot_run_is_never_asked_about() {
        for refusal in [Outcome::Refused, Outcome::NoTool] {
            let approvals = Approvals::new(None);
            let (outcome, steps) = press(
                &approvals,
                MayAsk::Yes,
                |_| Err(refusal.clone()),
                true,
                READ,
            );
            assert_eq!((outcome, steps.len()), (refusal, 0));
        }
        let (outcome, steps) = press(&Approvals::new(None), MayAsk::No, |_| Ok(()), true, READ);
        assert_eq!((outcome, steps.len()), (Outcome::NotAsked, 0));
    }

    #[test]
    fn editing_turned_off_while_the_dialog_was_up_stops_the_run() {
        let (outcome, steps) = press(
            &Approvals::new(None),
            MayAsk::Yes,
            |time| {
                if time == 1 {
                    Ok(())
                } else {
                    Err(Outcome::Refused)
                }
            },
            true,
            READ,
        );
        assert_eq!((outcome, steps), (Outcome::Refused, vec!["ask"]));
    }

    #[test]
    fn the_question_names_the_folder_and_what_it_allows() {
        let question = Question::about(Path::new("/Users/me/finance-notes"), true);
        assert_eq!(
            question.title,
            "Let mbr update reports in \"finance-notes\"?"
        );
        assert!(
            question
                .text
                .contains("A report can read any ledger file your account can read")
        );
        assert!(question.text.ends_with("Folder: /Users/me/finance-notes"));
        let unsaved = Question::about(Path::new("/Users/me/finance-notes"), false);
        assert!(unsaved.text.contains("ask again after you restart mbr"));
        // A folder name cannot lay out the dialog or push the question away.
        let odd = Question::about(
            &Path::new("/x").join(format!("a\"?\n\n\u{202e}{}", "b".repeat(200))),
            true,
        );
        assert!(!odd.title.contains(['\n', '\u{202e}']));
        assert!(odd.title.chars().count() < 120);
        assert_eq!(odd.text.lines().count(), 3);
    }

    /// The window's part, played by a test: a page that posts requests as
    /// fast as it can gets one dialog or run at a time and queues nothing.
    #[test]
    fn a_hostile_page_cannot_stack_or_queue_anything() {
        let start = Instant::now();
        let folder = Path::new("/books");
        let mut presses = Presses::default();
        let decline = |presses: &mut Presses, now| {
            let shown = Outcome::Declined.shown(false);
            presses.outcome(folder, &Outcome::Declined, &shown, on(PAGE), now);
            presses.finished();
        };
        let mut dialogs = 0;
        // A hundred minutes of a request every 50 ms, each refused dialog
        // staying up for a second.
        let mut up_until: Option<Duration> = None;
        for tick in 0..120_000u32 {
            let at = Duration::from_millis(50) * tick;
            if up_until.is_some_and(|until| at >= until) {
                up_until = None;
                decline(&mut presses, start + at);
            }
            match presses.begin(folder, PAGE, start + at) {
                Ok(MayAsk::Yes) => {
                    assert!(up_until.is_none(), "a second dialog");
                    dialogs += 1;
                    up_until = Some(at + Duration::from_secs(1));
                }
                Ok(MayAsk::No) => presses.finished(),
                Err(actions) => {
                    assert!(up_until.is_some());
                    assert_eq!(actions[0], Action::Finish);
                }
            }
        }
        assert_eq!(dialogs, MAX_REFUSALS);
        // Another folder is another question.
        assert_eq!(
            presses.begin(Path::new("/other"), PAGE, start),
            Ok(MayAsk::Yes)
        );
    }

    #[test]
    fn a_reader_who_cancelled_can_try_again_a_little_later() {
        let start = Instant::now();
        let folder = Path::new("/books");
        let mut presses = Presses::default();
        assert_eq!(presses.begin(folder, PAGE, start), Ok(MayAsk::Yes));
        let shown = Outcome::Declined.shown(false);
        let actions = presses.outcome(folder, &Outcome::Declined, &shown, on(PAGE), start);
        assert_eq!(actions, [Action::Finish]);
        presses.finished();
        assert_eq!(presses.begin(folder, PAGE, start), Ok(MayAsk::No));
        presses.finished();
        assert_eq!(
            presses.begin(folder, PAGE, start + ASK_AGAIN_AFTER),
            Ok(MayAsk::Yes)
        );
    }

    fn on(url: &str) -> Page<'_> {
        Page {
            url,
            same_server: true,
            editor_open: false,
        }
    }

    /// Presses the button on `PAGE` and ends the run with `ran`.
    fn end(presses: &mut Presses, ran: Ran, page: Page<'_>, now: Instant) -> Vec<Action> {
        presses.begin(Path::new("/books"), PAGE, now).unwrap();
        let outcome = Outcome::Ran(ran);
        let actions = presses.outcome(
            Path::new("/books"),
            &outcome,
            &outcome.shown(false),
            page,
            now,
        );
        presses.finished();
        actions
    }

    #[test]
    fn an_update_reloads_the_page_and_then_says_so() {
        let now = Instant::now();
        let mut presses = Presses::default();
        let on_heading = format!("{PAGE}#totals");
        assert_eq!(
            end(&mut presses, Ran::Updated, on(&on_heading), now),
            [Action::Reload]
        );
        let toast = Some(Action::Toast("Report updated"));
        assert_eq!(presses.page_loaded(PAGE, now), toast);
        // The live reload that raced this one must not take it away.
        let later = now + Duration::from_millis(400);
        assert_eq!(presses.page_loaded(&on_heading, later), toast);
        assert_eq!(
            presses.page_loaded(PAGE, now + Duration::from_secs(4)),
            None
        );
        assert_eq!(presses.page_loaded(PAGE, now), None, "forgotten");
    }

    #[test]
    fn a_page_that_moved_on_is_not_reloaded() {
        let now = Instant::now();
        let done = [Action::Finish, Action::Toast("Report updated")];
        let mut presses = Presses::default();
        let elsewhere = on("http://127.0.0.1:5220/other/");
        assert_eq!(end(&mut presses, Ran::Updated, elsewhere, now), done);
        let editing = Page {
            editor_open: true,
            ..on(PAGE)
        };
        assert_eq!(end(&mut presses, Ran::Updated, editing, now), done);
        let other_folder = Page {
            same_server: false,
            ..on(PAGE)
        };
        assert_eq!(end(&mut presses, Ran::Updated, other_folder, now), []);
        assert_eq!(presses.page_loaded(PAGE, now), None);
    }

    #[test]
    fn every_end_without_a_reload_stops_the_spinner() {
        let now = Instant::now();
        let mut presses = Presses::default();
        for ran in [
            Ran::Unchanged,
            Ran::ChangedMeanwhile,
            Ran::Failed("x".into()),
            Ran::TimedOut,
            Ran::CouldNotStart("x".into()),
            Ran::BlocksFailed {
                updated: false,
                messages: "x".into(),
            },
        ] {
            let actions = end(&mut presses, ran.clone(), on(PAGE), now);
            assert_eq!(actions[0], Action::Finish, "{ran:?}");
        }
    }

    #[test]
    fn what_each_outcome_shows() {
        let shown = |ran| Outcome::Ran(ran).shown(true);
        assert_eq!(
            shown(Ran::Unchanged).toast,
            Some("Report is already up to date")
        );
        let partly = shown(Ran::BlocksFailed {
            updated: true,
            messages: "error: a.md:3: net: bad".into(),
        });
        assert!(partly.reload);
        assert_eq!(partly.dialog.unwrap().1, "error: a.md:3: net: bad");
        assert!(!shown(Ran::Failed("x".into())).reload);
        assert!(
            shown(Ran::ChangedMeanwhile)
                .dialog
                .unwrap()
                .1
                .contains("Another program")
        );
        // Nothing that did not run puts up a dialog.
        for outcome in [
            Outcome::Refused,
            Outcome::NoTool,
            Outcome::Declined,
            Outcome::NotAsked,
        ] {
            assert_eq!(outcome.shown(true).dialog, None, "{outcome:?}");
            assert!(!outcome.shown(true).reload);
        }
    }

    #[test]
    fn a_macos_privacy_refusal_says_where_to_allow_it() {
        let denied = "error: ~/books/2026.journal: Operation not permitted (os error 1)";
        let text = |macos| {
            Outcome::Ran(Ran::Failed(denied.into()))
                .shown(macos)
                .dialog
                .unwrap()
                .1
        };
        assert!(text(true).contains("System Settings, Privacy & Security, Files and Folders"));
        assert_eq!(text(false), denied);
        assert!(!dialog_text("error: no journal", true).contains("System Settings"));
    }

    #[test]
    fn long_messages_are_cut() {
        let many = (0..500)
            .map(|n| format!("error {n}\u{1b}[31m {}", "x".repeat(1000)))
            .collect::<Vec<_>>()
            .join("\n");
        let text = dialog_text(&many, false);
        assert!(text.ends_with("… and 488 more lines"), "{text}");
        assert!(text.len() < 6000);
        assert!(!text.contains('\u{1b}'));
    }
}

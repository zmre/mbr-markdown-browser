//! One bounded run of the tool, and what its output means.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use mbr_core::outside_link::display_path;
use parking_lot::Mutex;

/// How long one press may keep the tool running, a second try included.
pub const TIME_LIMIT: Duration = Duration::from_secs(120);

/// How much of each output stream is kept. The rest is read and dropped, so
/// the tool never blocks on a full pipe.
const OUTPUT_LIMIT: usize = 256 * 1024;

/// How often a running tool is checked on.
const POLL: Duration = Duration::from_millis(10);

/// How long output may keep arriving after the tool itself has ended (a
/// program it started can hold the pipe open).
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// The tool's words for "another program wrote the note while I worked".
const CHANGED_MEANWHILE: &str = "changed on disk while its snapshots were made";

/// Which program to run on which note.
#[derive(Debug, Clone, Copy)]
pub struct Invocation<'a> {
    pub tool: &'a Path,
    /// The note's absolute path.
    pub note: &'a Path,
    /// `PATH` for the tool; `None` = this process's own.
    pub path: Option<&'a OsString>,
}

/// What became of one press of the button, once the tool was started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ran {
    Updated,
    Unchanged,
    /// Some blocks failed; the others were written (`updated`) or were
    /// already up to date.
    BlocksFailed {
        updated: bool,
        messages: String,
    },
    /// Another program kept changing the note. Nothing was written.
    ChangedMeanwhile,
    Failed(String),
    /// Stopped at the time limit.
    TimedOut,
    CouldNotStart(String),
}

/// What one finished process left.
#[derive(Debug, Default)]
struct Output {
    success: bool,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

/// Runs `ledgeline-reporter embed <note>`, once more if another program
/// changed the note meanwhile. Blocks for at most `limit` (plus a moment to
/// stop it).
pub fn update_note(invocation: Invocation<'_>, limit: Duration) -> Ran {
    let deadline = Instant::now() + limit;
    let name = invocation
        .note
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let once = || match run(invocation, deadline) {
        Ok(output) => read_output(&output, &name),
        Err(e) => Ran::CouldNotStart(e.to_string()),
    };
    match once() {
        Ran::ChangedMeanwhile => once(),
        ran => ran,
    }
}

/// What a finished run means. The exit code alone does not say: it is 1 both
/// for "failed" and for "updated, but a block failed", so the
/// `<path>: updated (…)` line decides.
fn read_output(output: &Output, note_name: &str) -> Ran {
    if output.timed_out {
        return Ran::TimedOut;
    }
    let says = |status: &str| {
        let wanted = format!("{note_name}: {status}");
        output.stdout.lines().any(|line| line.contains(&wanted))
    };
    let updated = says("updated (");
    match (output.success, updated, says("unchanged")) {
        (true, _, true) => Ran::Unchanged,
        (true, _, false) => Ran::Updated,
        (false, false, false) if output.stderr.contains(CHANGED_MEANWHILE) => Ran::ChangedMeanwhile,
        (false, false, false) => Ran::Failed(messages(output)),
        (false, updated, _) => Ran::BlocksFailed {
            updated,
            messages: messages(output),
        },
    }
}

/// The tool's own messages: what it wrote to stderr, else to stdout.
fn messages(output: &Output) -> String {
    [&output.stderr, &output.stdout]
        .into_iter()
        .map(|text| text.trim())
        .find(|text| !text.is_empty())
        .unwrap_or("It gave no reason.")
        .to_owned()
}

/// Starts the tool, waits for it until `deadline`, and stops it and whatever
/// it started if it is still going.
fn run(invocation: Invocation<'_>, deadline: Instant) -> io::Result<Output> {
    let mut command = Command::new(invocation.tool);
    command
        .arg("embed")
        // Absolute, so it can never be read as an option; without the `\\?\`
        // Windows' canonical paths start with.
        .arg(match cfg!(windows) {
            true => display_path(invocation.note).into(),
            false => invocation.note.as_os_str().to_owned(),
        })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = invocation.path {
        command.env("PATH", path);
    }
    #[cfg(unix)]
    {
        // Its own process group, so stopping it also stops the hledger it
        // may have started.
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let stdout = Kept::of(child.stdout.take());
    let stderr = Kept::of(child.stderr.take());

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            Ok(None) => break None,
            Err(e) => {
                stop(&mut child);
                return Err(e);
            }
        }
    };
    if status.is_none() {
        stop(&mut child);
    }
    let drained = Instant::now() + DRAIN_GRACE;
    if !(stdout.ended_by(drained) && stderr.ended_by(drained)) {
        // Something it left running still holds the pipes.
        stop(&mut child);
    }
    Ok(Output {
        success: status.is_some_and(|status| status.success()),
        stdout: stdout.text(),
        stderr: stderr.text(),
        timed_out: status.is_none(),
    })
}

/// Kills the child and its process group, and reaps it. On Windows only the
/// child itself: a program it started ends by itself once its pipes are gone.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    if let Some(group) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// One output stream, read to its end on a thread of its own, the first
/// [`OUTPUT_LIMIT`] bytes kept.
struct Kept {
    bytes: Arc<Mutex<Vec<u8>>>,
    ended: Receiver<()>,
}

impl Kept {
    fn of(stream: Option<impl Read + Send + 'static>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (done, ended) = channel::<()>();
        if let Some(mut stream) = stream {
            let bytes = Arc::clone(&bytes);
            std::thread::spawn(move || {
                // Dropped when the stream ends, which is what `ended` sees.
                let _done = done;
                let mut chunk = [0; 8192];
                while let Ok(read @ 1..) = stream.read(&mut chunk) {
                    let mut bytes = bytes.lock();
                    let room = OUTPUT_LIMIT.saturating_sub(bytes.len());
                    bytes.extend_from_slice(&chunk[..read.min(room)]);
                }
            });
        }
        Self { bytes, ended }
    }

    /// Waits for the end of the stream until `deadline`.
    fn ended_by(&self, deadline: Instant) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        self.ended.recv_timeout(left) == Err(RecvTimeoutError::Disconnected)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock()).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(success: bool, stdout: &str, stderr: &str) -> Output {
        Output {
            success,
            stdout: stdout.into(),
            stderr: stderr.into(),
            timed_out: false,
        }
    }

    #[test]
    fn the_status_line_decides_not_the_exit_code() {
        let updated = "books/july.md: updated (report, 2 images written)\n";
        let unchanged = "books/july.md: unchanged\n";
        let blocks = "error: books/july.md:9: net: no such account\nnote: books/july.md: failed blocks were embedded as cautions\n";
        let read = |output: Output| read_output(&output, "july.md");
        assert_eq!(read(output(true, updated, "")), Ran::Updated);
        assert_eq!(read(output(true, unchanged, "")), Ran::Unchanged);
        assert_eq!(
            read(output(false, updated, blocks)),
            Ran::BlocksFailed {
                updated: true,
                messages: blocks.trim().into()
            }
        );
        assert_eq!(
            read(output(false, unchanged, blocks)),
            Ran::BlocksFailed {
                updated: false,
                messages: blocks.trim().into()
            }
        );
        assert_eq!(
            read(output(false, "", "error: no journal\n")),
            Ran::Failed("error: no journal".into())
        );
        assert_eq!(
            read(output(false, "", "")),
            Ran::Failed("It gave no reason.".into())
        );
        let changed = "error: july.md: july.md changed on disk while its snapshots were made; it was not written, try again\n";
        assert_eq!(read(output(false, "", changed)), Ran::ChangedMeanwhile);
        // Words a journal put in a block's error are not the tool's verdict.
        assert!(matches!(
            read(output(false, updated, changed)),
            Ran::BlocksFailed { updated: true, .. }
        ));
        // Another note's line is not this one's.
        assert_eq!(
            read(output(false, "august.md: updated (report)\n", "e")),
            Ran::Failed("e".into())
        );
    }
}

/// The stand-in tool: `tests/fixtures/fake-ledgeline-reporter.sh`, told what
/// to do by the note's text.
#[cfg(all(test, unix))]
pub(super) mod fake {
    use super::*;
    use std::path::PathBuf;

    pub fn tool() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-ledgeline-reporter.sh")
    }

    /// A note that makes the stand-in behave as `case` says.
    pub fn note(folder: &Path, case: &str) -> PathBuf {
        let note = folder.join(format!("{case} report.md"));
        std::fs::write(&note, format!("{case}\n")).unwrap();
        note
    }

    pub fn update(note: &Path, limit: Duration) -> Ran {
        update_note(
            Invocation {
                tool: &tool(),
                note,
                path: None,
            },
            limit,
        )
    }

    /// How many times the stand-in ran on `note`.
    pub fn runs(note: &Path) -> usize {
        std::fs::read_to_string(note.with_extension("runs")).map_or(0, |log| log.lines().count())
    }
}

#[cfg(all(test, unix))]
mod fake_tool_tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    fn case(name: &str) -> (Ran, usize, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let note = fake::note(dir.path(), name);
        let ran = fake::update(&note, LONG);
        (ran, fake::runs(&note), dir)
    }

    #[test]
    fn every_outcome_of_the_tool() {
        assert_eq!(case("updated").0, Ran::Updated);
        assert_eq!(case("unchanged").0, Ran::Unchanged);
        assert!(matches!(
            case("partly").0,
            Ran::BlocksFailed { updated: true, messages } if messages.contains("no such account")
        ));
        assert!(matches!(
            case("failed").0,
            Ran::Failed(messages) if messages.contains("no journal")
        ));
        let crashed = case("crashed").0;
        assert!(matches!(crashed, Ran::Failed(_)), "{crashed:?}");
    }

    #[test]
    fn a_note_changed_meanwhile_is_tried_once_more() {
        let (ran, runs, _dir) = case("changed-once");
        assert_eq!((ran, runs), (Ran::Updated, 2));
        let (ran, runs, _dir) = case("changed");
        assert_eq!((ran, runs), (Ran::ChangedMeanwhile, 2));
    }

    #[test]
    fn the_tool_gets_one_absolute_path_and_no_input() {
        let (ran, _, dir) = case("arguments");
        assert_eq!(ran, Ran::Updated);
        let log = std::fs::read_to_string(dir.path().join("arguments report.log")).unwrap();
        let note = dir.path().join("arguments report.md");
        assert_eq!(
            log,
            format!("2\nembed\n{}\ninput: none\n", note.display()),
            "arguments and stdin"
        );
    }

    #[test]
    fn a_flood_of_output_is_read_but_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let note = fake::note(dir.path(), "flood");
        let tool = fake::tool();
        let invocation = Invocation {
            tool: &tool,
            note: &note,
            path: None,
        };
        let output = run(invocation, Instant::now() + LONG).unwrap();
        assert!(!output.timed_out, "a full pipe would have blocked it");
        assert_eq!(output.stdout.len(), OUTPUT_LIMIT);
        assert_eq!(output.stderr.len(), OUTPUT_LIMIT);
        assert_eq!(read_output(&output, "flood report.md"), Ran::Updated);
    }

    #[test]
    fn a_run_that_never_ends_is_stopped_with_everything_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let note = fake::note(dir.path(), "endless");
        let started = Instant::now();
        assert_eq!(
            fake::update(&note, Duration::from_millis(1500)),
            Ran::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(fake::runs(&note), 1, "not tried again");

        // The program it started is gone too.
        let pid = std::fs::read_to_string(note.with_extension("child")).unwrap();
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        let gone = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            rustix::process::test_kill_process(pid).is_err()
        });
        assert!(gone, "its child is still running");
    }

    #[test]
    fn a_program_left_behind_does_not_hold_up_the_result() {
        let started = Instant::now();
        assert_eq!(case("leftover").0, Ran::Updated);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_program_that_will_not_start_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let invocation = Invocation {
            tool: &dir.path().join("missing"),
            note: &fake::note(dir.path(), "updated"),
            path: None,
        };
        assert!(matches!(
            update_note(invocation, LONG),
            Ran::CouldNotStart(_)
        ));
    }
}

/// The installed tool on an invented ledger. Run by hand:
/// `cargo test --lib real_tool -- --ignored --nocapture`.
#[cfg(all(test, unix))]
mod real_tool_tests {
    use super::*;
    use crate::report_update::find::{Places, Setting};

    const JOURNAL: &str = "2026-01-05 Opening\n    assets:bank    $1,000.00\n    equity:opening\n\n2026-01-09 Tea shop\n    expenses:tea    $12.50\n    assets:bank\n";

    fn report(block: &str) -> String {
        format!(
            "---\ntitle: Invented\ntype: report\njournal: invented.journal\n---\n\n# Invented\n\n```ledgeline-report\n{block}\n```\n"
        )
    }

    #[test]
    #[ignore = "needs ledgeline-reporter and hledger installed"]
    fn updated_unchanged_and_failing_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".mbr")).unwrap();
        std::fs::write(root.join("invented.journal"), JOURNAL).unwrap();
        let places = Places::from_env(&root, Setting::Unset);
        let found = places.find();
        let tool = found.tool().expect("ledgeline-reporter is not installed");
        let path = places.path_for_tool();
        println!("tool: {}", tool.display());
        let update = |name: &str, block: &str| {
            let note = root.join(name);
            if !note.exists() {
                std::fs::write(&note, report(block)).unwrap();
            }
            let started = Instant::now();
            let ran = update_note(
                Invocation {
                    tool,
                    note: &note,
                    path: path.as_ref(),
                },
                TIME_LIMIT,
            );
            println!("{name}: {ran:?} in {:?}", started.elapsed());
            ran
        };
        let good = "bal expenses";
        assert_eq!(update("good.md", good), Ran::Updated);
        assert_eq!(update("good.md", good), Ran::Unchanged);
        let bad = update("bad.md", "bal expenses --no-such-option");
        assert!(matches!(bad, Ran::BlocksFailed { .. }), "{bad:?}");
        std::fs::write(root.join("plain.md"), "# Not a report\n").unwrap();
        assert!(matches!(update("plain.md", ""), Ran::Failed(_)));
    }
}

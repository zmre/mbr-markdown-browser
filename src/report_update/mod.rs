//! "Update charts and tables": running `ledgeline-reporter embed` on the
//! report the reader is looking at, when they press the button
//! (`components/src/mbr-report.ts`).
//!
//! This is the only place mbr starts another program. mbr needs none, and
//! nothing here runs at startup beyond looking for the tool. It exists only in
//! mbr's own window (`gui` feature, and inert until `browser::launch_browser`
//! ran): no HTTP endpoint leads here, so `mbr -s`, static builds, QuickLook,
//! the iOS app and host applications cannot be made to start it.
//!
//! **Why it asks.** A report names the ledger it reads, and may name any file
//! the reader's account can read; the tool then copies that data into the note.
//! A page can post the request without a click, because mbr runs the scripts a
//! note contains. So the first run in a repository waits for **Allow** in a
//! system dialog, which no script can press, naming the folder from mbr's own
//! state. See `docs/features/report-updates.md`.
//!
//! | Module      | What                                                          |
//! |-------------|---------------------------------------------------------------|
//! | [`request`] | The page's message and which note it may name                 |
//! | [`find`]    | Where the tool is                                             |
//! | [`approve`] | Which folders the reader allowed, kept in the global config   |
//! | [`run`]     | One bounded run of the tool, and what its output means        |
//! | [`flow`]    | The steps in order, and one-at-a-time bookkeeping (no window) |
//! | [`window`]  | The thread, dialogs and events that connect it to `browser`   |

pub mod approve;
pub mod find;
pub mod flow;
pub mod request;
pub mod run;
pub mod window;

/// The tool's file name, without an extension.
pub const TOOL: &str = "ledgeline-reporter";

/// The table of the user's global `config.toml` this reads and writes.
pub use mbr_core::config::LEDGELINE_REPORTER_TABLE;

/// `path` in that table, overridden for one launch. A path, or `off`.
pub const TOOL_ENV: &str = "MBR_LEDGELINE_REPORTER";

/// Tells the button its run is over and the page stays: `finish()` of
/// `components/src/mbr-report.ts`, whose test pins this spelling.
pub const FINISH_SCRIPT: &str = "(()=>{const e=document.querySelector('mbr-report');\
    if(e&&typeof e.finish==='function')e.finish();})()";

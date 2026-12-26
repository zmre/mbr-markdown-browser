//! What a page may ask for: one note of the open repository, by its
//! repository-relative path.

use std::path::PathBuf;

use mbr_core::repo::{Repo, is_markdown_extension};
use mbr_core::vault::VaultPath;

use crate::external_open::{SiteOrigin, resolve_reveal_target, vault_path_after};

/// The message `components/src/mbr-report.ts` posts, followed by the note's
/// repository-relative path. The two strings must change together.
pub const IPC_UPDATE_REPORT_PREFIX: &str = "mbr:update-report:";

/// Validates an update request, returning the note it names.
///
/// `sender` is the address of the page (on macOS, of the frame) that posted
/// it, as wry reports it: only a page of this window's own server may ask, not
/// an embedded player or a site the window was navigated to. The path is
/// checked lexically here and against the repository by [`resolve_note`].
///
/// Inert (`None`) unless `gui_active`: a server process must never start a
/// program because a page asked.
pub fn parse_request(
    gui_active: bool,
    site: &SiteOrigin,
    sender: &str,
    payload: &str,
) -> Option<VaultPath> {
    if !gui_active || !payload.starts_with(IPC_UPDATE_REPORT_PREFIX) {
        return None;
    }
    if !site.is_own_page(sender) {
        tracing::debug!("Ignoring a report update asked for by another site");
        return None;
    }
    vault_path_after(IPC_UPDATE_REPORT_PREFIX, payload)
}

/// The note on disk a request names: its canonical path, also the key of the
/// server's write lock. `None` when mbr would not edit it: outside the
/// repository, hidden, missing, not a file (the reveal button's rules,
/// [`resolve_reveal_target`]), in a read-only folder, or not markdown.
pub fn resolve_note(repo: &Repo, extensions: &[String], path: &VaultPath) -> Option<PathBuf> {
    let vault = repo.vault();
    resolve_reveal_target(vault.as_ref(), repo.exempt_hidden_dirs(), path)?;
    let canonical = vault.canonicalize(path).ok()?;
    if vault.is_read_only(path) || vault.is_read_only(&canonical) {
        return None;
    }
    let note = vault.local_path(&canonical)?;
    let extension = note.extension()?.to_str()?;
    is_markdown_extension(extension, extensions).then_some(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    const PAGE: &str = "http://127.0.0.1:5220/books/july/";

    fn parse(sender: &str, payload: &str) -> Option<VaultPath> {
        parse_request(true, &SiteOrigin::new(PAGE), sender, payload)
    }

    #[test]
    fn a_page_of_this_server_may_name_a_note() {
        let path = parse(PAGE, "mbr:update-report:books/july.md").unwrap();
        assert_eq!(path.as_str(), "books/july.md");
        assert!(parse(&format!("{PAGE}#totals"), "mbr:update-report:a.md").is_some());
    }

    #[test]
    fn nothing_is_accepted_without_an_app_window() {
        let site = SiteOrigin::new(PAGE);
        assert!(parse_request(false, &site, PAGE, "mbr:update-report:a.md").is_none());
    }

    #[test]
    fn other_sites_and_frames_may_not_ask() {
        for sender in [
            "https://www.youtube.com/embed/x",
            "http://127.0.0.1:52200/",
            "http://127.0.0.1:5220@evil.example/",
            "http://localhost:5220/",
            "about:blank",
            "about:srcdoc",
            "data:text/html,x",
            "",
        ] {
            assert!(
                parse(sender, "mbr:update-report:a.md").is_none(),
                "{sender}"
            );
        }
        // A window with no server yet has no pages of its own.
        let none = SiteOrigin::new("about:blank");
        assert!(parse_request(true, &none, "about:blank", "mbr:update-report:a.md").is_none());
    }

    #[test]
    fn paths_that_leave_the_repository_are_refused() {
        let long = format!("mbr:update-report:{}.md", "a".repeat(5000));
        for payload in [
            "mbr:update-report:",
            "mbr:update-report:.",
            "mbr:update-report:../a.md",
            "mbr:update-report:x/../../a.md",
            "mbr:update-report:/etc/hosts.md",
            "mbr:update-report:C:\\a.md",
            "mbr:update-report:a\n.md",
            "mbr:update-reports:a.md",
            "mbr:reveal:a.md",
            long.as_str(),
        ] {
            assert!(parse(PAGE, payload).is_none(), "{payload:?}");
        }
    }

    /// A repository under a temp folder, scanned enough to resolve paths.
    fn repo(root: &std::path::Path) -> Repo {
        let config = Config {
            root_dir: root.to_path_buf(),
            ..Config::default()
        };
        Repo::init_from_config(&config)
    }

    fn resolve(root: &std::path::Path, path: &str) -> Option<PathBuf> {
        resolve_note(
            &repo(root),
            &Config::default().markdown_extensions,
            &VaultPath::new(path).unwrap(),
        )
    }

    #[test]
    fn only_visible_markdown_files_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("books/.drafts")).unwrap();
        std::fs::create_dir_all(root.join("folder.md")).unwrap();
        for file in ["books/july.md", "books/.drafts/x.md", ".hidden.md", "a.txt"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        assert_eq!(
            resolve(&root, "books/july.md"),
            Some(root.join("books/july.md"))
        );
        for refused in [
            "books/.drafts/x.md",
            ".hidden.md",
            "a.txt",
            "folder.md",
            "books",
            "missing.md",
        ] {
            assert_eq!(resolve(&root, refused), None, "{refused}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_out_and_read_only_mounts_are_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("elsewhere");
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(outside.join("theirs.md"), "x").unwrap();
        std::fs::write(root.join("notes.txt"), "x").unwrap();
        std::fs::write(root.join("real.md"), "x").unwrap();
        symlink(&outside, root.join("mount")).unwrap();
        symlink(outside.join("theirs.md"), root.join("file-link.md")).unwrap();
        symlink(root.join("notes.txt"), root.join("disguised.md")).unwrap();
        symlink(root.join("real.md"), root.join("alias.md")).unwrap();

        let repo = repo(&root);
        let mounted = VaultPath::new("mount/theirs.md").unwrap();
        // mbr shows it (the mount is accepted), and still will not update it.
        assert!(resolve_reveal_target(repo.vault().as_ref(), &[], &mounted).is_some());
        assert_eq!(resolve(&root, "mount/theirs.md"), None);
        assert_eq!(resolve(&root, "file-link.md"), None);
        assert_eq!(resolve(&root, "disguised.md"), None, "judged by the target");
        assert_eq!(
            resolve(&root, "alias.md"),
            Some(root.canonicalize().unwrap().join("real.md"))
        );
    }
}

//! Windows only: embeds the application icon (`windows/mbr.ico`, see
//! `scripts/gen-windows-icon.sh`) and the version information Explorer shows
//! (Properties → Details, Task Manager's name) into `mbr.exe`.
//!
//! Everywhere else this does nothing: `embed-resource` is a build dependency
//! of Windows hosts only (Cargo.toml), and every Windows build of mbr runs on
//! a Windows host.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources::embed();
    }
}

#[cfg(windows)]
mod windows_resources {
    use std::env;
    use std::fmt::Write as _;
    use std::path::PathBuf;

    /// Writes `mbr.rc` into `OUT_DIR`, with the icon's absolute path and the
    /// package version baked in (generated rather than checked in, so no
    /// string macro has to survive rc.exe's command-line parsing), then
    /// compiles it and links it into the `mbr` binary only.
    pub fn embed() {
        let manifest_dir =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let icon = manifest_dir.join("windows").join("mbr.ico");
        println!("cargo:rerun-if-changed={}", icon.display());

        let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
        let number = |name: &str| -> u16 {
            env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        };
        let (major, minor, patch) = (
            number("CARGO_PKG_VERSION_MAJOR"),
            number("CARGO_PKG_VERSION_MINOR"),
            number("CARGO_PKG_VERSION_PATCH"),
        );

        let mut rc = String::new();
        // `1`: the first icon, which Explorer shows for the executable.
        let _ = writeln!(rc, "1 ICON \"{}\"", rc_string(&icon.to_string_lossy()));
        // VERSIONINFO with winver.h's values written out (no #include, so no
        // SDK include path is needed): VOS_NT_WINDOWS32, VFT_APP.
        let _ = write!(
            rc,
            r#"1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "mbr markdown browser"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "mbr"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "mbr.exe"
      VALUE "ProductName", "mbr"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
            version = rc_string(&version),
        );

        let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("mbr.rc");
        std::fs::write(&out, rc).expect("write mbr.rc");
        // Required, not optional: a release without its icon is a bug.
        embed_resource::compile_for(&out, ["mbr"], embed_resource::NONE)
            .manifest_required()
            .unwrap_or_else(|e| panic!("could not embed mbr.exe's resources: {e}"));
    }

    /// A string literal's contents for a resource script: backslashes
    /// doubled. (A path or a Cargo version holds no `"`.)
    fn rc_string(s: &str) -> String {
        s.replace('\\', "\\\\")
    }
}

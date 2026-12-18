//! Where the app keeps its files on disk. One definition of the
//! `ProjectDirs` identity, shared by the CLI and the desktop app so the two
//! can never drift into different data, cache or config directories.

/// The project directories both apps use (data dir for the ingest ledger,
/// cache dir for thumbnails, config dir for preferences). `None` when the
/// platform has no home directory to anchor them to.
pub fn project_dirs() -> Option<directories::ProjectDirs> {
    directories::ProjectDirs::from("dev", "mccal", "Apature")
}

/// Write a file only its owner can read (0600 on Unix). The app's own
/// state files hold delivery hosts and user names, folder paths, caption
/// history and the log of what was sent where; the default umask would
/// leave them readable by every other account on the Mac. An existing
/// file is tightened too, so state written by an older build does not
/// stay world-readable.
pub fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    tighten_private(path);
    f.write_all(bytes)
}

/// Open a file for appending, owner-only (0600 on Unix), tightening an
/// existing file the same way [`write_private`] does. For the log.
pub fn open_private_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path)?;
    tighten_private(path);
    Ok(f)
}

/// Make an existing file owner-only (0600 on Unix), best effort. For
/// copies and renames of state files — prefs backups, the damaged-prefs
/// copy, the rotated log — which would otherwise keep the wider
/// permissions an older build left on the original.
pub fn tighten_private(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn private_files_are_owner_only_even_when_they_existed_wider() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let p = dir.path().join("prefs.json.tmp");
        write_private(&p, b"{}").unwrap();
        assert_eq!(mode(&p), 0o600);
        assert_eq!(std::fs::read(&p).unwrap(), b"{}");

        // A file an older build left world-readable is tightened on rewrite.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&p, b"[]").unwrap();
        assert_eq!(mode(&p), 0o600);

        let log = dir.path().join("apature.log");
        std::fs::write(&log, b"old\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut f = open_private_append(&log).unwrap();
        f.write_all(b"new\n").unwrap();
        drop(f);
        assert_eq!(mode(&log), 0o600);
        assert_eq!(std::fs::read(&log).unwrap(), b"old\nnew\n");

        // A backup copy of a wider file is tightened in place.
        let bak = dir.path().join("prefs.json.bak-v1");
        std::fs::copy(&p, &bak).unwrap();
        std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o644)).unwrap();
        tighten_private(&bak);
        assert_eq!(mode(&bak), 0o600);
    }
}

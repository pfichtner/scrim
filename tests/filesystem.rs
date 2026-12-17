use scrim::filter::Filter;
use scrim::mount::{self, MountContext};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

struct Mounted {
    _source: tempfile::TempDir,
    _mountpoint: tempfile::TempDir,
    mountpoint: PathBuf,
    source: PathBuf,
    handle: Option<thread::JoinHandle<scrim::errors::Result<()>>>,
}

impl Mounted {
    fn new(patterns: Vec<&str>, allow_symlinks: bool) -> Self {
        let filter = Filter::new(patterns.into_iter().map(str::to_string).collect(), true).unwrap();
        Self::with_filter(filter, allow_symlinks)
    }

    fn new_read_only(
        patterns: Vec<&str>,
        read_only_patterns: Vec<&str>,
        allow_symlinks: bool,
    ) -> Self {
        let filter = Filter::new(patterns.into_iter().map(str::to_string).collect(), true)
            .unwrap()
            .with_read_only(
                read_only_patterns.into_iter().map(str::to_string).collect(),
                true,
            )
            .unwrap();
        Self::with_filter(filter, allow_symlinks)
    }

    fn with_filter(filter: Filter, allow_symlinks: bool) -> Self {
        let source = tempfile::tempdir().unwrap();
        let mountpoint = tempfile::tempdir().unwrap();
        let ctx = MountContext {
            source: source.path().to_path_buf(),
            mountpoint: mountpoint.path().to_path_buf(),
            filter,
            read_only: false,
            allow_symlinks,
            preserve_permissions: true,
        };
        let mp = mountpoint.path().to_path_buf();
        let handle = thread::spawn(move || mount::mount(ctx));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if mount::is_mounted(&mp) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(mount::is_mounted(&mp), "mount did not become ready");
        Self {
            source: source.path().to_path_buf(),
            mountpoint: mp,
            _source: source,
            _mountpoint: mountpoint,
            handle: Some(handle),
        }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.mountpoint.join(rel)
    }
    fn src(&self, rel: &str) -> PathBuf {
        self.source.join(rel)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if mount::is_mounted(&self.mountpoint) {
            let _ = mount::unmount(&self.mountpoint);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn fuse_tests_enabled() -> bool {
    if std::env::var("SCRIM_TEST_FUSE").as_deref() != Ok("1") {
        return false;
    }
    // Explicitly requested: missing prerequisites must fail, not silently
    // skip and pass without running any mount test.
    let has_fuse = Path::new("/dev/fuse").exists();
    let is_root = unsafe { libc::geteuid() } == 0;
    assert!(
        has_fuse && is_root,
        "SCRIM_TEST_FUSE=1 requires /dev/fuse and root (euid 0); \
         got /dev/fuse present: {has_fuse}, euid 0: {is_root}"
    );
    true
}

#[test]
fn list_visible_files_omits_excluded() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env", ".env.*", ".git/"], false);
    fs::write(m.src("app.py"), "ok").unwrap();
    fs::write(m.src(".env"), "SECRET=1").unwrap();
    fs::write(m.src(".env.local"), "SECRET=2").unwrap();
    fs::create_dir(m.src(".git")).unwrap();
    fs::write(m.src(".git/config"), "x").unwrap();

    let mut names: Vec<_> = fs::read_dir(&m.mountpoint)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert!(names.contains(&"app.py".to_string()));
    assert!(!names.iter().any(|n| n.starts_with(".env")));
    assert!(!names.contains(&".git".to_string()));
}

#[test]
fn read_write_visible_and_write_through() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::write(m.src("app.py"), "one").unwrap();

    assert_eq!(fs::read_to_string(m.p("app.py")).unwrap(), "one");
    fs::write(m.p("app.py"), "two").unwrap();
    assert_eq!(fs::read_to_string(m.src("app.py")).unwrap(), "two");
    fs::write(m.p("new.txt"), "created").unwrap();
    assert_eq!(fs::read_to_string(m.src("new.txt")).unwrap(), "created");
    fs::remove_file(m.p("new.txt")).unwrap();
    assert!(!m.src("new.txt").exists());
}

#[test]
fn excluded_files_return_enoent() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env", ".env.*", "*.key", "**/secrets/**"], false);
    fs::write(m.src(".env"), "SECRET").unwrap();
    fs::write(m.src(".env.production"), "SECRET").unwrap();
    fs::write(m.src("private.key"), "SECRET").unwrap();
    fs::create_dir_all(m.src("config/secrets")).unwrap();
    fs::write(m.src("config/secrets/cred.json"), "SECRET").unwrap();

    for path in [
        ".env",
        ".env.production",
        "private.key",
        "config/secrets/cred.json",
    ] {
        let err = fs::read(m.p(path)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "read {path}");
        let err = fs::metadata(m.p(path)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "stat {path}");
    }
    let err = fs::read_dir(m.p("config/secrets")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn rename_to_excluded_name_rejected() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::write(m.src("visible.txt"), "ok").unwrap();
    let err = fs::rename(m.p("visible.txt"), m.p(".env")).unwrap_err();
    assert!(
        err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(libc::EACCES)
    );
    assert_eq!(fs::read_to_string(m.src("visible.txt")).unwrap(), "ok");
    assert!(!m.src(".env").exists());
}

#[test]
fn mkdir_rmdir_visible() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::create_dir(m.p("subdir")).unwrap();
    assert!(m.src("subdir").is_dir());
    fs::remove_dir(m.p("subdir")).unwrap();
    assert!(!m.src("subdir").exists());
}

#[test]
fn symlink_to_excluded_is_not_exposed() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], true);
    fs::write(m.src(".env"), "SECRET").unwrap();
    fs::write(m.src("visible.txt"), "ok").unwrap();
    symlink(".env", m.src("config.json")).unwrap();

    let err = fs::read(m.p("config.json")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(!fs::read_dir(&m.mountpoint)
        .unwrap()
        .any(|e| e.unwrap().file_name() == "config.json"));
    assert_eq!(fs::read_to_string(m.p("visible.txt")).unwrap(), "ok");
}

#[test]
fn symlink_escaping_source_is_not_exposed() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(Vec::<&str>::new(), true);
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("secret.txt");
    fs::write(&outside_file, "SECRET").unwrap();
    symlink(&outside_file, m.src("escape")).unwrap();

    let err = fs::read(m.p("escape")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn guessed_filename_access_denied() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env", "private.key"], false);
    fs::write(m.src(".env"), "SECRET").unwrap();
    fs::write(m.src("private.key"), "SECRET").unwrap();
    assert_eq!(
        fs::read(m.p(".env")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::File::open(m.p("private.key")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn rename_excluded_to_visible_rejected() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::write(m.src(".env"), "SECRET").unwrap();
    let err = fs::rename(m.p(".env"), m.p("visible.txt")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert_eq!(fs::read_to_string(m.src(".env")).unwrap(), "SECRET");
    assert!(!m.src("visible.txt").exists());
}

#[test]
fn hard_link_to_excluded_destination_rejected() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::write(m.src("visible.txt"), "ok").unwrap();
    let err = fs::hard_link(m.p("visible.txt"), m.p(".env")).unwrap_err();
    assert!(
        err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(libc::EACCES)
    );
    assert!(!m.src(".env").exists());
}

#[test]
fn hard_link_visible_file_succeeds() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new(vec![".env"], false);
    fs::write(m.src("a.txt"), "ok").unwrap();
    fs::hard_link(m.p("a.txt"), m.p("b.txt")).unwrap();
    assert_eq!(fs::read_to_string(m.src("b.txt")).unwrap(), "ok");
    assert_eq!(fs::read_to_string(m.p("b.txt")).unwrap(), "ok");
}

#[test]
fn read_only_pattern_allows_read_blocks_write() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new_read_only(
        Vec::<&str>::new(),
        vec!["frozen.txt", "**/frozen/**"],
        false,
    );
    fs::write(m.src("frozen.txt"), "original").unwrap();
    fs::write(m.src("mutable.txt"), "one").unwrap();
    fs::create_dir_all(m.src("frozen")).unwrap();
    fs::write(m.src("frozen/data.bin"), "secret").unwrap();

    // A read-only path stays visible and readable through the mount.
    assert_eq!(fs::read_to_string(m.p("frozen.txt")).unwrap(), "original");
    assert_eq!(
        fs::read_to_string(m.p("frozen/data.bin")).unwrap(),
        "secret"
    );

    // Content writes are rejected with EROFS and the source is untouched.
    let err = fs::write(m.p("frozen.txt"), "tampered").unwrap_err();
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EROFS),
        "write to read-only path should be EROFS"
    );
    assert_eq!(fs::read_to_string(m.src("frozen.txt")).unwrap(), "original");

    // Creating or deleting inside a read-only tree is also rejected.
    assert!(fs::create_dir(m.p("frozen/newdir")).is_err());
    assert!(fs::write(m.p("frozen/new.bin"), "x").is_err());
    let err = fs::remove_file(m.p("frozen/data.bin")).unwrap_err();
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EROFS),
        "unlink in read-only dir"
    );
    assert!(m.src("frozen/data.bin").exists());

    // A path that is not read-only stays writable.
    fs::write(m.p("mutable.txt"), "two").unwrap();
    assert_eq!(fs::read_to_string(m.src("mutable.txt")).unwrap(), "two");
}

#[test]
fn rename_out_of_read_only_tree_rejected() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new_read_only(Vec::<&str>::new(), vec!["frozen/**"], false);
    fs::create_dir_all(m.src("frozen")).unwrap();
    fs::write(m.src("frozen/data.bin"), "secret").unwrap();

    // Moving the protected tree out of the protected area would make its
    // descendants writable, so the rename is rejected and the source is intact.
    let err = fs::rename(m.p("frozen"), m.p("live")).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS));
    assert!(m.src("frozen/data.bin").exists());
    assert!(!m.src("live").exists());
}

#[test]
fn write_through_symlink_to_protected_target_rejected() {
    if !fuse_tests_enabled() {
        return;
    }
    let m = Mounted::new_read_only(Vec::<&str>::new(), vec!["frozen/**"], true);
    fs::create_dir_all(m.src("frozen")).unwrap();
    fs::write(m.src("frozen/data.bin"), "secret").unwrap();
    // An unprotected link name pointing at a protected target.
    symlink("frozen/data.bin", m.src("link")).unwrap();

    // Reading through the link works...
    assert_eq!(fs::read_to_string(m.p("link")).unwrap(), "secret");
    // ...but writing through it is rejected and the target is untouched.
    let err = fs::write(m.p("link"), "tampered").unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS));
    assert_eq!(
        fs::read_to_string(m.src("frozen/data.bin")).unwrap(),
        "secret"
    );
}

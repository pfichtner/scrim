//! Full-integration test against the built `scrim` binary (`CARGO_BIN_EXE_scrim`),
//! unlike `tests/filesystem.rs`, which mounts in-process via the library.
//! Exercises the real CLI: `validate`/`config show`, spawning `scrim mount`,
//! filtered reads/writes/write-through through the mountpoint, `healthcheck`,
//! and teardown via both `scrim unmount` and SIGTERM.
//!
//! The non-mount checks run anywhere. The mount checks need the same gate as
//! `tests/filesystem.rs` (`SCRIM_TEST_FUSE=1`, `/dev/fuse`, root — the
//! root-owned FUSE mount is only readable by its owner) and otherwise skip,
//! except that `SCRIM_TEST_FUSE=1` without `/dev/fuse`/root fails instead of
//! skipping:
//!   sudo env PATH="$HOME/.cargo/bin:$PATH" CARGO_HOME="$HOME/.cargo" RUSTUP_HOME="$HOME/.rustup" SCRIM_TEST_FUSE=1 cargo test --locked --test binary_e2e

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use scrim::errors::{EXIT_CONFIG, EXIT_GENERAL, EXIT_UNHEALTHY};

const BIN: &str = env!("CARGO_BIN_EXE_scrim");
const TIMEOUT: Duration = Duration::from_secs(15);

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn fuse_tests_enabled() -> bool {
    // ponytail: copied from tests/filesystem.rs; integration tests are
    // separate crates, so there is no shared test helper module to reuse.
    if std::env::var("SCRIM_TEST_FUSE").as_deref() != Ok("1") {
        return false;
    }
    // Explicitly requested (e.g. CI): missing prerequisites must fail, not
    // silently skip and let the step pass without running any mount test.
    let has_fuse = Path::new("/dev/fuse").exists();
    let is_root = unsafe { libc::geteuid() } == 0;
    assert!(
        has_fuse && is_root,
        "SCRIM_TEST_FUSE=1 requires /dev/fuse and root (euid 0); \
         got /dev/fuse present: {has_fuse}, euid 0: {is_root}"
    );
    true
}

fn write_config(path: &Path, source: &Path, mountpoint: &Path) {
    // Quote via serde_yaml: a tempdir path containing e.g. ": " would
    // otherwise make the unquoted scalar invalid YAML.
    let yaml_scalar = |p: &Path| {
        serde_yaml::to_string(&p.display().to_string())
            .unwrap()
            .trim_end_matches('\n')
            .to_string()
    };
    let lines: Vec<String> = vec![
        "filesystem:".to_string(),
        format!("  source: {}", yaml_scalar(source)),
        format!("  mountpoint: {}", yaml_scalar(mountpoint)),
        "  read_only: false".to_string(),
        "  allow_symlinks: false".to_string(),
        "  preserve_permissions: true".to_string(),
        "filter:".to_string(),
        "  patterns:".to_string(),
        "    - \".env\"".to_string(),
        "    - \".env.*\"".to_string(),
        "    - \"*.key\"".to_string(),
        "    - \".git/\"".to_string(),
        "    - \"**/secrets/**\"".to_string(),
        "  case_sensitive: true".to_string(),
        "  hide_excluded_files: true".to_string(),
        "logging:".to_string(),
        "  level: info".to_string(),
    ];
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

struct BinaryMount {
    _source_dir: tempfile::TempDir,
    _mountpoint_dir: tempfile::TempDir,
    _work_dir: tempfile::TempDir,
    source: PathBuf,
    mountpoint: PathBuf,
    log: PathBuf,
    child: Option<Child>,
}

impl BinaryMount {
    fn spawn(populate: impl FnOnce(&Path)) -> Self {
        let source_dir = tempfile::tempdir().unwrap();
        let mountpoint_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        populate(source_dir.path());

        let config = work_dir.path().join("config.yaml");
        write_config(&config, source_dir.path(), mountpoint_dir.path());
        let log = work_dir.path().join("scrim.log");
        let log_file = fs::File::create(&log).unwrap();
        let child = Command::new(BIN)
            .arg("mount")
            .arg("--source")
            .arg(source_dir.path())
            .arg("--mountpoint")
            .arg(mountpoint_dir.path())
            .arg("--config")
            .arg(&config)
            .stdout(Stdio::from(log_file.try_clone().unwrap()))
            .stderr(Stdio::from(log_file))
            .spawn()
            .unwrap();

        let mut m = Self {
            source: source_dir.path().to_path_buf(),
            mountpoint: mountpoint_dir.path().to_path_buf(),
            log,
            child: Some(child),
            _source_dir: source_dir,
            _mountpoint_dir: mountpoint_dir,
            _work_dir: work_dir,
        };
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if m.healthcheck().status.success() {
                return m;
            }
            if let Some(status) = m.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("scrim mount exited early with {status}: {}", m.read_log());
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "scrim mount not healthy within {TIMEOUT:?}: {}",
            m.read_log()
        );
    }

    fn read_log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.mountpoint.join(rel)
    }

    fn src(&self, rel: &str) -> PathBuf {
        self.source.join(rel)
    }

    fn healthcheck(&self) -> Output {
        run(&[
            "healthcheck",
            "--mountpoint",
            self.mountpoint.to_str().unwrap(),
        ])
    }

    fn wait_child(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop_via_unmount(&mut self) {
        let out = run(&["unmount", "--mountpoint", self.mountpoint.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "scrim unmount failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut child = self.child.take().unwrap();
        match Self::wait_child(&mut child, TIMEOUT) {
            Some(status) => assert!(status.success(), "scrim mount exited with {status}"),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "scrim mount still running after unmount: {}",
                    self.read_log()
                );
            }
        }
    }

    fn wait_for_signal_handler_ready(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if self.read_log().contains("signal handlers ready") {
                return;
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "scrim mount exited with {status} before signal handlers ready: {}",
                    self.read_log()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "signal handlers not ready within {TIMEOUT:?}: {}",
            self.read_log()
        );
    }

    fn stop_via_sigterm(&mut self) {
        // Wait for handler registration before taking the child, so a panic
        // here still reaches Drop cleanup with the child attached.
        self.wait_for_signal_handler_ready();
        let pid = self.child.as_ref().unwrap().id();
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
        match Self::wait_child(self.child.as_mut().unwrap(), TIMEOUT) {
            Some(status) if status.success() => {
                // Clean exit alone does not prove the mount was detached;
                // assert before take() so Drop can unmount a stale mount.
                assert_eq!(
                    self.healthcheck().status.code(),
                    Some(i32::from(EXIT_UNHEALTHY)),
                    "healthcheck after SIGTERM: mount still attached after clean exit"
                );
                self.child.take();
            }
            Some(status) => {
                panic!(
                    "scrim mount exited with {status} on SIGTERM: {}",
                    self.read_log()
                );
            }
            None => {
                let child = self.child.as_mut().unwrap();
                let _ = child.kill();
                let _ = child.wait();
                panic!("scrim mount ignored SIGTERM: {}", self.read_log());
            }
        }
    }
}

impl Drop for BinaryMount {
    fn drop(&mut self) {
        // Best-effort cleanup on panic paths; the explicit stop_* methods
        // above assert the clean paths.
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let _ = run(&["unmount", "--mountpoint", self.mountpoint.to_str().unwrap()]);
        if Self::wait_child(child, Duration::from_secs(2)).is_none() {
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            if Self::wait_child(child, Duration::from_secs(2)).is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[test]
fn write_config_quotes_yaml_significant_paths() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    let source = Path::new("/tmp/with: colon space/#hash/'quote");
    let mountpoint = Path::new("/tmp/with \"dq\" and [brackets]: tail");
    write_config(&config, source, mountpoint);
    let loaded = scrim::config::Config::load(&config).unwrap();
    assert_eq!(loaded.filesystem.source.as_path(), source);
    assert_eq!(loaded.filesystem.mountpoint.as_path(), mountpoint);
}

#[test]
fn cli_validate_config_show_and_negative_paths() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.yaml");
    write_config(&config, Path::new("/source"), Path::new("/filtered/target"));
    let config = config.to_str().unwrap();

    let out = run(&["validate", "--config", config]);
    assert_eq!(out.status.code(), Some(0), "validate valid config");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Configuration is valid"));

    let missing = dir.path().join("missing.yaml");
    let out = run(&["validate", "--config", missing.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(i32::from(EXIT_CONFIG)),
        "validate missing config"
    );

    let out = run(&["config", "show", "--config", config]);
    assert_eq!(out.status.code(), Some(0), "config show");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains(".env") && shown.contains("*.key"),
        "config show: {shown}"
    );

    let out = run(&["healthcheck", "--mountpoint", dir.path().to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(i32::from(EXIT_UNHEALTHY)),
        "healthcheck unmounted"
    );

    let out = run(&["unmount", "--mountpoint", dir.path().to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(i32::from(EXIT_GENERAL)),
        "unmount not mounted"
    );
}

#[test]
fn built_binary_mount_filters_and_writes_through() {
    if !fuse_tests_enabled() {
        return;
    }
    let mut m = BinaryMount::spawn(|src| {
        fs::write(src.join("app.py"), "visible\n").unwrap();
        fs::write(src.join(".env"), "SECRET").unwrap();
        fs::write(src.join(".env.local"), "SECRET").unwrap();
        fs::write(src.join("private.key"), "SECRET").unwrap();
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".git/config"), "x").unwrap();
        fs::create_dir_all(src.join("config/secrets")).unwrap();
        fs::write(src.join("config/secrets/cred.json"), "SECRET").unwrap();
        fs::write(src.join("config/database.json"), "nested-visible").unwrap();
    });

    assert_eq!(
        m.healthcheck().status.code(),
        Some(0),
        "healthcheck while mounted"
    );

    let names: Vec<String> = fs::read_dir(&m.mountpoint)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    for present in ["app.py", "config"] {
        assert!(
            names.iter().any(|n| n == present),
            "listing missing {present}: {names:?}"
        );
    }
    for absent in [".env", ".env.local", "private.key", ".git"] {
        assert!(
            !names.iter().any(|n| n == absent),
            "listing exposes {absent}: {names:?}"
        );
    }

    assert_eq!(fs::read_to_string(m.p("app.py")).unwrap(), "visible\n");
    assert_eq!(
        fs::read_to_string(m.p("config/database.json")).unwrap(),
        "nested-visible"
    );

    for path in [
        ".env",
        ".env.local",
        "private.key",
        "config/secrets/cred.json",
    ] {
        assert_eq!(
            fs::read(m.p(path)).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "read {path}"
        );
        assert_eq!(
            fs::metadata(m.p(path)).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "stat {path}"
        );
    }
    assert_eq!(
        fs::read_dir(m.p("config/secrets")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    // Write-through in both directions, plus create/delete/mkdir through the mount.
    fs::write(m.p("new.txt"), "created").unwrap();
    assert_eq!(fs::read_to_string(m.src("new.txt")).unwrap(), "created");
    fs::write(m.p("app.py"), "modified").unwrap();
    assert_eq!(fs::read_to_string(m.src("app.py")).unwrap(), "modified");
    fs::write(m.src("host.txt"), "from-host").unwrap();
    assert_eq!(fs::read_to_string(m.p("host.txt")).unwrap(), "from-host");
    fs::remove_file(m.p("new.txt")).unwrap();
    assert!(!m.src("new.txt").exists());
    fs::create_dir(m.p("subdir")).unwrap();
    assert!(m.src("subdir").is_dir());
    fs::remove_dir(m.p("subdir")).unwrap();
    assert!(!m.src("subdir").exists());

    // Exclusions also apply to writes/renames through the mount.
    assert!(
        fs::write(m.p("evil.key"), "x").is_err(),
        "creating excluded name must fail"
    );
    assert!(!m.src("evil.key").exists());
    assert!(
        fs::rename(m.p("app.py"), m.p(".env")).is_err(),
        "rename to excluded must fail"
    );
    assert_eq!(fs::read_to_string(m.src("app.py")).unwrap(), "modified");
    assert_eq!(
        fs::rename(m.p(".env"), m.p("visible.txt"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound,
        "rename excluded to visible"
    );
    assert_eq!(fs::read_to_string(m.src(".env")).unwrap(), "SECRET");

    m.stop_via_unmount();

    let out = run(&[
        "healthcheck",
        "--mountpoint",
        m.mountpoint.to_str().unwrap(),
    ]);
    assert_eq!(
        out.status.code(),
        Some(i32::from(EXIT_UNHEALTHY)),
        "healthcheck after unmount"
    );
}

#[test]
fn built_binary_mount_exits_cleanly_on_sigterm() {
    if !fuse_tests_enabled() {
        return;
    }
    let mut m = BinaryMount::spawn(|src| {
        fs::write(src.join("app.py"), "visible\n").unwrap();
    });
    assert_eq!(fs::read_to_string(m.p("app.py")).unwrap(), "visible\n");
    m.stop_via_sigterm();
}

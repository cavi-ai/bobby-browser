use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const CRATE_DIR: &str = "crates/workflow-journal";
const SOURCE: &str = "crates/workflow-journal/src/lib.rs";

struct Fixture {
    dir: TempDir,
    build_script: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let build_script = dir
            .path()
            .join(format!("build-script{}", std::env::consts::EXE_SUFFIX));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        run(Command::new(rustc)
            .args(["--edition=2024", "build.rs", "-o"])
            .arg(&build_script)
            .current_dir(env!("CARGO_MANIFEST_DIR")));
        let fixture = Self { dir, build_script };
        fs::create_dir(fixture.root().join("out")).unwrap();
        fixture.git(&["init", "-q"]);
        fixture
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) -> String {
        run(isolated_command("git", self.root())
            .args([
                "-c",
                "user.name=Journal test",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args)
            .current_dir(self.root()))
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn version(&self) -> String {
        let output = run(isolated_command(&self.build_script, self.root())
            .current_dir(self.root().join(CRATE_DIR))
            .env("OUT_DIR", self.root().join("out"))
            .env("CARGO_PKG_VERSION", "1.2.3")
            .env("PROFILE", "release"));
        output
            .lines()
            .find_map(|line| line.strip_prefix("cargo:rustc-env=BOBBY_BUILD_VERSION="))
            .unwrap()
            .to_owned()
    }
}

fn isolated_command(program: impl AsRef<std::ffi::OsStr>, root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("git-config"));
    command
}

fn run(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn release_stamp_compares_the_working_sources_to_head() {
    let fixture = Fixture::new();
    fixture.write("crates/workflow-journal/Cargo.toml", "[package]\n");
    fixture.write(SOURCE, "const VALUE: u32 = 1;\n");
    fixture.git(&["add", "--", CRATE_DIR]);
    fixture.git(&["commit", "-qm", "Add journal sources"]);
    let commit = fixture.git(&["rev-parse", "--short=12", "HEAD"]);
    let version = format!("1.2.3+{}", commit.trim());
    assert_eq!(fixture.version(), version);

    fixture.write(SOURCE, "const VALUE: u32 = 2;\n");
    fixture.git(&["add", "--", SOURCE]);
    assert_eq!(fixture.version(), format!("{version}-dirty"));
    fixture.git(&["restore", "--source=HEAD", "--worktree", "--", SOURCE]);
    assert_eq!(fixture.version(), version);

    fixture.git(&["rm", "--cached", "-f", "--", SOURCE]);
    assert_eq!(fixture.version(), version);

    fixture.write("crates/workflow-journal/src/extra.rs", "");
    assert_eq!(fixture.version(), format!("{version}-dirty"));
}

#[test]
fn release_stamp_ignores_a_checkout_that_does_not_track_the_crate() {
    let fixture = Fixture::new();
    fixture.git(&["commit", "--allow-empty", "-qm", "Unrelated history"]);
    fixture.write("crates/workflow-journal/Cargo.toml", "[package]\n");
    assert_eq!(fixture.version(), "1.2.3");
}

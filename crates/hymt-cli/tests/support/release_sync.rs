use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use super::{source_root, Fixture};

const STAGED_CARGO: &str = r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$@" > "$CAPTURE"
if [[ $INSTALL_MODE == fail ]]; then exit 29; fi
root=${!#}
[[ -d $root ]]
[[ ${root%/*} == "$TMPDIR" && $TMP == "$TMPDIR" && $TEMP == "$TMPDIR" ]]
mkdir -- "$root/bin"
revision=$(git rev-parse HEAD)
if [[ $INSTALL_MODE == wrong ]]; then revision=wrong; fi
telegram_version=true
if [[ $INSTALL_MODE == no-telegram ]]; then telegram_version=false; fi
printf '#!/usr/bin/env bash\ncase "$1" in\n --version) printf "hymt 0.1.0 (git %s)\\n";;\n telegram) [[ "$2" == --help || ( "$2" == --version && %s == true ) ]];;\n *) exit 2;;\nesac\n' "$revision" "$telegram_version" > "$root/bin/hymt"
chmod 700 "$root/bin/hymt"
"#;

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn sync_main_installs_only_the_accepted_cli_and_preserves_the_old_binary_on_failure() {
    let fixture = Fixture::new().await;
    for file in [".gitignore", "justfile", "scripts/sync-main.sh"] {
        fs::copy(source_root().join(file), fixture.repo.join(file)).unwrap();
    }
    fixture
        .git(&["add", ".gitignore", "justfile", "scripts/sync-main.sh"])
        .await;
    fixture.git(&["commit", "-m", "fixture installer"]).await;
    fixture.git(&["switch", "main"]).await;
    fixture.git(&["merge", "--ff-only", "fix/fixture"]).await;

    let remote = fixture.root.join("remote.git");
    fixture
        .git(&["init", "--bare", remote.to_str().unwrap()])
        .await;
    fixture
        .git(&["remote", "add", "origin", remote.to_str().unwrap()])
        .await;
    fixture.git(&["switch", "-c", "fixture-accepted"]).await;
    fixture
        .git(&["commit", "--allow-empty", "-m", "accepted release"])
        .await;
    let accepted = fixture.git(&["rev-parse", "HEAD"]).await;
    fixture
        .git(&["push", "origin", "HEAD:refs/heads/main"])
        .await;
    fixture.git(&["switch", "main"]).await;

    let home = fixture.root.join("home");
    fixture.git(&["switch", "-c", "fixture-unmerged"]).await;
    fixture
        .git(&["commit", "--allow-empty", "-m", "unmerged change"])
        .await;
    let installed = home.join(".local/bin/hymt");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    let stage_parent = fixture.root.join("private-stage");
    fs::create_dir(&stage_parent).unwrap();
    fs::set_permissions(&stage_parent, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&stage_parent, home.join("tmp")).unwrap();
    let old = "#!/usr/bin/env bash\nprintf 'hymt 0.1.0 (git old)\\n'\n";
    executable(&installed, old);
    let bin = fixture.root.join("bin");
    fs::create_dir(&bin).unwrap();
    executable(&bin.join("cargo"), STAGED_CARGO);
    executable(
        &bin.join("uv"),
        "#!/usr/bin/env bash\ntouch \"$CAPTURE.uv\"\n",
    );
    // The test uses the real SSD but cannot create its own mirrored checkout there.
    executable(
        &bin.join("readlink"),
        "#!/usr/bin/env bash\nset -eu\n[[ $1 == target && $(/usr/bin/readlink target) == \"$FIXTURE_TARGET\" ]]\nprintf '/ssd/mirror-rootfs%s/target\\n' \"$(pwd -L)\"\n",
    );
    executable(
        &bin.join("mountpoint"),
        "#!/usr/bin/env bash\nset -eu\n[[ $INSTALL_MODE != unmounted ]]\nexec /usr/bin/mountpoint \"$@\"\n",
    );
    let capture = fixture.root.join("cargo-args");
    let target = fixture.root.join("cargo-target");
    fs::create_dir(&target).unwrap();
    let path = format!("{}:/usr/local/bin:/usr/bin:/bin", bin.display());
    let sync = |mode| {
        let mut command = fixture.command("/usr/local/bin/just");
        command.args(["--no-dotenv", "sync-main"]);
        command.env("PATH", &path).env("HOME", &home);
        command.env("CAPTURE", &capture).env("INSTALL_MODE", mode);
        command.env("FIXTURE_TARGET", &target);
        command
    };

    let dirty = fixture.repo.join("untracked");
    fixture
        .git(&["config", "status.showUntrackedFiles", "no"])
        .await;
    fs::write(&dirty, "local").unwrap();
    let dirty_result = fixture.output(sync("ok")).await;
    assert!(!dirty_result.status.success());
    assert!(
        String::from_utf8_lossy(&dirty_result.stderr).contains("the checkout has local changes")
    );
    assert!(!capture.exists());
    fs::remove_file(&dirty).unwrap();

    let missing_target = fixture.output(sync("ok")).await;
    assert!(!missing_target.status.success());
    assert!(String::from_utf8_lossy(&missing_target.stderr).contains("managed target link"));
    assert!(!capture.exists(), "missing target cannot reach Cargo");
    assert_eq!(fs::read_to_string(&installed).unwrap(), old);

    symlink(&target, fixture.repo.join("target")).unwrap();
    let unmounted = fixture.output(sync("unmounted")).await;
    assert!(!unmounted.status.success());
    assert!(String::from_utf8_lossy(&unmounted.stderr).contains("the SSD must be mounted"));
    assert!(!capture.exists(), "missing SSD mount cannot reach Cargo");
    assert_eq!(fs::read_to_string(&installed).unwrap(), old);

    let failed = fixture.output(sync("fail")).await;
    assert!(!failed.status.success());
    assert_eq!(fixture.git(&["rev-parse", "HEAD"]).await, accepted);
    assert_eq!(fs::read_to_string(&installed).unwrap(), old);
    let wrong = fixture.output(sync("wrong")).await;
    assert!(!wrong.status.success());
    assert!(
        String::from_utf8_lossy(&wrong.stderr).contains("staged binary reports the wrong revision")
    );
    assert_eq!(fs::read_to_string(&installed).unwrap(), old);

    let no_telegram = fixture.output(sync("no-telegram")).await;
    assert!(!no_telegram.status.success());
    assert!(String::from_utf8_lossy(&no_telegram.stderr)
        .contains("staged binary lacks Telegram support"));
    assert_eq!(fs::read_to_string(&installed).unwrap(), old);

    let success = fixture.output(sync("ok")).await;
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert!(
        String::from_utf8_lossy(&success.stdout).contains(&format!("hymt 0.1.0 (git {accepted})"))
    );
    let args = fs::read_to_string(&capture).unwrap();
    assert!(args.contains(
        "\n--locked\n--force\n--target-dir\ntarget\n--config\nbuild.build-dir=\"target\"\n--root\n"
    ));
    assert!(args.contains(&format!("{}/hymt-install.", stage_parent.display())));
    assert_eq!(fs::read_link(home.join("tmp")).unwrap(), stage_parent);
    assert!(!capture.with_extension("uv").exists());
    fs::remove_file(&capture).unwrap();
    assert!(fixture.output(sync("fail")).await.status.success());
    assert!(
        !capture.exists(),
        "an installed accepted revision is a no-op"
    );

    let accepted_binary = fs::read(&installed).unwrap();
    let cli_only = format!(
        "#!/usr/bin/env bash\ncase \"$1\" in\n --version) printf 'hymt 0.1.0 (git {accepted})\\n';;\n telegram) test \"$2\" = --help;;\n *) exit 2;;\nesac\n"
    );
    executable(&installed, &cli_only);
    assert!(fixture.output(sync("ok")).await.status.success());
    assert!(
        capture.exists(),
        "the accepted revision needs Telegram support"
    );
    assert_eq!(fs::read(&installed).unwrap(), accepted_binary);
    fs::remove_file(&capture).unwrap();

    fixture
        .git(&["commit", "--allow-empty", "-m", "local main only"])
        .await;
    assert!(!fixture.output(sync("ok")).await.status.success());
    assert!(!capture.exists(), "unaccepted local main cannot be built");
    assert_eq!(fs::read(&installed).unwrap(), accepted_binary);
}

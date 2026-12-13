use std::{fs, path::Path, process::Command};

const FIXTURE_DIR: &str = "SIFT_TEST_OFFLINE_AZ";
pub const OUTPUT_MARKER: &str = "synthetic-tool-output-must-not-leak";

// Re-run just the named test in a child with a sterile environment, so
// production CLI lookup sees only our fake az and no real profile/sign-in.
pub fn in_fake_az(test: &str, run: impl FnOnce(&Path)) {
    if let Some(dir) = std::env::var_os(FIXTURE_DIR) {
        run(Path::new(&dir));
        return;
    }

    let dir = tempfile::tempdir().expect("private CLI fixture");
    let dir = dir.path();
    install_fake_az(dir);
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    child
        .env_clear()
        .env(FIXTURE_DIR, dir)
        .env("PATH", dir)
        .current_dir(dir)
        .args(["--exact", test, "--nocapture"]);
    #[cfg(windows)]
    child
        .env(
            "SYSTEMROOT",
            std::env::var_os("SYSTEMROOT").expect("Windows system root"),
        )
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .env("PATHEXT", ".CMD");
    let output = child.output().expect("run isolated CLI contract");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated CLI contract failed\n{stdout}\n{stderr}"
    );
    assert!(stdout.contains("1 passed"));
    assert!(!stdout.contains(OUTPUT_MARKER) && !stderr.contains(OUTPUT_MARKER));
}

#[cfg(unix)]
fn install_fake_az(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let az = dir.join("az");
    fs::write(
        &az,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$SIFT_TEST_OFFLINE_AZ/args"
printf '%s\n' "$AZURE_CORE_LOGIN_EXPERIENCE_V2" "$AZURE_CORE_ENABLE_BROKER_ON_WINDOWS" > "$SIFT_TEST_OFFLINE_AZ/login-env"
if [ "$1" = "cloud" ] && [ -f "$SIFT_TEST_OFFLINE_AZ/cloud" ]; then
    IFS= read -r response < "$SIFT_TEST_OFFLINE_AZ/cloud"
    printf '%s\n' "$response"
    exit 0
fi
if [ "$1" = "account" ]; then
    printf '%s\n' "$@" > "$SIFT_TEST_OFFLINE_AZ/token-args"
fi
IFS= read -r response < "$SIFT_TEST_OFFLINE_AZ/stdout"
printf '%s\n' "$response"
if [ -f "$SIFT_TEST_OFFLINE_AZ/stderr" ]; then
    IFS= read -r error < "$SIFT_TEST_OFFLINE_AZ/stderr"
    printf '%s\n' "$error" >&2
    exit 19
fi
"#,
    )
    .expect("write fake az");
    fs::set_permissions(az, fs::Permissions::from_mode(0o700)).expect("make fake az executable");
}

#[cfg(windows)]
fn install_fake_az(dir: &Path) {
    fs::write(
        dir.join("az.cmd"),
        concat!(
            "@echo off\r\n",
            "set \"first=%~1\"\r\n",
            "if \"%first%\"==\"account\" >\"%SIFT_TEST_OFFLINE_AZ%\\token-ran\" echo(token\r\n",
            ":record\r\n",
            "if \"%~1\"==\"\" goto respond\r\n",
            ">>\"%SIFT_TEST_OFFLINE_AZ%\\args\" echo(%~1\r\n",
            "shift\r\n",
            "goto record\r\n",
            ":respond\r\n",
            "if \"%first%\"==\"cloud\" if exist \"%SIFT_TEST_OFFLINE_AZ%\\cloud\" goto cloud\r\n",
            ">\"%SIFT_TEST_OFFLINE_AZ%\\login-env\" echo(%AZURE_CORE_LOGIN_EXPERIENCE_V2%\r\n",
            ">>\"%SIFT_TEST_OFFLINE_AZ%\\login-env\" echo(%AZURE_CORE_ENABLE_BROKER_ON_WINDOWS%\r\n",
            "type \"%SIFT_TEST_OFFLINE_AZ%\\stdout\"\r\n",
            "if not exist \"%SIFT_TEST_OFFLINE_AZ%\\stderr\" exit /b 0\r\n",
            "type \"%SIFT_TEST_OFFLINE_AZ%\\stderr\" 1>&2\r\n",
            "exit /b 19\r\n",
            ":cloud\r\n",
            "type \"%SIFT_TEST_OFFLINE_AZ%\\cloud\"\r\n",
            "exit /b 0\r\n",
        ),
    )
    .expect("write fake az");
}

pub fn reply(dir: &Path, stdout: &str, fail: bool) {
    fs::write(dir.join("stdout"), format!("{stdout}\n")).expect("fake az stdout");
    if fail {
        fs::write(dir.join("stderr"), format!("{OUTPUT_MARKER}-stderr\n")).expect("fake az stderr");
    }
}

pub fn expect_invocation(dir: &Path, expected: &str) {
    let path = dir.join("args");
    let args = fs::read_to_string(&path).expect("fake az received an invocation");
    fs::remove_file(path).expect("clear invocation marker");
    assert!(args.lines().eq(expected.split_ascii_whitespace()), "{args}");
}

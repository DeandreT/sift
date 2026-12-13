use std::path::Path;
use std::process::Command;

pub fn command() -> Command {
    let path = std::env::var_os("SIFT_CLI_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_sift-cli").into());
    assert!(
        Path::new(&path).is_absolute() && Path::new(&path).is_file(),
        "SIFT_CLI_TEST_BINARY must name an existing executable by absolute path"
    );
    #[cfg(windows)]
    assert!(
        Path::new(&path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
        "SIFT_CLI_TEST_BINARY must name the exact .exe on Windows"
    );
    let mut command = Command::new(path);
    command.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    command
}

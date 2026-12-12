use std::{fs, path::Path};

pub(super) const TOKEN_OUTPUT: &str = "poison-az-token-output";

#[cfg(target_os = "linux")]
pub(super) fn install(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let az = dir.join("az");
    fs::write(
        &az,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$SIFT_TEST_AZ_CALLS"
if [ "$1 $2" = 'cloud show' ]; then
    printf '{{"name":"AzureUSGovernment","endpoints":{{"activeDirectory":"%s"}}}}\n' "$FIXTURE_AUTHORITY"
    exit 0
fi
printf '{TOKEN_OUTPUT}\n' >&2
exit 1
"#
        ),
    )
    .unwrap();
    fs::set_permissions(az, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(windows)]
pub(super) fn install(dir: &Path) {
    fs::write(
        dir.join("az.cmd"),
        format!(concat!(
            "@echo off\r\n",
            "set \"args=%~1\"\r\n",
            "set \"verb=%~1 %~2\"\r\n",
            ":next\r\n",
            "shift\r\n",
            "if \"%~1\"==\"\" goto record\r\n",
            "set \"args=%args% %~1\"\r\n",
            "goto next\r\n",
            ":record\r\n",
            ">>\"%SIFT_TEST_AZ_CALLS%\" echo(%args%\r\n",
            "if \"%verb%\"==\"cloud show\" goto cloud\r\n",
            ">&2 echo({output}\r\n",
            "exit /b 1\r\n",
            ":cloud\r\n",
            "echo {{\"name\":\"AzureUSGovernment\",\"endpoints\":{{\"activeDirectory\":\"%FIXTURE_AUTHORITY%\"}}}}\r\n",
            "exit /b 0\r\n",
        ), output = TOKEN_OUTPUT),
    )
    .unwrap();
}

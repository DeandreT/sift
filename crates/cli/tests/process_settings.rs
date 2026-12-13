#![allow(clippy::unwrap_used)] // Test fixtures fail at the assertion site.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Output, Stdio};

use serde_json::{Value, json};
use sift_core::AppConfig;

#[path = "support/executable.rs"]
mod executable;

const PROFILE: &str = r#"
schema_version = 1

[[profiles]]
id = "00000000-0000-4000-8000-000000000001"
name = "sentinel_profile"
auto_connect = true
auth = { kind = "connection_string" }

[[profiles.triage_views]]
id = "00000000-0000-4000-8000-000000000002"
name = "sentinel_view"
[profiles.triage_views.settings]
peek_count = 45
[profiles.triage_views.settings.table]
hidden = ["size"]
query = "Priority"
scope = "subject"
"#;

fn run(dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut command = executable::command();
    command
        .args(args)
        .env("SIFT_CONFIG_DIR", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    let (_bus_directory, vault_canary) = {
        // Keep the Unix socket below sun_path even under a long Cargo TMPDIR.
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let path = directory.path().join("vault-canary");
        let guard = std::os::unix::net::UnixListener::bind(&path).unwrap();
        guard.set_nonblocking(true).unwrap();
        command.env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", path.display()),
        );
        (directory, guard)
    };
    let mut child = command.spawn().expect("launch sift-cli");
    let _ = child.stdin.take().expect("stdin pipe").write_all(stdin);
    let output = child.wait_with_output().expect("wait for sift-cli");
    #[cfg(target_os = "linux")]
    assert_eq!(
        vault_canary.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "The local command must not contact the credential bus",
    );
    output
}

fn ok(output: &Output, command: &str) -> Value {
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stderr, b"");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["command"], command);
    assert_eq!(result["status"], "ok");
    assert_eq!(result["count"], 1);
    result["items"][0].clone()
}

fn settings(dir: &Path) -> Value {
    ok(&run(dir, &["settings", "get"], b"ignored"), "settings.get")
}

#[test]
fn local_commands_are_discoverable_without_loading_config() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.toml"), "sentinel-invalid-config").unwrap();
    let result = ok(
        &run(dir.path(), &["capabilities"], b"ignored"),
        "capabilities",
    );
    let commands = result["commands"].as_array().unwrap();
    for name in [
        "settings.get",
        "settings.set",
        "settings.import",
        "settings.export",
        "settings.reset",
        "diagnostics",
    ] {
        assert!(commands.contains(&json!(name)));
    }
    assert_eq!(result["access"], "guarded_writes");
    assert_eq!(result["apply_flag"], "--apply");
    assert_eq!(result["exit_codes"]["partial_or_unknown"], 6);
    let settings = [
        "settings.set",
        "settings.import",
        "settings.export",
        "settings.reset",
    ];
    for field in ["write_commands", "local_apply_commands"] {
        let writes = result[field].as_array().unwrap();
        let local: Vec<_> = writes
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| name.starts_with("settings.") || *name == "diagnostics")
            .collect();
        assert_eq!(local, settings);
    }
    let help = run(dir.path(), &["settings", "--help"], b"");
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for subcommand in ["get", "set", "import", "export", "reset"] {
        assert!(
            help.lines()
                .any(|line| line.trim_start().starts_with(&format!("{subcommand} ")))
        );
    }
}

#[test]
fn settings_process_previews_applies_and_resets_only_editable_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let defaults = settings(dir.path());
    assert_eq!(defaults["ui"]["theme"], "system");
    assert_eq!(defaults["ui"]["dark_theme"], "sift-dark");
    assert_eq!(defaults["ui"]["light_theme"], "sift-light");
    assert_eq!(defaults["ui"]["peek_batch"], 100);
    assert_eq!(defaults["retry"]["count"], 3);
    assert!(!path.exists());

    fs::write(&path, PROFILE).unwrap();
    let profiles = AppConfig::load_from(&path).unwrap().profiles;
    assert_eq!(profiles[0].triage_views()[0].name, "sentinel_view");
    let mut args = vec![
        "settings",
        "set",
        "--peek-batch",
        "712",
        "--confirm-delete-typed-name",
        "false",
        "--retry-count",
        "4",
        "--retry-backoff-ms",
        "800",
        "--theme",
        "dark",
        "--dark-theme",
        "dracula",
    ];
    let preview = ok(&run(dir.path(), &args, b"ignored"), "settings.set");
    assert_eq!(preview["effect"], "preview");
    assert_eq!(preview["before"], defaults);
    assert_eq!(preview["after"]["ui"]["peek_batch"], 712);
    assert_eq!(fs::read(&path).unwrap(), PROFILE.as_bytes());

    args.push("--apply");
    let saved = ok(&run(dir.path(), &args, b""), "settings.set");
    assert_eq!(saved["effect"], "confirmed");
    assert_eq!(saved["after"], preview["after"]);
    assert_eq!(settings(dir.path()), saved["after"]);
    assert_eq!(AppConfig::load_from(&path).unwrap().profiles, profiles);

    let before_failure = fs::read(&path).unwrap();
    for args in [
        ["settings", "set", "--peek-batch", "1001", "--apply"],
        ["settings", "set", "--retry-count", "11", "--apply"],
        [
            "settings",
            "set",
            "--light-theme",
            "sentinel_arg",
            "--apply",
        ],
    ] {
        let failed = run(dir.path(), &args, b"");
        assert_eq!(failed.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&failed.stdout).contains("sentinel"));
        assert!(!String::from_utf8_lossy(&failed.stderr).contains("sentinel"));
        assert_eq!(fs::read(&path).unwrap(), before_failure);
    }

    let reset = ok(
        &run(dir.path(), &["settings", "reset"], b""),
        "settings.reset",
    );
    assert_eq!(reset["effect"], "preview");
    assert_eq!(reset["after"], defaults);
    assert_eq!(fs::read(&path).unwrap(), before_failure);
    let reset = ok(
        &run(dir.path(), &["settings", "reset", "--apply"], b""),
        "settings.reset",
    );
    assert_eq!(reset["effect"], "confirmed");
    assert_eq!(settings(dir.path()), defaults);
    assert_eq!(AppConfig::load_from(&path).unwrap().profiles, profiles);
}

#[test]
fn settings_process_round_trips_desktop_theme_and_preferences() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let theme_path = source.path().join("theme.json");
    let mut export_theme = vec![
        "settings",
        "export",
        "--theme",
        "light",
        "--file",
        theme_path.to_str().unwrap(),
    ];
    let preview = ok(&run(source.path(), &export_theme, b""), "settings.export");
    assert!(!theme_path.exists());
    export_theme.push("--apply");
    assert_eq!(
        ok(&run(source.path(), &export_theme, b""), "settings.export")["document"],
        preview["document"]
    );
    let theme_bytes = fs::read(&theme_path).unwrap();
    let theme = sift_core::theme::parse_custom_theme_json(&theme_bytes).unwrap();
    assert_eq!(theme.id, "sift-light-custom");

    let mut import = vec!["settings", "import", "--theme", "--file", "-"];
    let preview = ok(
        &run(destination.path(), &import, &theme_bytes),
        "settings.import",
    );
    assert_eq!(preview["after"]["ui"]["light_theme"], theme.id);
    let config = destination.path().join("config.toml");
    assert!(!config.exists());
    import.push("--apply");
    let applied = ok(
        &run(destination.path(), &import, &theme_bytes),
        "settings.import",
    );
    assert_eq!(applied["after"], preview["after"]);
    assert_eq!(
        AppConfig::load_from(&config).unwrap().custom_themes,
        vec![theme]
    );

    let settings_path = destination.path().join("settings.json");
    let document = ok(
        &run(
            destination.path(),
            &[
                "settings",
                "export",
                "--file",
                settings_path.to_str().unwrap(),
                "--apply",
            ],
            b"",
        ),
        "settings.export",
    )["document"]
        .clone();
    let bytes = fs::read(&settings_path).unwrap();
    let restore = ["settings", "import", "--file", "-", "--apply"];
    fs::write(source.path().join("config.toml"), PROFILE).unwrap();
    let profiles = AppConfig::load_from(&source.path().join("config.toml"))
        .unwrap()
        .profiles;
    assert_eq!(
        ok(&run(source.path(), &restore, &bytes), "settings.import")["after"],
        document,
    );
    assert_eq!(settings(source.path()), settings(destination.path()));
    assert_eq!(
        AppConfig::load_from(&source.path().join("config.toml"))
            .unwrap()
            .profiles,
        profiles
    );

    let original = fs::read(&config).unwrap();
    let mut typo = document.clone();
    typo["retry"]["sentinel_backof_ms"] = json!(900);
    let mut missing = document;
    missing["ui"].as_object_mut().unwrap().remove("peek_batch");
    for wrong_input in [
        serde_json::to_vec(&typo).unwrap(),
        serde_json::to_vec(&missing).unwrap(),
        b"{\"format\":\"sentinel_custom_theme\"}".to_vec(),
        vec![b'x'; 256 * 1024 + 1],
    ] {
        let failed = run(destination.path(), &restore, &wrong_input);
        assert_eq!(failed.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&failed.stdout).contains("sentinel"));
        assert!(!String::from_utf8_lossy(&failed.stderr).contains("sentinel"));
        assert_eq!(fs::read(&config).unwrap(), original);
    }
}

#[test]
fn diagnostics_process_has_only_support_metadata_in_pipes_and_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let invalid = b"sentinel_config_path = [\"sentinel_credential\", \"sentinel_body\", \"sentinel_property\"";
    fs::write(&config, invalid).unwrap();
    let output = run(
        dir.path(),
        &["diagnostics", "--output", "jsonl"],
        b"sentinel_stdin",
    );
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("sentinel"));
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["command"], "diagnostics");
    assert_eq!(
        lines[1],
        json!({
            "schema_version": 1, "command": "diagnostics", "type": "status", "status": "ok", "count": 1
        })
    );
    let report = lines[0]["item"]["report"].as_str().unwrap();
    assert!(report.len() <= 2048);
    let expected = format!(
        "Sift version: {}\nPlatform: {} ({})\nTransport / authentication attempted this run:\n  None observed\nRecent error categories (UTC):\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let error = report.strip_prefix(&expected).unwrap().trim();
    let timestamp = error.strip_suffix("  Configuration error").unwrap();
    time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339).unwrap();
    assert_eq!(fs::read(&config).unwrap(), invalid);

    fs::write(&config, PROFILE).unwrap();
    let stdout = ok(
        &run(dir.path(), &["diagnostics"], b"ignored"),
        "diagnostics",
    );
    assert_eq!(stdout["report"], format!("{expected}  None recorded\n"));
    let path = dir.path().join("support.txt");
    let args = ["diagnostics", "--file", path.to_str().unwrap()];
    let receipt = ok(&run(dir.path(), &args, b""), "diagnostics");
    assert_eq!(receipt["report"], stdout["report"]);
    assert_eq!(
        fs::read(&path).unwrap(),
        stdout["report"].as_str().unwrap().as_bytes()
    );
    assert_eq!(run(dir.path(), &args, b"").status.code(), Some(4));
    assert_eq!(fs::read(&config).unwrap(), PROFILE.as_bytes());
}

//! Opt-in native check. Run only on a GitHub-hosted Windows runner or against
//! an explicitly isolated Linux Secret Service. Sift's production service name
//! stays fixed; a fresh random profile UUID isolates the credential account.

#![cfg(any(windows, target_os = "linux"))]

use std::env;
use std::process::{Command, Stdio};

use sift_core::config::{AppConfig, NamespaceProfile};
use sift_core::secrets::{KeyringStore, SecretKind, SecretRef, SecretStore, SecretString};
use uuid::Uuid;

const PHASE: &str = "SIFT_CREDENTIAL_TEST_PHASE";
const PROFILE: &str = "SIFT_CREDENTIAL_TEST_PROFILE";
const TEST: &str = "saved_sas_survives_fresh_process";

fn require_isolation() {
    #[cfg(windows)]
    assert!(
        env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
            && env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted"),
        "run only under a disposable GitHub-hosted Windows runner account"
    );
    #[cfg(target_os = "linux")]
    {
        let home = env::var("HOME").expect("isolated fixture home");
        let runtime = env::var("XDG_RUNTIME_DIR").expect("isolated fixture runtime directory");
        let bus = env::var("DBUS_SESSION_BUS_ADDRESS").expect("private fixture bus");
        let data = format!("{home}/data");
        let socket = format!("unix:path={runtime}/sift-secret-service-bus");
        assert!(
            std::path::Path::new(&home).is_absolute()
                && runtime == format!("{home}/runtime")
                && env::var("XDG_DATA_HOME").as_deref() == Ok(data.as_str())
                && !bus.contains(';')
                && bus.split(',').next() == Some(socket.as_str()),
            "run only against the private Sift credential fixture bus and data directory"
        );
    }
}

fn synthetic_connection(profile: Uuid) -> SecretString {
    SecretString::new(format!(
        "Endpoint=sb://credential-fixture.invalid/;SharedAccessKeyName=fixture;SharedAccessKey=fixture-{profile}"
    ))
}

fn child(phase: &str, id: Uuid) {
    // Bypass the default-store probe so it cannot touch its pre-existing canary
    // account or let an in-memory fallback pass. These are Sift's real OS APIs.
    let store = KeyringStore;
    let key = SecretRef::new(id, SecretKind::ConnectionString);
    match phase {
        "write" => {
            let mut profile = NamespaceProfile::new_connection_string("Credential fixture".into());
            profile.id = id;
            profile.endpoint = Some(
                "sb://credential-fixture.invalid/"
                    .parse()
                    .expect("fixture URL"),
            );
            let mut config = AppConfig::default();
            config.upsert_profile(profile);
            assert!(config.save().is_ok(), "could not save profile fixture");
            assert!(
                store.set(&key, &synthetic_connection(id)).is_ok(),
                "could not write synthetic SAS to the OS store"
            );
        }
        "read" => {
            let config = AppConfig::load().expect("reload the isolated profile");
            let profile = config.profile(id).expect("saved profile matches account");
            assert_eq!(
                profile.auth,
                sift_core::config::AuthMethod::ConnectionString
            );
            let stored = store.get(&key).ok().flatten().expect("SAS not recovered");
            assert!(
                stored.expose() == synthetic_connection(id).expose(),
                "recovered SAS differs from the synthetic credential"
            );
        }
        "delete" => {
            assert!(
                store.delete(&key).is_ok(),
                "could not delete fixture credential"
            );
            assert!(
                matches!(store.get(&key), Ok(None)),
                "fixture credential still exists"
            );
        }
        _ => panic!("unknown fixture phase"),
    }
}

#[test]
#[ignore = "requires a disposable OS credential-store fixture; never run on a developer keychain"]
fn saved_sas_survives_fresh_process() {
    require_isolation();
    if let Ok(phase) = env::var(PHASE) {
        let id = env::var(PROFILE)
            .ok()
            .and_then(|id| Uuid::parse_str(&id).ok())
            .filter(|id| id.get_version_num() == 4)
            .expect("random fixture UUID");
        child(&phase, id);
        return;
    }

    let sandbox = tempfile::tempdir().expect("private profile directory");
    let id = Uuid::new_v4();
    let binary = env::current_exe().expect("test executable");
    let run = |phase: &str| {
        Command::new(&binary)
            .args(["--exact", TEST, "--ignored"])
            .env(PHASE, phase)
            .env(PROFILE, id.to_string())
            .env("SIFT_CONFIG_DIR", sandbox.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let written = run("write");
    let restored = written.then(|| run("read"));
    // Run cleanup before asserting any phase, including after a failed write
    // (the OS store may have written before reporting an error).
    let cleaned_up = run("delete");
    let status = |result| match result {
        Some(true) => "passed",
        Some(false) => "failed",
        None => "skipped",
    };
    assert!(
        written && restored == Some(true) && cleaned_up,
        "credential fixture phases: write={}, read={}, cleanup={}",
        status(Some(written)),
        status(restored),
        status(Some(cleaned_up)),
    );
    let text = std::fs::read_to_string(sandbox.path().join("config.toml"))
        .expect("read the isolated config");
    assert!(
        !text.contains("SharedAccessKey=") && !text.contains(synthetic_connection(id).expose()),
        "the isolated config contains credential material"
    );
}

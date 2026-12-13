#![cfg(any(unix, windows))]

use std::{fs, path::Path};

use azure_core::{
    credentials::{AccessToken, TokenCredential},
    error::ErrorKind,
};
use sift_core::connection::AzureCloud;
use sift_mgmt::auth::{SERVICE_BUS_SCOPE, SIGN_IN_HELP, azure_cli};
use time::{Duration, OffsetDateTime};

mod support;
use support::{OUTPUT_MARKER, expect_invocation, in_fake_az, reply};

const TENANT: &str = "offline.onmicrosoft.com";
const CLI_ARGS: &str =
    "account get-access-token -o json --scope https://servicebus.azure.net/.default";

#[test]
fn offline_cli_auth_contract() {
    in_fake_az("offline_cli_auth_contract", |dir| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(check_cli_contract(dir));
    });
}

#[test]
fn cloud_cli_checks_the_authority_before_requesting_a_token() {
    in_fake_az(
        "cloud_cli_checks_the_authority_before_requesting_a_token",
        |dir| {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let credential = sift_mgmt::auth::cloud_cli(None, AzureCloud::UsGovernment).unwrap();
            let cloud_reply = |authority: &str| {
                fs::write(dir.join("cloud"), format!(
                    "{{\"name\":\"AzureUSGovernment\",\"endpoints\":{{\"activeDirectory\":\"{authority}\"}}}}\n"
                )).unwrap();
            };
            let did_request_token = || dir.join("token-args").exists() || dir.join("token-ran").exists();
            cloud_reply("https://login.microsoftonline.com");
            assert!(credential.get_token(&[SERVICE_BUS_SCOPE], None).await.is_err());
            assert!(!did_request_token(), "wrong cloud must fail before invoking token acquisition");
            fs::remove_file(dir.join("args")).unwrap();
            cloud_reply("https://login.microsoftonline.us");
            reply(dir, &token_json("synthetic-government", (OffsetDateTime::now_utc() + Duration::hours(1)).unix_timestamp()), false);
            assert_eq!(token(credential.as_ref()).await.token.secret(), "synthetic-government");
            assert!(did_request_token());
        });
        },
    );
}

fn token_json(value: &str, expires_on: i64) -> String {
    serde_json::json!({
        "accessToken": value,
        "expires_on": expires_on,
        "expiresOn": "Intentionally not a date; the epoch field is authoritative",
        "tokenType": "Bearer",
        "tenant": TENANT,
    })
    .to_string()
}

async fn token(credential: &dyn TokenCredential) -> AccessToken {
    credential
        .get_token(&[SERVICE_BUS_SCOPE], None)
        .await
        .expect("accepted synthetic CLI token")
}

async fn check_cli_contract(dir: &Path) {
    let credential = azure_cli(Some(TENANT.into())).expect("tenant-bound credential");
    let near_expiry = OffsetDateTime::now_utc() + Duration::seconds(90);
    let long_expiry = OffsetDateTime::now_utc() + Duration::hours(1);
    reply(
        dir,
        &token_json("synthetic-first", near_expiry.unix_timestamp()),
        false,
    );
    let first = token(credential.as_ref()).await;
    let tenant_args = format!("{CLI_ARGS} --tenant {TENANT}");
    expect_invocation(dir, &tenant_args);
    assert_eq!(first.token.secret(), "synthetic-first");
    assert_eq!(
        first.expires_on.unix_timestamp(),
        near_expiry.unix_timestamp()
    );

    reply(
        dir,
        &token_json("synthetic-rotated", long_expiry.unix_timestamp()),
        false,
    );
    let refreshed = token(credential.as_ref()).await;
    expect_invocation(dir, &tenant_args);
    assert_eq!(refreshed.token.secret(), "synthetic-rotated");
    assert_eq!(
        refreshed.expires_on.unix_timestamp(),
        long_expiry.unix_timestamp()
    );

    reply(dir, "should not run while the cached token is fresh", false);
    let cached = token(credential.as_ref()).await;
    assert_eq!(cached.token.secret(), refreshed.token.secret());
    assert_eq!(cached.expires_on, refreshed.expires_on);
    assert!(!dir.join("args").exists(), "unnecessary CLI invocation");
    assert!(!format!("{credential:?}").contains("synthetic-rotated"));

    let default_tenant = azure_cli(None).expect("credential without tenant override");
    for (stdout, fail) in [
        // A correctly formed token from a non-zero exit must never be accepted.
        (
            token_json(OUTPUT_MARKER, long_expiry.unix_timestamp()),
            true,
        ),
        (format!(r#"{{"accessToken":"{OUTPUT_MARKER}""#), false),
        (
            format!(r#"{{"accessToken":"{OUTPUT_MARKER}","tokenType":"Bearer"}}"#),
            false,
        ),
        (
            format!(
                r#"{{"expires_on":{},"tokenType":"Bearer","unexpected":"{OUTPUT_MARKER}"}}"#,
                long_expiry.unix_timestamp()
            ),
            false,
        ),
        (token_json(OUTPUT_MARKER, i64::MAX), false),
        (token_json(OUTPUT_MARKER, 1), false),
        (token_json("", long_expiry.unix_timestamp()), false),
        (token_json(" \t", long_expiry.unix_timestamp()), false),
        (
            token_json(
                &format!("{OUTPUT_MARKER}\r\n"),
                long_expiry.unix_timestamp(),
            ),
            false,
        ),
    ] {
        reply(dir, &stdout, fail);
        let result = default_tenant.get_token(&[SERVICE_BUS_SCOPE], None).await;
        expect_invocation(dir, CLI_ARGS);
        let error = result.expect_err("failed CLI replies must not authenticate");
        assert!(matches!(error.kind(), ErrorKind::Credential));
        assert_eq!(error.to_string(), SIGN_IN_HELP);
        assert!(!format!("{error:?}").contains(OUTPUT_MARKER));
        if fail {
            fs::remove_file(dir.join("stderr")).expect("clear failed exit fixture");
        }
    }

    reply(
        dir,
        &token_json("synthetic-recovered", long_expiry.unix_timestamp()),
        false,
    );
    assert_eq!(
        token(default_tenant.as_ref()).await.token.secret(),
        "synthetic-recovered"
    );
    expect_invocation(dir, CLI_ARGS);
}

use super::{AuthMethod, sign_in};

#[path = "../../../mgmt/tests/support/mod.rs"]
mod fixture;
use fixture::{OUTPUT_MARKER, expect_invocation, in_fake_az, reply};

#[test]
fn offline_explicit_sign_in_contract() {
    in_fake_az(
        concat!(module_path!(), "::offline_explicit_sign_in_contract")
            .split_once("::")
            .expect("libtest name without crate prefix")
            .1,
        |dir| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(async {
                    const LOGIN: &str = "login --allow-no-subscriptions --output none";
                    let no_tenant = AuthMethod::AzureAd { tenant_id: None };
                    reply(dir, OUTPUT_MARKER, false);
                    sign_in(&no_tenant).await.expect("explicit CLI login");
                    expect_invocation(dir, LOGIN);
                    let env = std::fs::read_to_string(dir.join("login-env")).unwrap();
                    assert!(env.lines().eq(["off", "false"]));

                    // Azure CLI exits unsuccessfully when the browser sign-in
                    // fails or is abandoned; stdout and stderr are not UI data.
                    let tenant = AuthMethod::AzureAd {
                        tenant_id: Some("offline.onmicrosoft.com".into()),
                    };
                    reply(dir, OUTPUT_MARKER, true);
                    let error = sign_in(&tenant).await.unwrap_err();
                    expect_invocation(dir, &format!("{LOGIN} --tenant offline.onmicrosoft.com"));
                    assert_eq!(
                        error.message,
                        "Sign-in did not finish. Check the browser and your tenant, then try again."
                    );
                    assert!(error.detail.is_none());
                    assert!(!format!("{error:?}").contains(OUTPUT_MARKER));

                    let invalid = AuthMethod::AzureAd {
                        tenant_id: Some("invalid tenant".into()),
                    };
                    let error = sign_in(&invalid).await.unwrap_err();
                    assert_eq!(error.message, "Enter a tenant ID or tenant domain.");
                    assert!(!dir.join("args").exists(), "invalid tenant reached az");
                });
        },
    );
}

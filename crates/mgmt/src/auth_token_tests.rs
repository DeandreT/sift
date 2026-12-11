use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

const TENANT: &str = "00000000-0000-0000-0000-000000000001";
const CLIENT: &str = "00000000-0000-0000-0000-000000000002";
const SECRET: &str = "offline client +&=secret";
const TOKEN: &str = "synthetic-service-bus-token";

async fn respond(listener: TcpListener, status: &str, headers: &str, body: &str) {
    let (stream, _) = listener.accept().await.expect("token request arrives");
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(
        line,
        format!("POST /{TENANT}/oauth2/v2.0/token HTTP/1.1\r\n")
    );
    let mut length = 0;
    loop {
        line.clear();
        assert!(stream.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    assert!(length <= 4096);
    let mut request = vec![0; length];
    stream.read_exact(&mut request).await.unwrap();
    let form = url::form_urlencoded::parse(&request).collect::<BTreeMap<_, _>>();
    assert_eq!(form["client_id"], CLIENT);
    assert_eq!(form["client_secret"], SECRET);
    assert_eq!(form["grant_type"], "client_credentials");
    assert_eq!(form["scope"], "https://servicebus.azure.net/.default");
    stream.get_mut().write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len()
    ).as_bytes()).await.unwrap();
}

#[tokio::test]
async fn service_principal_acquires_only_service_bus_tokens_and_does_not_follow_redirects() {
    let redirected = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!(
        "Location: http://{}/unexpected\r\n",
        redirected.local_addr().unwrap()
    );
    let ok = format!(r#"{{"token_type":"Bearer","expires_in":3600,"access_token":"{TOKEN}"}}"#);
    let denied =
        format!(r#"{{"error":"invalid_client","error_description":"dummy echo: {SECRET}"}}"#);
    for (status, headers, body) in [
        ("200 OK", "", ok.as_str()),
        ("401 Unauthorized", "", denied.as_str()),
        ("307 Temporary Redirect", location.as_str(), ""),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = format!("http://{}", listener.local_addr().unwrap());
        let credential = service_principal_at(
            &authority,
            TENANT,
            CLIENT.into(),
            &SecretString::from(SECRET),
        )
        .unwrap();
        assert!(!format!("{credential:?}").contains(SECRET));
        for wrong in [
            &["https://management.azure.com/.default"][..],
            &[SERVICE_BUS_SCOPE, "extra"][..],
        ] {
            assert!(credential.get_token(wrong, None).await.is_err());
        }
        let ((), result) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                respond(listener, status, headers, body),
                credential.get_token(&[SERVICE_BUS_SCOPE], None)
            )
        })
        .await
        .expect("bounded token exchange");
        if status == "200 OK" {
            assert_eq!(result.unwrap().token.secret(), TOKEN);
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), PRINCIPAL_HELP);
            assert!(!format!("{error:?}").contains(SECRET));
        }
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(40), redirected.accept())
            .await
            .is_err()
    );
}

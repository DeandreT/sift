//! The management HTTP client: request signing, api-version handling, and
//! status-code mapping.

use azure_core::credentials::TokenCredential;
use reqwest::header;
use sift_core::connection::{Credential, NamespaceConnection};
use sift_core::sas::SasTokenProvider;
use sift_core::secrets::SecretString;
use std::{collections::HashSet, sync::Arc};
use url::Url;

use crate::atom;
use crate::error::MgmtError;
use crate::model::{
    NamespaceInfo, QueueInfo, QueueProperties, RuleInfo, RuleProperties, SubscriptionInfo,
    SubscriptionProperties, TopicInfo, TopicProperties,
};
use crate::write;

pub const API_VERSION: &str = "2021-05";
const USER_AGENT: &str = concat!("sift/", env!("CARGO_PKG_VERSION"));
const ATOM_CONTENT_TYPE: &str = "application/atom+xml;type=entry;charset=utf-8";
/// Maximum `$top` the service accepts when listing entities.
const PAGE_SIZE: usize = 100;

/// Produces `Authorization` header values for management requests.
#[derive(Debug)]
pub enum Authorizer {
    /// Mints a SAS token per resource URI from a shared access key.
    Sas(SasTokenProvider),
    /// A pre-minted `SharedAccessSignature ...` token used verbatim.
    StaticSas(SecretString),
    /// Shared refreshable credential, also used by the AMQP runtime.
    Bearer(Arc<dyn TokenCredential>),
}

impl Authorizer {
    #[must_use]
    pub fn from_connection(conn: &NamespaceConnection) -> Self {
        match &conn.credential {
            Credential::SasKey { .. } => Self::Sas(
                SasTokenProvider::from_connection(conn)
                    .expect("SasKey credential always yields a provider"),
            ),
            Credential::SasToken(token) => Self::StaticSas(token.clone()),
        }
    }

    async fn header_value(&self, resource_uri: &str) -> Result<String, MgmtError> {
        Ok(match self {
            Self::Sas(provider) => provider.token_for(resource_uri).value,
            Self::StaticSas(token) => token.expose().to_owned(),
            Self::Bearer(credential) => {
                let token = credential
                    .get_token(&[crate::auth::SERVICE_BUS_SCOPE], None)
                    .await
                    .map_err(|_| MgmtError::Authentication(crate::auth::SIGN_IN_HELP.into()))?;
                format!("Bearer {}", token.token.secret())
            }
        })
    }
}

/// Client for one namespace's management endpoint.
#[derive(Debug)]
pub struct ManagementClient {
    http: reqwest::Client,
    base: Url,
    authorizer: Authorizer,
    unpaged_collections: bool,
}

impl ManagementClient {
    pub fn new(conn: &NamespaceConnection) -> Result<Self, MgmtError> {
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(30));
        // Keep development emulator requests on the loopback transport even
        // when a system HTTP proxy is configured.
        let builder = if conn.use_development_emulator {
            builder.no_proxy()
        } else {
            builder
        };
        let base = conn.https_base();
        // Floci AZ's path-style Atom API ignores $skip and $top.
        let unpaged_collections = conn.use_development_emulator
            && base.path().trim_end_matches('/').ends_with("-servicebus");
        Ok(Self {
            http: builder.build()?,
            base,
            authorizer: Authorizer::from_connection(conn),
            unpaged_collections,
        })
    }

    pub fn new_with_credential(
        endpoint: &Url,
        credential: Arc<dyn TokenCredential>,
    ) -> Result<Self, MgmtError> {
        let endpoint = sift_core::connection::namespace_endpoint(endpoint.as_str())
            .map_err(MgmtError::Authentication)?;
        let base = Url::parse(&format!(
            "https://{}/",
            endpoint.host_str().unwrap_or_default()
        ))?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self {
            http,
            base,
            authorizer: Authorizer::Bearer(credential),
            unpaged_collections: false,
        })
    }

    // ---- namespace ------------------------------------------------------

    /// `GET /$namespaceinfo` — namespace name, type, and SKU. Doubles as the
    /// cheapest way to validate a connection.
    pub async fn get_namespace_info(&self) -> Result<NamespaceInfo, MgmtError> {
        let body = self.get("$namespaceinfo", &[]).await?;
        atom::parse_namespace_info(&body)
    }

    // ---- queues -----------------------------------------------------------

    pub async fn list_queues(&self) -> Result<Vec<QueueInfo>, MgmtError> {
        self.list("$Resources/queues", atom::parse_queue_feed, |queue| {
            &queue.properties.name
        })
        .await
    }

    pub async fn get_queue(&self, path: &str) -> Result<QueueInfo, MgmtError> {
        found(atom::parse_queue(&self.get(path, &[]).await?)?, path)
    }

    pub async fn create_queue(&self, props: &QueueProperties) -> Result<QueueInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::queue_body(props), false)
            .await?;
        let mut queue = returned(atom::parse_queue(&body)?)?;
        props.name.clone_into(&mut queue.properties.name);
        Ok(queue)
    }

    pub async fn update_queue(&self, props: &QueueProperties) -> Result<QueueInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::queue_body(props), true)
            .await?;
        let mut queue = returned(atom::parse_queue(&body)?)?;
        props.name.clone_into(&mut queue.properties.name);
        Ok(queue)
    }

    pub async fn delete_queue(&self, path: &str) -> Result<(), MgmtError> {
        self.delete(path).await
    }

    // ---- topics -----------------------------------------------------------

    pub async fn list_topics(&self) -> Result<Vec<TopicInfo>, MgmtError> {
        self.list("$Resources/topics", atom::parse_topic_feed, |topic| {
            &topic.properties.name
        })
        .await
    }

    pub async fn get_topic(&self, path: &str) -> Result<TopicInfo, MgmtError> {
        found(atom::parse_topic(&self.get(path, &[]).await?)?, path)
    }

    pub async fn create_topic(&self, props: &TopicProperties) -> Result<TopicInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::topic_body(props), false)
            .await?;
        let mut topic = returned(atom::parse_topic(&body)?)?;
        props.name.clone_into(&mut topic.properties.name);
        Ok(topic)
    }

    pub async fn update_topic(&self, props: &TopicProperties) -> Result<TopicInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::topic_body(props), true)
            .await?;
        let mut topic = returned(atom::parse_topic(&body)?)?;
        props.name.clone_into(&mut topic.properties.name);
        Ok(topic)
    }

    pub async fn delete_topic(&self, path: &str) -> Result<(), MgmtError> {
        self.delete(path).await
    }

    // ---- subscriptions -----------------------------------------------------

    pub async fn list_subscriptions(
        &self,
        topic: &str,
    ) -> Result<Vec<SubscriptionInfo>, MgmtError> {
        let path = format!("{topic}/subscriptions");
        let topic = topic.to_owned();
        self.list(
            &path,
            move |xml| atom::parse_subscription_feed(xml, &topic),
            |subscription| &subscription.properties.name,
        )
        .await
    }

    pub async fn get_subscription(
        &self,
        topic: &str,
        name: &str,
    ) -> Result<SubscriptionInfo, MgmtError> {
        let path = subscription_path(topic, name);
        let body = self.get(&path, &[]).await?;
        found(atom::parse_subscription(&body, topic)?, &path)
    }

    pub async fn create_subscription(
        &self,
        props: &SubscriptionProperties,
    ) -> Result<SubscriptionInfo, MgmtError> {
        let path = subscription_path(&props.topic, &props.name);
        let body = self
            .put(&path, &write::subscription_body(props), false)
            .await?;
        let mut sub = returned(atom::parse_subscription(&body, &props.topic)?)?;
        props.name.clone_into(&mut sub.properties.name);
        Ok(sub)
    }

    pub async fn update_subscription(
        &self,
        props: &SubscriptionProperties,
    ) -> Result<SubscriptionInfo, MgmtError> {
        let path = subscription_path(&props.topic, &props.name);
        let body = self
            .put(&path, &write::subscription_body(props), true)
            .await?;
        let mut sub = returned(atom::parse_subscription(&body, &props.topic)?)?;
        props.name.clone_into(&mut sub.properties.name);
        Ok(sub)
    }

    pub async fn delete_subscription(&self, topic: &str, name: &str) -> Result<(), MgmtError> {
        self.delete(&subscription_path(topic, name)).await
    }

    // ---- rules --------------------------------------------------------------

    pub async fn list_rules(&self, topic: &str, sub: &str) -> Result<Vec<RuleInfo>, MgmtError> {
        let path = format!("{}/rules", subscription_path(topic, sub));
        let (topic, sub) = (topic.to_owned(), sub.to_owned());
        self.list(
            &path,
            move |xml| atom::parse_rule_feed(xml, &topic, &sub),
            |rule| &rule.properties.name,
        )
        .await
    }

    pub async fn create_rule(&self, props: &RuleProperties) -> Result<RuleInfo, MgmtError> {
        props
            .filter
            .validate()
            .map_err(|detail| MgmtError::BadRequest { detail })?;
        let path = format!(
            "{}/rules/{}",
            subscription_path(&props.topic, &props.subscription),
            props.name
        );
        let body = self.put(&path, &write::rule_body(props), false).await?;
        returned(atom::parse_rule(&body, &props.topic, &props.subscription)?)
    }

    pub async fn delete_rule(&self, topic: &str, sub: &str, name: &str) -> Result<(), MgmtError> {
        self.delete(&format!("{}/rules/{name}", subscription_path(topic, sub)))
            .await
    }

    // ---- HTTP plumbing -------------------------------------------------------

    fn url_for(&self, path: &str, query: &[(&str, String)]) -> Result<Url, MgmtError> {
        // Entity names may come from imported definitions. Never let them
        // escape the namespace base or inject a query.
        let invalid = || MgmtError::BadRequest {
            detail: "Entity paths must be relative to the connected namespace.".into(),
        };
        if path.starts_with(['/', '\\']) || Url::parse(path).is_ok() {
            return Err(invalid());
        }
        let mut url = self.base.join(path)?;
        let base_path = self.base.path();
        let within_namespace = url.path().strip_prefix(base_path).is_some_and(|relative| {
            // A path-style server can decode these into path separators.
            base_path == "/"
                || !relative.as_bytes().windows(3).any(|escape| {
                    escape.eq_ignore_ascii_case(b"%2f") || escape.eq_ignore_ascii_case(b"%5c")
                })
        });
        if url.origin() != self.base.origin()
            || !within_namespace
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("api-version", API_VERSION);
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        Ok(url)
    }

    /// Audience the SAS token is minted for: scheme + host + path, no query.
    fn resource_uri(url: &Url) -> String {
        format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.path()
        )
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<String, MgmtError> {
        let url = self.url_for(path, query)?;
        tracing::debug!(%url, "management GET");
        let request = self
            .http
            .get(url.clone())
            .header(
                header::AUTHORIZATION,
                self.authorizer
                    .header_value(&Self::resource_uri(&url))
                    .await?,
            )
            .send()
            .await?;
        Self::read_body(path, request).await
    }

    /// PUT an ATOM entry; `if_match` distinguishes update (must exist) from
    /// create (409 when it already exists).
    async fn put(&self, path: &str, body: &str, if_match: bool) -> Result<String, MgmtError> {
        let url = self.url_for(path, &[])?;
        tracing::debug!(%url, if_match, "management PUT");
        let mut request = self
            .http
            .put(url.clone())
            .header(
                header::AUTHORIZATION,
                self.authorizer
                    .header_value(&Self::resource_uri(&url))
                    .await?,
            )
            .header(header::CONTENT_TYPE, ATOM_CONTENT_TYPE)
            .body(body.to_owned());
        if if_match {
            request = request.header(header::IF_MATCH, "*");
        }
        Self::read_body(path, request.send().await?).await
    }

    async fn delete(&self, path: &str) -> Result<(), MgmtError> {
        let url = self.url_for(path, &[])?;
        tracing::debug!(%url, "management DELETE");
        let response = self
            .http
            .delete(url.clone())
            .header(
                header::AUTHORIZATION,
                self.authorizer
                    .header_value(&Self::resource_uri(&url))
                    .await?,
            )
            .send()
            .await?;
        Self::read_body(path, response).await.map(|_| ())
    }

    async fn read_body(path: &str, response: reqwest::Response) -> Result<String, MgmtError> {
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            // A service/proxy can echo credentials in an authentication
            // failure. Keep the status-specific help, not the untrusted body.
            tracing::debug!(%status, "management authentication failed");
            return Err(MgmtError::from_status(status, path, String::new()));
        }
        let body = response.text().await?;
        if status.is_success() {
            Ok(body)
        } else {
            tracing::debug!(%status, %body, "management request failed");
            Err(MgmtError::from_status(status, path, body))
        }
    }

    /// Fetch the collection, paging on servers that honor `$skip` and `$top`.
    async fn list<T>(
        &self,
        path: &str,
        parse: impl Fn(&str) -> Result<Vec<T>, MgmtError>,
        name: impl Fn(&T) -> &str,
    ) -> Result<Vec<T>, MgmtError> {
        if self.unpaged_collections {
            return parse(&self.get(path, &[]).await?);
        }
        // Only explicitly opted-in emulators use HTTP. A custom emulator route
        // may ignore $skip; compare entity names, not mutable response metadata.
        let mut seen = (self.base.scheme() == "http").then(HashSet::new);
        let mut all = Vec::new();
        let mut skip = 0usize;
        loop {
            let query = [("$skip", skip.to_string()), ("$top", PAGE_SIZE.to_string())];
            let body = self.get(path, &query).await?;
            let page = parse(&body)?;
            let fetched = page.len();
            if fetched >= PAGE_SIZE
                && let Some(seen) = &mut seen
            {
                let before = seen.len();
                seen.extend(page.iter().map(|item| name(item).to_owned()));
                if seen.len() == before {
                    return Err(MgmtError::Xml(format!(
                        "local emulator returned no new entities for '{path}' at offset {skip}; check that the endpoint supports pagination"
                    )));
                }
            }
            all.extend(page);
            if fetched < PAGE_SIZE {
                return Ok(all);
            }
            skip += PAGE_SIZE;
        }
    }
}

fn subscription_path(topic: &str, name: &str) -> String {
    format!("{topic}/subscriptions/{name}")
}

/// GETs answer "entity does not exist" with 200 + an empty feed, not 404.
fn found<T>(parsed: Option<T>, path: &str) -> Result<T, MgmtError> {
    parsed.ok_or_else(|| MgmtError::NotFound {
        path: path.to_owned(),
    })
}

/// Create/update responses must echo the entity back.
fn returned<T>(parsed: Option<T>) -> Result<T, MgmtError> {
    parsed.ok_or_else(|| {
        MgmtError::Xml("the service response did not contain an entity description".into())
    })
}

#[cfg(test)]
mod authentication_tests {
    use super::*;
    use azure_core::credentials::{AccessToken, TokenRequestOptions};
    use base64::Engine as _;
    use hmac::{Hmac, Mac as _};
    use std::io::{Read as _, Seek as _};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use time::{Duration, OffsetDateTime};
    use tracing::instrument::WithSubscriber as _;

    fn emulator_client(authority: &str, prefix: &str) -> ManagementClient {
        let conn = NamespaceConnection::parse(&format!(
            "Endpoint=sb://127.0.0.1:5673;SharedAccessKeyName=dev;SharedAccessKey=devkey;\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{authority}/{prefix}"
        ))
        .expect("valid Floci connection string");
        ManagementClient::new(&conn).expect("Floci management client")
    }

    #[derive(Debug, Default)]
    struct RecordingCredential(AtomicUsize);

    #[async_trait::async_trait]
    impl TokenCredential for RecordingCredential {
        async fn get_token(
            &self,
            scopes: &[&str],
            _: Option<TokenRequestOptions>,
        ) -> azure_core::Result<AccessToken> {
            assert_eq!(scopes, ["https://servicebus.azure.net/.default"]);
            let (value, lifetime) = match self.0.fetch_add(1, Ordering::Relaxed) {
                0 => ("synthetic-bearer-before-rotation", Duration::seconds(90)),
                _ => ("synthetic-bearer-after-rotation", Duration::hours(1)),
            };
            Ok(AccessToken::new(
                value,
                OffsetDateTime::now_utc() + lifetime,
            ))
        }
    }

    #[test]
    fn bearer_management_requires_a_real_azure_namespace_and_https() {
        let endpoint =
            sift_core::connection::namespace_endpoint("orders.servicebus.windows.net").unwrap();
        let make = |endpoint: &Url| {
            ManagementClient::new_with_credential(
                endpoint,
                Arc::new(RecordingCredential::default()),
            )
        };
        let client = make(&endpoint).unwrap();
        assert_eq!(
            client.base.as_str(),
            "https://orders.servicebus.windows.net/"
        );
        for endpoint in [
            "http://127.0.0.1:1234/",
            "http://orders.servicebus.windows.net/",
            "https://orders.servicebus.windows.net.untrusted.example/",
        ] {
            assert!(matches!(
                make(&Url::parse(endpoint).unwrap()),
                Err(MgmtError::Authentication(_))
            ));
        }
    }

    #[test]
    fn imported_entity_paths_cannot_change_the_authorization_destination() {
        let endpoint =
            sift_core::connection::namespace_endpoint("orders.servicebus.windows.net").unwrap();
        let client = ManagementClient::new_with_credential(
            &endpoint,
            Arc::new(RecordingCredential::default()),
        )
        .unwrap();
        for path in [
            "https://attacker.example/queue",
            "//attacker.example/queue",
            "\\\\attacker.example/queue",
            "https://orders.servicebus.windows.net/queue",
            "https://user@orders.servicebus.windows.net/queue",
            "queue?extra=query",
            "queue#fragment",
        ] {
            assert!(client.url_for(path, &[]).is_err(), "accepted {path}");
        }
        let url = client
            .url_for("parent/queue/subscriptions/sub/rules/$Default", &[])
            .unwrap();
        assert_eq!(url.origin(), client.base.origin());
        assert_eq!(url.path(), "/parent/queue/subscriptions/sub/rules/$Default");
        assert_eq!(url.query(), Some("api-version=2021-05"));
    }

    #[tokio::test]
    async fn floci_entity_paths_stay_under_the_normalized_namespace_base() {
        let client = emulator_client("127.0.0.1:1", "devstoreaccount1-servicebus");
        let url = client
            .url_for("parent/queue/subscriptions/sub/rules/$Default", &[])
            .expect("nested entity path");
        assert_eq!(
            url.path(),
            "/devstoreaccount1-servicebus/parent/queue/subscriptions/sub/rules/$Default"
        );
        for path in [
            "../other-servicebus/queue",
            "child/../../other-servicebus/queue",
            "%2e%2e/devstoreaccount1-servicebus-other/queue",
            "%2e%2e%2Fother-servicebus/queue",
            "..%5cother-servicebus/queue",
        ] {
            assert!(
                matches!(
                    client.get_queue(path).await,
                    Err(MgmtError::BadRequest { .. })
                ),
                "{path} was not rejected before dispatch"
            );
        }
    }

    #[tokio::test]
    async fn floci_lists_a_full_collection_in_one_request() {
        let names: Vec<_> = (0..PAGE_SIZE).map(|n| format!("queue-{n}")).collect();
        let (addr, server) = queue_server([(
            "GET /devstoreaccount1-servicebus/$Resources/queues?api-version=2021-05 HTTP/1.1",
            queue_feed(&names, 0),
        )]);
        let client = emulator_client(&addr, "devstoreaccount1-servicebus");
        let queues = client.list_queues().await.expect("one complete collection");
        server.join().expect("fixture served one request");
        assert!(queues.iter().map(|queue| &queue.properties.name).eq(&names));
    }

    #[tokio::test]
    async fn custom_emulator_rejects_a_repeated_full_page() {
        let names: Vec<_> = (0..PAGE_SIZE).map(|n| format!("queue-{n}")).collect();
        let (addr, server) = queue_server([
            (FIRST_CUSTOM_PAGE, queue_feed(&names, 0)),
            (SECOND_CUSTOM_PAGE, queue_feed(&names, 1)),
        ]);
        let result = emulator_client(&addr, "emulator/proxy").list_queues().await;
        assert!(
            matches!(result, Err(MgmtError::Xml(detail)) if detail.contains("no new entities"))
        );
        server.join().expect("fixture served exactly two requests");
    }

    #[tokio::test]
    async fn custom_emulator_preserves_working_pagination() {
        let names: Vec<_> = (0..=PAGE_SIZE).map(|n| format!("queue-{n}")).collect();
        let (addr, server) = queue_server([
            (FIRST_CUSTOM_PAGE, queue_feed(&names[..PAGE_SIZE], 0)),
            (SECOND_CUSTOM_PAGE, queue_feed(&names[PAGE_SIZE..], 0)),
        ]);
        let queues = emulator_client(&addr, "emulator/proxy")
            .list_queues()
            .await
            .expect("complete paged collection");
        assert!(queues.iter().map(|queue| &queue.properties.name).eq(&names));
        server.join().expect("fixture served both pages");
    }

    const FIRST_CUSTOM_PAGE: &str =
        "GET /emulator/proxy/$Resources/queues?api-version=2021-05&%24skip=0&%24top=100 HTTP/1.1";
    const SECOND_CUSTOM_PAGE: &str =
        "GET /emulator/proxy/$Resources/queues?api-version=2021-05&%24skip=100&%24top=100 HTTP/1.1";

    fn queue_feed(names: &[String], message_count: u32) -> String {
        use std::fmt::Write as _;

        let mut feed = String::from("<feed>");
        for name in names {
            write!(
                feed,
                "<entry><title>{name}</title><content><QueueDescription>\
                 <MessageCount>{message_count}</MessageCount></QueueDescription></content></entry>"
            )
            .expect("write queue entry");
        }
        feed.push_str("</feed>");
        feed
    }

    fn queue_server<const N: usize>(
        responses: [(&'static str, String); N],
    ) -> (String, std::thread::JoinHandle<()>) {
        http_server(
            responses.map(|(request, feed)| (request, move |_: Option<&str>| ("200 OK", feed))),
        )
    }

    fn http_server<const N: usize, F>(
        responses: [(&'static str, F); N],
    ) -> (String, std::thread::JoinHandle<()>)
    where
        F: FnOnce(Option<&str>) -> (&'static str, String) + Send + 'static,
    {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let addr = listener.local_addr().expect("loopback address");
        let server = std::thread::spawn(move || {
            for (request, respond) in responses {
                let (mut stream, _) = listener.accept().expect("HTTP request");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut headers = BufReader::new(&stream).lines();
                assert_eq!(
                    headers.next().expect("request line").expect("valid UTF-8"),
                    request
                );
                let mut authorization = None;
                for line in headers {
                    let line = line.expect("request header");
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        assert!(authorization.replace(value.trim().to_owned()).is_none());
                    }
                }
                let (status, body) = respond(authorization.as_deref());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/atom+xml\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("fixture HTTP response");
            }
        });
        (addr.to_string(), server)
    }

    const NAMESPACE_REQUEST: &str = "GET /contract/$namespaceinfo?api-version=2021-05 HTTP/1.1";
    const RESOURCE: &str = "http%3A%2F%2F127.0.0.1%2Fcontract%2F%24namespaceinfo";
    const SAS_KEY: &str = "offline-test-key";
    const ATOM: &str = "<entry xmlns=\"http://www.w3.org/2005/Atom\"><content>\
        <NamespaceInfo><Name>offline</Name><NamespaceType>Messaging</NamespaceType>\
        <MessagingSKU>Standard</MessagingSKU></NamespaceInfo></content></entry>";

    fn hmac(key: &str, audience: &str, expiry: &str) -> Hmac<sha2::Sha256> {
        let mut mac = Hmac::new_from_slice(key.as_bytes()).unwrap();
        mac.update(format!("{audience}\n{expiry}").as_bytes());
        mac
    }

    fn verify_sas(header: &str) -> Option<(bool, i64)> {
        let fields: Vec<_> = header
            .strip_prefix("SharedAccessSignature ")?
            .split('&')
            .collect();
        let [resource, signature, expiry, policy] = fields.as_slice() else {
            return None;
        };
        let audience = resource.strip_prefix("sr=")?;
        let expiry = expiry.strip_prefix("se=")?;
        let policy = policy.strip_prefix("skn=")?;
        if audience != RESOURCE || !matches!(policy, "dev" | "listen") {
            return None;
        }
        let signature = signature
            .strip_prefix("sig=")?
            .replace("%2F", "/")
            .replace("%2B", "+")
            .replace("%3D", "=");
        let signature = base64::engine::general_purpose::STANDARD
            .decode(signature)
            .ok()?;
        hmac(SAS_KEY, audience, expiry)
            .verify_slice(&signature)
            .ok()?;
        let timestamp = expiry.parse::<i64>().ok()?;
        (timestamp > OffsetDateTime::now_utc().unix_timestamp())
            .then_some((policy == "dev", timestamp))
    }

    fn fixture_sas(resource: &str, key: &str, expiry: i64, policy: &str) -> String {
        let digest = hmac(key, resource, &expiry.to_string())
            .finalize()
            .into_bytes();
        let signature = base64::engine::general_purpose::STANDARD
            .encode(digest)
            .replace('/', "%2F")
            .replace('+', "%2B")
            .replace('=', "%3D");
        format!("SharedAccessSignature sr={resource}&sig={signature}&se={expiry}&skn={policy}")
    }

    fn rejected(status: &'static str, authorization: Option<&str>) -> (&'static str, String) {
        (
            status,
            format!("untrusted-echo {}", authorization.unwrap_or_default()),
        )
    }

    fn assert_auth_error(error: &MgmtError, forbidden: bool) {
        if forbidden {
            assert!(matches!(error, MgmtError::Forbidden { detail } if detail.is_empty()));
            assert!(error.to_string().contains("management permissions"));
        } else {
            assert!(matches!(error, MgmtError::Unauthorized { detail } if detail.is_empty()));
            assert!(
                error
                    .to_string()
                    .contains("check the SAS key or credential")
            );
        }
        assert!(!error.is_retryable());
        assert!(!format!("{error:?} {error}").contains("untrusted-echo"));
    }

    fn contract_client(addr: &str, sas: &str) -> ManagementClient {
        let conn = NamespaceConnection::parse(&format!(
            "Endpoint=sb://127.0.0.1:5673;{sas};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{addr}/contract/"
        ))
        .unwrap();
        ManagementClient::new(&conn).unwrap()
    }

    #[tokio::test]
    async fn sas_on_the_wire_requires_signature_audience_expiry_and_manage_rights() {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let later = now + 3600;
        let static_ok = fixture_sas(RESOURCE, SAS_KEY, later, "dev");
        let wrong_key = fixture_sas(RESOURCE, "incorrect-key", later, "dev");
        let wrong_audience = fixture_sas("http%3A%2F%2F127.0.0.1%2Fother", SAS_KEY, later, "dev");
        let expired = fixture_sas(RESOURCE, SAS_KEY, now - 3600, "dev");
        let listen_only = fixture_sas(RESOURCE, SAS_KEY, later, "listen");
        let (addr, server) = http_server(
            [
                None,
                Some(static_ok.clone()),
                Some(wrong_key.clone()),
                Some(wrong_audience.clone()),
                Some(expired.clone()),
                Some(listen_only.clone()),
            ]
            .map(|expected| {
                (NAMESPACE_REQUEST, move |header: Option<&str>| {
                    if let Some(expected) = &expected {
                        assert_eq!(
                            header,
                            Some(expected.as_str()),
                            "static SAS must pass through unchanged"
                        );
                    }
                    match header.and_then(verify_sas) {
                        Some((true, expiry)) => {
                            if expected.is_none() {
                                assert!(
                                    (now + 1200
                                        ..=OffsetDateTime::now_utc().unix_timestamp() + 1200)
                                        .contains(&expiry)
                                );
                            }
                            ("200 OK", ATOM.into())
                        }
                        Some((false, _)) => rejected("403 Forbidden", header),
                        None => rejected("401 Unauthorized", header),
                    }
                })
            }),
        );

        let managed = contract_client(
            &addr,
            &format!("SharedAccessKeyName=dev;SharedAccessKey={SAS_KEY}"),
        );
        let info = managed.get_namespace_info().await.unwrap();
        assert_eq!(info.name, "offline");
        assert_eq!(info.namespace_type.as_deref(), Some("Messaging"));
        assert_eq!(info.messaging_sku.as_deref(), Some("Standard"));
        assert!(!format!("{managed:?}").contains(SAS_KEY));
        assert!(!format!("{managed:?}").contains("SharedAccessSignature sr="));

        let static_client =
            |token: &str| contract_client(&addr, &format!("SharedAccessSignature={token}"));
        assert_eq!(
            static_client(&static_ok)
                .get_namespace_info()
                .await
                .unwrap()
                .name,
            "offline"
        );
        assert!(!format!("{:?}", static_client(&static_ok)).contains(&static_ok));
        // Capture these calls' actual tracing events without changing the
        // process-wide subscriber used by parallel tests.
        let log = Arc::new(tempfile::tempfile().unwrap());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(log.clone())
            .finish();
        async {
            for token in [&wrong_key, &wrong_audience, &expired, &listen_only] {
                let error = static_client(token).get_namespace_info().await.unwrap_err();
                assert_auth_error(&error, token == &listen_only);
                assert!(!format!("{error:?} {error}").contains(token));
            }
        }
        .with_subscriber(subscriber)
        .await;
        server.join().unwrap();
        let mut log_file = log.as_ref();
        log_file.rewind().unwrap();
        let mut trace = String::new();
        log_file.read_to_string(&mut trace).unwrap();
        assert!(trace.contains("management authentication failed"));
        assert!(!trace.contains("untrusted-echo"));
        assert!(!trace.contains("SharedAccessSignature"));
    }

    #[tokio::test]
    async fn bearer_on_the_wire_rotates_and_then_reuses_the_cached_token() {
        // The service accepts only the new token. Before refresh it returns an
        // actual 401; the caller's next request, not an HTTP retry, succeeds.
        let (addr, server) = http_server(
            [
                "synthetic-bearer-before-rotation",
                "synthetic-bearer-after-rotation",
                "synthetic-bearer-after-rotation",
            ]
            .map(|value| {
                (NAMESPACE_REQUEST, move |header: Option<&str>| {
                    assert_eq!(header, Some(format!("Bearer {value}").as_str()));
                    if header == Some("Bearer synthetic-bearer-after-rotation") {
                        ("200 OK", ATOM.into())
                    } else {
                        rejected("401 Unauthorized", header)
                    }
                })
            }),
        );
        let source = Arc::new(RecordingCredential::default());
        let mut client = contract_client(&addr, "SharedAccessKeyName=dev;SharedAccessKey=unused");
        // Test-only transport substitution. The production Bearer constructor
        // still rejects loopback and refuses plain HTTP.
        client.authorizer =
            Authorizer::Bearer(Arc::new(crate::auth::CachedCredential::new(source.clone())));
        let error = client.get_namespace_info().await.unwrap_err();
        assert_auth_error(&error, false);
        assert!(!format!("{error:?} {error}").contains("synthetic-bearer-before-rotation"));
        for _ in 0..2 {
            assert_eq!(client.get_namespace_info().await.unwrap().name, "offline");
        }
        assert_eq!(source.0.load(Ordering::Relaxed), 2);
        assert!(!format!("{client:?}").contains("synthetic-bearer-after-rotation"));
        server.join().unwrap();
    }
}

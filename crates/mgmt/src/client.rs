//! The management HTTP client: request signing, api-version handling, and
//! status-code mapping.

use azure_core::credentials::TokenCredential;
use reqwest::header;
use sift_core::config::RetryConfig;
use sift_core::connection::{Credential, NamespaceConnection};
use sift_core::sas::SasTokenProvider;
use sift_core::secrets::SecretString;
use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher as _;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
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
const ANY_REVISION: header::HeaderValue = header::HeaderValue::from_static("*");

/// A strong validator from a typed GET, bound to the resource that issued it.
#[derive(Debug)]
pub struct EntityRevision {
    path: String,
    url: Url,
    tag: header::HeaderValue,
}

fn is_strong_tag(tag: &header::HeaderValue) -> bool {
    matches!(tag.as_bytes(), [b'"', value @ .., b'"'] if
        value.iter().all(|&byte| byte == 0x21 || byte >= 0x23 && byte != 0x7f))
}
/// Maximum `$top` the service accepts when listing entities.
const PAGE_SIZE: usize = 100;
/// Hard ceiling for any single retry delay (exponential backoff or `Retry-After`).
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const MAX_RETRY_DELAY_MS: u64 = 30_000;

/// Thread-safe handle for live updates to read-only management retry settings.
#[derive(Debug, Clone)]
pub struct SharedRetryConfig(Arc<RwLock<RetryConfig>>);

impl Default for SharedRetryConfig {
    fn default() -> Self {
        Self::new(RetryConfig::default())
    }
}

impl SharedRetryConfig {
    #[must_use]
    pub fn new(config: RetryConfig) -> Self {
        Self(Arc::new(RwLock::new(config.clamped())))
    }

    #[must_use]
    pub fn get(&self) -> RetryConfig {
        *self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set(&self, config: RetryConfig) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config.clamped();
    }
}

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
    retry: SharedRetryConfig,
}

impl ManagementClient {
    pub fn new(conn: &NamespaceConnection) -> Result<Self, MgmtError> {
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(30));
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
            retry: SharedRetryConfig::default(),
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
            .timeout(Duration::from_secs(30))
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self {
            http,
            base,
            authorizer: Authorizer::Bearer(credential),
            unpaged_collections: false,
            retry: SharedRetryConfig::default(),
        })
    }

    /// Configure the retry policy for read-only management `GET` requests.
    #[must_use]
    pub fn with_retry_config(mut self, config: RetryConfig) -> Self {
        self.retry = SharedRetryConfig::new(config);
        self
    }

    /// Attach a shared retry configuration so live settings updates apply immediately.
    #[must_use]
    pub fn with_shared_retry(mut self, retry: SharedRetryConfig) -> Self {
        self.retry = retry;
        self
    }

    /// Update this client's retry policy for subsequent read-only `GET` requests.
    pub fn set_retry_config(&self, config: RetryConfig) {
        self.retry.set(config);
    }

    #[must_use]
    pub fn retry_config(&self) -> RetryConfig {
        self.retry.get()
    }

    // ---- namespace ------------------------------------------------------

    pub(crate) fn management_endpoint(&self) -> &Url {
        &self.base
    }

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

    pub async fn get_queue_for_write(
        &self,
        path: &str,
    ) -> Result<(QueueInfo, EntityRevision), MgmtError> {
        self.read_revision(path, atom::parse_queue).await
    }

    pub(crate) async fn observe_queue(
        &self,
        path: &str,
    ) -> Result<Option<(QueueInfo, Option<EntityRevision>)>, MgmtError> {
        self.observe_entity(path, atom::parse_queue).await
    }

    pub async fn get_queue_once(&self, path: &str) -> Result<QueueInfo, MgmtError> {
        found(atom::parse_queue(&self.get_once(path).await?)?, path)
    }

    pub async fn create_queue(&self, props: &QueueProperties) -> Result<QueueInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::queue_body(props), None)
            .await?;
        let mut queue = returned(atom::parse_queue(&body)?)?;
        props.name.clone_into(&mut queue.properties.name);
        Ok(queue)
    }

    pub async fn update_queue(&self, props: &QueueProperties) -> Result<QueueInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::queue_body(props), Some(&ANY_REVISION))
            .await?;
        let mut queue = returned(atom::parse_queue(&body)?)?;
        props.name.clone_into(&mut queue.properties.name);
        Ok(queue)
    }

    pub async fn delete_queue(&self, path: &str) -> Result<(), MgmtError> {
        self.delete(path, None).await
    }

    pub async fn update_queue_at(
        &self,
        props: &QueueProperties,
        revision: &EntityRevision,
    ) -> Result<QueueInfo, MgmtError> {
        let body = self
            .put_at(&props.name, &write::queue_body(props), revision)
            .await?;
        let mut queue = returned(atom::parse_queue(&body)?)?;
        props.name.clone_into(&mut queue.properties.name);
        Ok(queue)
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

    pub async fn get_topic_for_write(
        &self,
        path: &str,
    ) -> Result<(TopicInfo, EntityRevision), MgmtError> {
        self.read_revision(path, atom::parse_topic).await
    }

    pub(crate) async fn observe_topic(
        &self,
        path: &str,
    ) -> Result<Option<(TopicInfo, Option<EntityRevision>)>, MgmtError> {
        self.observe_entity(path, atom::parse_topic).await
    }

    pub async fn get_topic_once(&self, path: &str) -> Result<TopicInfo, MgmtError> {
        found(atom::parse_topic(&self.get_once(path).await?)?, path)
    }

    pub async fn create_topic(&self, props: &TopicProperties) -> Result<TopicInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::topic_body(props), None)
            .await?;
        let mut topic = returned(atom::parse_topic(&body)?)?;
        props.name.clone_into(&mut topic.properties.name);
        Ok(topic)
    }

    pub async fn update_topic(&self, props: &TopicProperties) -> Result<TopicInfo, MgmtError> {
        let body = self
            .put(&props.name, &write::topic_body(props), Some(&ANY_REVISION))
            .await?;
        let mut topic = returned(atom::parse_topic(&body)?)?;
        props.name.clone_into(&mut topic.properties.name);
        Ok(topic)
    }

    pub async fn delete_topic(&self, path: &str) -> Result<(), MgmtError> {
        self.delete(path, None).await
    }

    pub async fn update_topic_at(
        &self,
        props: &TopicProperties,
        revision: &EntityRevision,
    ) -> Result<TopicInfo, MgmtError> {
        let body = self
            .put_at(&props.name, &write::topic_body(props), revision)
            .await?;
        let mut topic = returned(atom::parse_topic(&body)?)?;
        props.name.clone_into(&mut topic.properties.name);
        Ok(topic)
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

    pub async fn get_subscription_for_write(
        &self,
        topic: &str,
        name: &str,
    ) -> Result<(SubscriptionInfo, EntityRevision), MgmtError> {
        self.read_revision(&subscription_path(topic, name), |body| {
            atom::parse_subscription(body, topic)
        })
        .await
    }

    pub(crate) async fn observe_subscription(
        &self,
        topic: &str,
        name: &str,
    ) -> Result<Option<(SubscriptionInfo, Option<EntityRevision>)>, MgmtError> {
        self.observe_entity(&subscription_path(topic, name), |body| {
            atom::parse_subscription(body, topic)
        })
        .await
    }

    pub async fn create_subscription(
        &self,
        props: &SubscriptionProperties,
    ) -> Result<SubscriptionInfo, MgmtError> {
        let path = subscription_path(&props.topic, &props.name);
        let body = self
            .put(&path, &write::subscription_body(props), None)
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
            .put(&path, &write::subscription_body(props), Some(&ANY_REVISION))
            .await?;
        let mut sub = returned(atom::parse_subscription(&body, &props.topic)?)?;
        props.name.clone_into(&mut sub.properties.name);
        Ok(sub)
    }

    pub async fn delete_subscription(&self, topic: &str, name: &str) -> Result<(), MgmtError> {
        self.delete(&subscription_path(topic, name), None).await
    }

    pub async fn update_subscription_at(
        &self,
        props: &SubscriptionProperties,
        revision: &EntityRevision,
    ) -> Result<SubscriptionInfo, MgmtError> {
        let path = subscription_path(&props.topic, &props.name);
        let body = self
            .put_at(&path, &write::subscription_body(props), revision)
            .await?;
        let mut subscription = returned(atom::parse_subscription(&body, &props.topic)?)?;
        props.name.clone_into(&mut subscription.properties.name);
        Ok(subscription)
    }

    pub async fn delete_at(&self, revision: &EntityRevision) -> Result<(), MgmtError> {
        let tag = self.match_revision(&revision.path, revision)?;
        self.delete(&revision.path, Some(tag)).await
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
        let body = self.put(&path, &write::rule_body(props), None).await?;
        returned(atom::parse_rule(&body, &props.topic, &props.subscription)?)
    }

    pub async fn delete_rule(&self, topic: &str, sub: &str, name: &str) -> Result<(), MgmtError> {
        self.delete(
            &format!("{}/rules/{name}", subscription_path(topic, sub)),
            None,
        )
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

    /// Perform an idempotent read-only `GET` with bounded retries on retryable
    /// failures. Mutating `PUT` and `DELETE` calls deliberately bypass this loop.
    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<String, MgmtError> {
        self.get_with_retry(path, query, self.retry.get())
            .await
            .map(|(body, _)| body)
    }

    async fn get_once(&self, path: &str) -> Result<String, MgmtError> {
        self.get_with_retry(
            path,
            &[],
            RetryConfig {
                count: 0,
                ..self.retry.get()
            },
        )
        .await
        .map(|(body, _)| body)
    }

    async fn read_revision<T>(
        &self,
        path: &str,
        parse: impl FnOnce(&str) -> Result<Option<T>, MgmtError>,
    ) -> Result<(T, EntityRevision), MgmtError> {
        let (body, tag) = self.get_with_retry(path, &[], self.retry.get()).await?;
        let entity = found(parse(&body)?, path)?;
        let tag = tag
            .filter(is_strong_tag)
            .ok_or(MgmtError::RevisionUnavailable)?;
        Ok((
            entity,
            EntityRevision {
                path: path.to_owned(),
                url: self.url_for(path, &[])?,
                tag,
            },
        ))
    }

    async fn observe_entity<T>(
        &self,
        path: &str,
        parse: impl FnOnce(&str) -> Result<Option<T>, MgmtError>,
    ) -> Result<Option<(T, Option<EntityRevision>)>, MgmtError> {
        let (body, etag) = match self.get_with_retry(path, &[], self.retry.get()).await {
            Ok(response) => response,
            Err(MgmtError::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(entity) = parse(&body)? else {
            return if atom::is_empty_feed(&body)? {
                Ok(None)
            } else {
                Err(MgmtError::Xml(
                    "the response did not identify the requested entity type".into(),
                ))
            };
        };
        let url = self.url_for(path, &[])?;
        let revision = etag.filter(is_strong_tag).map(|tag| EntityRevision {
            path: path.to_owned(),
            url,
            tag,
        });
        Ok(Some((entity, revision)))
    }

    async fn get_with_retry(
        &self,
        path: &str,
        query: &[(&str, String)],
        retry: RetryConfig,
    ) -> Result<(String, Option<header::HeaderValue>), MgmtError> {
        let url = self.url_for(path, query)?;
        let resource_uri = Self::resource_uri(&url);
        let retry = retry.clamped();
        let mut attempt = 0u32;

        loop {
            tracing::debug!(%url, attempt, "management GET");
            let auth = self.authorizer.header_value(&resource_uri).await?;
            let (err, retry_after) = match self
                .http
                .get(url.clone())
                .header(header::AUTHORIZATION, auth)
                .send()
                .await
            {
                Ok(response) => {
                    let retry_after = (!response.status().is_success())
                        .then(|| parse_retry_after(response.headers(), OffsetDateTime::now_utc()))
                        .flatten();
                    let tag = response.headers().get(header::ETAG).cloned();
                    match Self::read_body(path, response).await {
                        Ok(body) => return Ok((body, tag)),
                        Err(err) => (err, retry_after),
                    }
                }
                Err(err) => (MgmtError::Http(err), None),
            };
            if attempt >= retry.count || !err.is_retryable() {
                return Err(err);
            }
            let delay = retry_delay(attempt, retry, retry_after, random_u64(attempt));
            attempt += 1;
            tracing::debug!(
                %url,
                retry = attempt,
                max_retries = retry.count,
                delay_ms = delay.as_millis(),
                error = %err,
                "retrying read-only management GET"
            );
            tokio::time::sleep(delay).await;
        }
    }

    fn match_revision<'a>(
        &self,
        path: &str,
        revision: &'a EntityRevision,
    ) -> Result<&'a header::HeaderValue, MgmtError> {
        if self.url_for(path, &[])? != revision.url {
            return Err(MgmtError::StaleRevision);
        }
        Ok(&revision.tag)
    }

    async fn put_at(
        &self,
        path: &str,
        body: &str,
        revision: &EntityRevision,
    ) -> Result<String, MgmtError> {
        self.put(path, body, Some(self.match_revision(path, revision)?))
            .await
    }

    /// PUT an ATOM entry. Conditional updates use the strong tag from a
    /// typed read; the desktop's existing unconditional updates use `*`.
    ///
    /// Safety invariant: mutating `PUT` requests are never auto-retried.
    async fn put(
        &self,
        path: &str,
        body: &str,
        if_match: Option<&header::HeaderValue>,
    ) -> Result<String, MgmtError> {
        let url = self.url_for(path, &[])?;
        tracing::debug!(%url, conditional = if_match.is_some(), "management PUT");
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
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        Self::read_body(path, request.send().await?).await
    }

    /// Safety invariant: mutating `DELETE` requests are never auto-retried.
    async fn delete(
        &self,
        path: &str,
        if_match: Option<&header::HeaderValue>,
    ) -> Result<(), MgmtError> {
        let url = self.url_for(path, &[])?;
        tracing::debug!(%url, "management DELETE");
        let mut request = self.http.delete(url.clone()).header(
            header::AUTHORIZATION,
            self.authorizer
                .header_value(&Self::resource_uri(&url))
                .await?,
        );
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let response = request.send().await?;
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

/// Parse an HTTP `Retry-After` header (RFC 9110 §10.2.3: delay-seconds or
/// IMF-fixdate) and cap it at [`MAX_RETRY_DELAY`].
fn parse_retry_after(headers: &header::HeaderMap, now: OffsetDateTime) -> Option<Duration> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.bytes().all(|byte| byte.is_ascii_digit()) {
        let secs = raw.parse::<u64>().unwrap_or(u64::MAX);
        return Some(Duration::from_secs(secs).min(MAX_RETRY_DELAY));
    }
    let retry_at = OffsetDateTime::parse(raw, &Rfc2822).ok()?;
    let delta = retry_at - now;
    if delta.is_negative() {
        return Some(Duration::ZERO);
    }
    Some(delta.unsigned_abs().min(MAX_RETRY_DELAY))
}

/// Compute the wait before retry `attempt` (0-indexed): honors a valid capped
/// `Retry-After` header when present, otherwise applies bounded exponential
/// backoff with equal jitter in `[exp / 2, exp]`.
fn retry_delay(
    attempt: u32,
    config: RetryConfig,
    retry_after: Option<Duration>,
    jitter_seed: u64,
) -> Duration {
    if let Some(delay) = retry_after {
        return delay.min(MAX_RETRY_DELAY);
    }
    let base_ms = config.clamped().backoff_ms;
    let factor = 1u64 << attempt.min(16);
    let exp_ms = base_ms.saturating_mul(factor).min(MAX_RETRY_DELAY_MS);
    let half = exp_ms / 2;
    let span = exp_ms - half;
    let jitter = jitter_seed % span.saturating_add(1);
    Duration::from_millis(half.saturating_add(jitter))
}

fn random_u64(attempt: u32) -> u64 {
    RandomState::new().hash_one(attempt)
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

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fmt::Write as _;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::time::Instant;

    const NAMESPACE_ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<entry xmlns="http://www.w3.org/2005/Atom">
  <title>retry-ns</title>
  <content type="application/xml">
    <NamespaceInfo xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
      <Name>retry-ns</Name>
      <NamespaceType>Messaging</NamespaceType>
      <MessagingSKU>Standard</MessagingSKU>
    </NamespaceInfo>
  </content>
</entry>"#;

    struct ScriptedResponse {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: String,
    }

    impl ScriptedResponse {
        fn new(status: &'static str, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
            }
        }

        fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
            self.headers.push((name, value.into()));
            self
        }
    }

    struct ScriptedServer {
        addr: String,
        requests: Arc<Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ScriptedServer {
        fn start(responses: Vec<ScriptedResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(false).unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let mut queue = VecDeque::from(responses);

            let handle = std::thread::spawn(move || {
                while let Some(reply) = queue.pop_front() {
                    let (mut stream, _) = listener.accept().unwrap();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    reader.read_line(&mut request_line).unwrap();
                    recorded
                        .lock()
                        .unwrap()
                        .push(request_line.trim_end().to_owned());

                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    if content_length > 0 {
                        let mut discard = vec![0u8; content_length];
                        let _ = reader.read_exact(&mut discard);
                    }

                    let mut head = format!(
                        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.body.len()
                    );
                    for (name, value) in &reply.headers {
                        let _ = write!(head, "{name}: {value}\r\n");
                    }
                    head.push_str("\r\n");
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(reply.body.as_bytes()).unwrap();
                    stream.flush().unwrap();
                }
            });

            Self {
                addr,
                requests,
                handle: Some(handle),
            }
        }

        fn client(&self, retry: RetryConfig) -> ManagementClient {
            let conn = NamespaceConnection::parse(&format!(
                "Endpoint=sb://127.0.0.1:5673;SharedAccessKeyName=dev;SharedAccessKey=devkey;\
                 UseDevelopmentEmulator=true;ManagementEndpoint=http://{}/",
                self.addr
            ))
            .unwrap();
            ManagementClient::new(&conn)
                .unwrap()
                .with_retry_config(retry)
        }

        fn finish(mut self) -> Vec<String> {
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
            self.requests.lock().unwrap().clone()
        }
    }

    fn import_review_fixture() -> (crate::transfer::NamespaceExport, Vec<ScriptedResponse>) {
        use crate::RuleFilter;
        use crate::transfer::NamespaceExport;

        let existing_topic = TopicProperties {
            name: "order-events".into(),
            max_size_in_megabytes: 1024,
            ..TopicProperties::default()
        };
        let subscription = SubscriptionProperties {
            topic: existing_topic.name.clone(),
            name: "notifications".into(),
            ..SubscriptionProperties::default()
        };
        let existing_rule = RuleProperties {
            topic: existing_topic.name.clone(),
            subscription: subscription.name.clone(),
            name: "schema-gate".into(),
            filter: RuleFilter::Sql {
                expression: "schemaVersion = 2".into(),
            },
            action: Some("SET checked = true".into()),
        };
        let reply = |name: &str, body: String| {
            ScriptedResponse::new(
                "200 OK",
                body.replacen("<content", &format!("<title>{name}</title><content"), 1),
            )
        };
        let script = vec![
            ScriptedResponse::new("404 Not Found", ""),
            ScriptedResponse::new("200 OK", r#"<feed xmlns="http://www.w3.org/2005/Atom"/>"#),
            reply(&existing_topic.name, write::topic_body(&existing_topic))
                .with_header("ETag", "\"observed-topic\""),
            reply(&subscription.name, write::subscription_body(&subscription)),
            reply(&existing_rule.name, write::rule_body(&existing_rule)),
        ];
        let data = NamespaceExport {
            queues: ["orders-hold", "settlement-audit"]
                .map(|name| QueueProperties {
                    name: name.into(),
                    ..QueueProperties::default()
                })
                .to_vec(),
            topics: vec![TopicProperties {
                max_size_in_megabytes: 2048,
                ..existing_topic
            }],
            subscriptions: vec![subscription],
            rules: vec![RuleProperties {
                filter: RuleFilter::Sql {
                    expression: "schemaVersion = 3".into(),
                },
                ..existing_rule
            }],
            ..NamespaceExport::default()
        };
        (data, script)
    }

    #[tokio::test]
    async fn namespace_review_only_reads_and_blocks_changed_rules_on_overwrite() {
        use crate::transfer::{ImportBlock, ImportDecision, ImportPolicy, review_import};

        for policy in [ImportPolicy::Skip, ImportPolicy::Overwrite] {
            let (data, responses) = import_review_fixture();
            let server = ScriptedServer::start(responses);
            let client = server.client(RetryConfig::default());
            let review = review_import(&client, &data, policy).await.unwrap();
            let (topic, rule) = match policy {
                ImportPolicy::Skip => (ImportDecision::Skip, ImportDecision::Skip),
                ImportPolicy::Overwrite => (
                    ImportDecision::Update,
                    ImportDecision::Blocked(ImportBlock::RuleReplacementUnavailable),
                ),
            };
            let actual: Vec<_> = review.rows().iter().map(|row| row.decision).collect();
            assert_eq!(
                actual,
                [
                    ImportDecision::Create,
                    ImportDecision::Create,
                    topic,
                    ImportDecision::Unchanged,
                    rule,
                ]
            );
            assert_eq!(review.can_apply(), policy == ImportPolicy::Skip);
            // Closing review is enough to cancel; no mutation command was dispatched.
            drop(review);
            let requests = server.finish();
            assert_eq!(requests.len(), 5);
            assert!(requests.iter().all(|request| request.starts_with("GET ")));
        }
    }

    #[tokio::test]
    async fn namespace_review_requires_the_generated_default_to_match_the_export() {
        use crate::model::{RuleFilter, RuleProperties, SubscriptionProperties};
        use crate::transfer::{
            ImportBlock, ImportDecision, ImportPolicy, NamespaceExport, review_import,
        };

        for initial in [None, Some(RuleFilter::False), Some(RuleFilter::True)] {
            let mut data = NamespaceExport {
                subscriptions: vec![SubscriptionProperties {
                    topic: "events".into(),
                    name: "worker".into(),
                    ..SubscriptionProperties::default()
                }],
                rules: vec![RuleProperties {
                    topic: "events".into(),
                    subscription: "worker".into(),
                    name: "named-filter".into(),
                    filter: RuleFilter::False,
                    action: None,
                }],
                ..NamespaceExport::default()
            };
            let supported = initial == Some(RuleFilter::True);
            if let Some(filter) = initial {
                data.rules.push(RuleProperties {
                    name: "$Default".into(),
                    filter,
                    ..data.rules[0].clone()
                });
            }
            let server = ScriptedServer::start(vec![
                ScriptedResponse::new("404 Not Found", ""),
                ScriptedResponse::new("404 Not Found", ""),
            ]);
            let client = server.client(RetryConfig::default());
            let plan = review_import(&client, &data, ImportPolicy::Overwrite)
                .await
                .unwrap();
            assert_eq!(plan.can_apply(), supported);
            assert_eq!(
                plan.rows()[0].decision,
                if supported {
                    ImportDecision::Create
                } else {
                    ImportDecision::Blocked(ImportBlock::InitialRuleUnavailable)
                }
            );
            if supported {
                assert_eq!(plan.rows()[2].decision, ImportDecision::BrokerDefault);
            }
            assert!(
                server
                    .finish()
                    .iter()
                    .all(|request| request.starts_with("GET "))
            );
        }
    }

    #[tokio::test]
    async fn namespace_review_warns_when_forwarding_destination_would_be_created_later() {
        use crate::transfer::{
            ImportBlock, ImportDecision, ImportPolicy, NamespaceExport, review_import,
        };

        let data = NamespaceExport {
            queues: vec![QueueProperties {
                name: "orders".into(),
                forward_to: Some("events".into()),
                ..QueueProperties::default()
            }],
            topics: vec![TopicProperties {
                name: "events".into(),
                ..TopicProperties::default()
            }],
            ..NamespaceExport::default()
        };
        let server = ScriptedServer::start(vec![
            ScriptedResponse::new("404 Not Found", ""),
            ScriptedResponse::new("404 Not Found", ""),
        ]);
        let client = server.client(RetryConfig::default());
        let plan = review_import(&client, &data, ImportPolicy::Skip)
            .await
            .unwrap();
        assert_eq!(
            plan.rows()[0].decision,
            ImportDecision::Blocked(ImportBlock::ForwardingTargetMissing)
        );
        assert!(!plan.can_apply());
        assert!(
            server
                .finish()
                .iter()
                .all(|request| request.starts_with("GET "))
        );
    }

    #[tokio::test]
    async fn overwrite_recognizes_the_generated_match_all_default() {
        use crate::transfer::{ImportDecision, ImportPolicy, review_import};

        let (mut data, mut responses) = import_review_fixture();
        let rule = &mut data.rules[0];
        rule.name = "$Default".into();
        rule.filter = crate::RuleFilter::True;
        rule.action = None;
        responses[4] = ScriptedResponse::new(
            "200 OK",
            write::rule_body(rule).replacen("<content", "<title>$Default</title><content", 1),
        );
        rule.filter = crate::RuleFilter::Sql {
            expression: "1 = 1".into(),
        };
        rule.action = Some(String::new());
        let server = ScriptedServer::start(responses);
        let client = server.client(RetryConfig::default());
        let plan = review_import(&client, &data, ImportPolicy::Overwrite)
            .await
            .unwrap();
        assert_eq!(plan.rows()[4].decision, ImportDecision::Unchanged);
        assert!(
            server
                .finish()
                .iter()
                .all(|request| request.starts_with("GET "))
        );
    }

    #[tokio::test]
    async fn missing_rule_parent_blocks_unrelated_queue_creation() {
        use crate::transfer::{ImportPolicy, ImportResult, apply_reviewed_import, review_import};

        let (mut data, _) = import_review_fixture();
        data.queues.truncate(1);
        data.topics.clear();
        data.subscriptions.clear();
        let server = ScriptedServer::start(vec![
            ScriptedResponse::new("404 Not Found", ""),
            ScriptedResponse::new("404 Not Found", ""),
        ]);
        let client = server.client(RetryConfig::default());
        let review = review_import(&client, &data, ImportPolicy::Skip)
            .await
            .unwrap();
        assert!(!review.can_apply());
        let receipt = apply_reviewed_import(&client, review, None).await.unwrap();
        assert!(
            receipt
                .rows
                .iter()
                .all(|row| row.result == ImportResult::NotAttempted)
        );
        assert!(
            server
                .finish()
                .iter()
                .all(|request| request.starts_with("GET "))
        );
    }

    #[tokio::test]
    async fn reviewed_import_keeps_a_partial_receipt_and_does_not_retry_denials() {
        use crate::transfer::{ImportPolicy, ImportResult, apply_reviewed_import, review_import};

        let (data, mut responses) = import_review_fixture();
        responses.push(ScriptedResponse::new(
            "201 Created",
            write::queue_body(&data.queues[0]),
        ));
        responses.push(ScriptedResponse::new("403 Forbidden", "fixture denial"));
        let server = ScriptedServer::start(responses);
        let client = server.client(RetryConfig::default());
        let review = review_import(&client, &data, ImportPolicy::Skip)
            .await
            .unwrap();
        let receipt = apply_reviewed_import(&client, review, None).await.unwrap();
        let actual: Vec<_> = receipt.rows.iter().map(|row| row.result).collect();
        assert_eq!(
            actual,
            [
                ImportResult::Created,
                ImportResult::Denied,
                ImportResult::Skipped,
                ImportResult::Unchanged,
                ImportResult::Skipped,
            ]
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 7);
        assert!(requests[5].starts_with("PUT /orders-hold?"));
        assert!(requests[6].starts_with("PUT /settlement-audit?"));
    }

    #[tokio::test]
    async fn namespace_overwrite_ignores_case_only_rule_addresses() {
        use crate::model::RuleFilter;
        use crate::transfer::{ImportDecision, ImportPolicy, review_import};

        let (mut data, responses) = import_review_fixture();
        data.rules[0].name.make_ascii_uppercase();
        data.rules[0].filter = RuleFilter::Sql {
            expression: "schemaVersion = 2".into(),
        };
        let server = ScriptedServer::start(responses);
        let client = server.client(RetryConfig::default());
        let plan = review_import(&client, &data, ImportPolicy::Overwrite)
            .await
            .unwrap();
        assert_eq!(plan.rows()[4].decision, ImportDecision::Unchanged);
        assert!(plan.can_apply());
        assert!(
            server
                .finish()
                .iter()
                .all(|request| request.starts_with("GET "))
        );
    }

    #[test]
    fn parse_retry_after_handles_delay_seconds_http_date_caps_and_invalid() {
        let now = OffsetDateTime::parse("Wed, 21 Oct 2026 07:28:00 GMT", &Rfc2822).unwrap();
        let headers_with = |val: &str| {
            let mut map = header::HeaderMap::new();
            map.insert(header::RETRY_AFTER, val.parse().unwrap());
            map
        };

        assert_eq!(
            parse_retry_after(&headers_with("0"), now),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_retry_after(&headers_with("4"), now),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            parse_retry_after(&headers_with("3600"), now),
            Some(MAX_RETRY_DELAY)
        );
        assert_eq!(
            parse_retry_after(&headers_with("999999999999999999999999999"), now),
            Some(MAX_RETRY_DELAY)
        );
        assert_eq!(
            parse_retry_after(&headers_with("Wed, 21 Oct 2026 07:28:07 GMT"), now),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            parse_retry_after(&headers_with("Wed, 21 Oct 2026 08:28:00 GMT"), now),
            Some(MAX_RETRY_DELAY)
        );
        assert_eq!(
            parse_retry_after(&headers_with("Wed, 21 Oct 2026 07:27:00 GMT"), now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after(&headers_with("-5"), now), None);
        assert_eq!(parse_retry_after(&headers_with("soon"), now), None);
        assert_eq!(parse_retry_after(&header::HeaderMap::new(), now), None);
    }

    #[test]
    fn retry_delay_applies_bounded_exponential_backoff_jitter_and_retry_after_cap() {
        let cfg = RetryConfig {
            count: 5,
            backoff_ms: 500,
        };
        // Attempt 0 -> exp 500ms -> [250ms, 500ms]
        assert_eq!(retry_delay(0, cfg, None, 0), Duration::from_millis(250));
        assert_eq!(retry_delay(0, cfg, None, 250), Duration::from_millis(500));
        // Attempt 1 -> exp 1000ms -> [500ms, 1000ms]
        let a1 = retry_delay(1, cfg, None, 123);
        assert!((Duration::from_millis(500)..=Duration::from_millis(1000)).contains(&a1));
        // Attempt 2 -> exp 2000ms -> [1000ms, 2000ms]
        let a2 = retry_delay(2, cfg, None, 999);
        assert!((Duration::from_millis(1000)..=Duration::from_millis(2000)).contains(&a2));
        // Large attempt caps cleanly at MAX_RETRY_DELAY without overflow
        let capped = retry_delay(99, cfg, None, u64::MAX);
        assert!((Duration::from_secs(15)..=MAX_RETRY_DELAY).contains(&capped));
        // Explicit Retry-After takes precedence and is capped at MAX_RETRY_DELAY
        assert_eq!(
            retry_delay(0, cfg, Some(Duration::from_secs(2)), 0),
            Duration::from_secs(2)
        );
        assert_eq!(
            retry_delay(0, cfg, Some(Duration::from_secs(120)), 0),
            MAX_RETRY_DELAY
        );
    }

    #[tokio::test]
    async fn get_retries_429_without_retry_after_and_503_until_success() {
        let server = ScriptedServer::start(vec![
            ScriptedResponse::new("429 Too Many Requests", "throttled"),
            ScriptedResponse::new("503 Service Unavailable", "busy"),
            ScriptedResponse::new("200 OK", NAMESPACE_ATOM),
        ]);
        let client = server.client(RetryConfig {
            count: 3,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        });

        let info = client.get_namespace_info().await.unwrap();
        assert_eq!(info.name, "retry-ns");

        let seen = server.finish();
        assert_eq!(seen.len(), 3);
        assert!(
            seen.iter()
                .all(|req| req.starts_with("GET /$namespaceinfo"))
        );
    }

    #[tokio::test]
    async fn get_honors_retry_after_on_429() {
        // Retry-After: 0 bypasses a large configured backoff (5000ms).
        let fast_server = ScriptedServer::start(vec![
            ScriptedResponse::new("429 Too Many Requests", "throttled")
                .with_header("Retry-After", "0"),
            ScriptedResponse::new("200 OK", NAMESPACE_ATOM),
        ]);
        let fast_client = fast_server.client(RetryConfig {
            count: 2,
            backoff_ms: 5_000,
        });
        let started = Instant::now();
        let info = fast_client.get_namespace_info().await.unwrap();
        assert_eq!(info.name, "retry-ns");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Retry-After: 0 should bypass the 5s backoff (took {:?})",
            started.elapsed()
        );
        assert_eq!(fast_server.finish().len(), 2);

        // Retry-After: 1 waits ~1s even when base backoff is only 50ms.
        let slow_server = ScriptedServer::start(vec![
            ScriptedResponse::new("429 Too Many Requests", "throttled")
                .with_header("Retry-After", "1"),
            ScriptedResponse::new("200 OK", NAMESPACE_ATOM),
        ]);
        let slow_client = slow_server.client(RetryConfig {
            count: 2,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        });
        let started = Instant::now();
        let info = slow_client.get_namespace_info().await.unwrap();
        assert_eq!(info.name, "retry-ns");
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "Retry-After: 1 must be honored (took {:?})",
            started.elapsed()
        );
        assert_eq!(slow_server.finish().len(), 2);
    }

    #[tokio::test]
    async fn get_respects_retry_count_zero_budget_exhaustion_and_non_retryable_errors() {
        // Budget exhausted: count = 2 => 3 total attempts (1 initial + 2 retries).
        let exhausted = ScriptedServer::start(vec![
            ScriptedResponse::new("503 Service Unavailable", "busy-1"),
            ScriptedResponse::new("503 Service Unavailable", "busy-2"),
            ScriptedResponse::new("503 Service Unavailable", "busy-3"),
        ]);
        let err = exhausted
            .client(RetryConfig {
                count: 2,
                backoff_ms: RetryConfig::MIN_BACKOFF_MS,
            })
            .get_namespace_info()
            .await
            .unwrap_err();
        assert!(matches!(err, MgmtError::Throttled { .. }));
        assert_eq!(exhausted.finish().len(), 3);

        // count = 0 disables retries completely.
        let disabled = ScriptedServer::start(vec![ScriptedResponse::new(
            "503 Service Unavailable",
            "busy",
        )]);
        let err = disabled
            .client(RetryConfig {
                count: 0,
                backoff_ms: RetryConfig::MIN_BACKOFF_MS,
            })
            .get_namespace_info()
            .await
            .unwrap_err();
        assert!(matches!(err, MgmtError::Throttled { .. }));
        assert_eq!(disabled.finish().len(), 1);

        // Non-retryable 404 fails on the first attempt even with retries enabled.
        let not_found = ScriptedServer::start(vec![ScriptedResponse::new("404 Not Found", "")]);
        let err = not_found
            .client(RetryConfig {
                count: 3,
                backoff_ms: RetryConfig::MIN_BACKOFF_MS,
            })
            .get_queue("missing")
            .await
            .unwrap_err();
        assert!(matches!(err, MgmtError::NotFound { .. }));
        assert_eq!(not_found.finish().len(), 1);
    }

    #[tokio::test]
    async fn put_and_delete_never_retry_on_429_or_503() {
        let retry = RetryConfig {
            count: 3,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        };
        let props = QueueProperties {
            name: "orders".into(),
            ..QueueProperties::default()
        };

        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            // Create (PUT without If-Match) must send exactly 1 request.
            let create_server = ScriptedServer::start(vec![
                ScriptedResponse::new(status, "throttled").with_header("Retry-After", "0"),
            ]);
            let err = create_server
                .client(retry)
                .create_queue(&props)
                .await
                .unwrap_err();
            assert!(matches!(err, MgmtError::Throttled { .. }));
            let seen = create_server.finish();
            assert_eq!(seen.len(), 1, "PUT create must never retry on {status}");
            assert!(seen[0].starts_with("PUT /orders"));

            // Update (PUT with If-Match) must send exactly 1 request.
            let update_server = ScriptedServer::start(vec![
                ScriptedResponse::new(status, "throttled").with_header("Retry-After", "0"),
            ]);
            let err = update_server
                .client(retry)
                .update_queue(&props)
                .await
                .unwrap_err();
            assert!(matches!(err, MgmtError::Throttled { .. }));
            let seen = update_server.finish();
            assert_eq!(seen.len(), 1, "PUT update must never retry on {status}");
            assert!(seen[0].starts_with("PUT /orders"));

            // Delete (DELETE) must send exactly 1 request.
            let delete_server = ScriptedServer::start(vec![
                ScriptedResponse::new(status, "throttled").with_header("Retry-After", "0"),
            ]);
            let err = delete_server
                .client(retry)
                .delete_queue("orders")
                .await
                .unwrap_err();
            assert!(matches!(err, MgmtError::Throttled { .. }));
            let seen = delete_server.finish();
            assert_eq!(seen.len(), 1, "DELETE must never retry on {status}");
            assert!(seen[0].starts_with("DELETE /orders"));
        }
    }

    #[tokio::test]
    async fn shared_retry_config_updates_existing_client_live() {
        let server = ScriptedServer::start(vec![
            ScriptedResponse::new("503 Service Unavailable", "initial-no-retry"),
            ScriptedResponse::new("503 Service Unavailable", "retried-after-live-update"),
            ScriptedResponse::new("200 OK", NAMESPACE_ATOM),
        ]);
        let shared = SharedRetryConfig::new(RetryConfig {
            count: 0,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        });
        let client = server
            .client(RetryConfig::default())
            .with_shared_retry(shared.clone());

        // With count = 0, first GET fails immediately.
        assert!(matches!(
            client.get_namespace_info().await,
            Err(MgmtError::Throttled { .. })
        ));

        // Update live on the shared handle: next GET retries across 503 and succeeds.
        shared.set(RetryConfig {
            count: 2,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        });
        let info = client.get_namespace_info().await.unwrap();
        assert_eq!(info.name, "retry-ns");
        assert_eq!(server.finish().len(), 3);
    }
}

use std::net::SocketAddr;

use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, ListenerConnectionHandle, ListenerSessionHandle, SaslAnonymousMechanism,
    SessionAcceptor,
};
use fe2o3_amqp::{Receiver, Sender};
use tokio::net::TcpListener;

use super::peek_peer::{authorize, authorize_scoped, replies, requests};

pub(super) struct WireLink {
    _connection: ListenerConnectionHandle,
    session: ListenerSessionHandle,
    auth: Receiver,
    auth_replies: Sender,
    address: SocketAddr,
    encoded_scope: Option<&'static str>,
}

pub(super) struct EntityLink<T> {
    pub(super) deliveries: T,
    pub(super) requests: Receiver,
    pub(super) replies: Sender,
}

impl WireLink {
    pub(super) async fn accept(listener: &TcpListener) -> Self {
        let address = listener.local_addr().unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut connection = ConnectionAcceptor::builder()
            .container_id("sift-cli-wire-fixture")
            .sasl_acceptor(SaslAnonymousMechanism::new())
            .build()
            .accept(stream)
            .await
            .unwrap();
        let mut session = SessionAcceptor::new()
            .accept(&mut connection)
            .await
            .unwrap();
        let auth = requests(&mut session, "$cbs").await;
        let auth_replies = replies(&mut session, "$cbs").await;
        Self {
            _connection: connection,
            session,
            auth,
            auth_replies,
            address,
            encoded_scope: None,
        }
    }

    pub(super) fn use_scope(&mut self, encoded_entity: &'static str) {
        self.encoded_scope = Some(encoded_entity);
    }

    pub(super) async fn refuse_scope(&mut self, path: &str, status: u16) {
        let entity = format!("amqp://{}/{path}", self.address);
        authorize_scoped(
            &mut self.auth,
            &mut self.auth_replies,
            &entity,
            self.encoded_scope.unwrap(),
            status,
        )
        .await;
    }

    pub(super) async fn assert_no_attach(&mut self) {
        assert!(
            !matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    self.session.next_incoming_attach()
                )
                .await,
                Ok(Some(_))
            ),
            "unexpected messaging link after grant denial"
        );
    }

    pub(super) async fn accept_publisher(&mut self, path: &str) -> EntityLink<Receiver> {
        let entity = self.authorize(path).await;
        let deliveries = requests(&mut self.session, &entity).await;
        self.management(path, deliveries).await
    }

    pub(super) async fn accept_reader(&mut self, path: &str) -> EntityLink<Sender> {
        let entity = self.authorize(path).await;
        let deliveries = replies(&mut self.session, &entity).await;
        self.management(path, deliveries).await
    }

    pub(super) async fn next_attach(&mut self) -> bool {
        self.session.next_incoming_attach().await.is_some()
    }

    async fn authorize(&mut self, path: &str) -> String {
        let entity = format!("amqp://{}/{path}", self.address);
        if let Some(scope) = self.encoded_scope {
            authorize_scoped(&mut self.auth, &mut self.auth_replies, &entity, scope, 202).await;
        } else {
            authorize(&mut self.auth, &mut self.auth_replies, &entity).await;
        }
        entity
    }

    async fn management<T>(&mut self, entity: &str, deliveries: T) -> EntityLink<T> {
        let path = format!("{entity}/$management");
        self.authorize(&path).await;
        let requests = requests(&mut self.session, &path).await;
        let replies = replies(&mut self.session, &path).await;
        EntityLink {
            deliveries,
            requests,
            replies,
        }
    }
}

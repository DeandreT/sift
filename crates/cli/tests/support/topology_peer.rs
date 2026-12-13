use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};

use sift_core::connection::NamespaceConnection;

use super::{
    Fixture, NAMESPACE_ATOM, WAIT, assert_topology_lifecycle, loopback_secret,
    read_management_request, value, write_management_reply,
};

const QUEUE: &str = "/orders";
const TOPIC: &str = "/orders-topic";
const SUB: &str = "/orders-topic/subscriptions/workers";
const RULES: &str = "/orders-topic/subscriptions/workers/rules";

struct Entity {
    revision: String,
    atom: String,
}

#[derive(Default)]
struct Peer {
    entities: HashMap<String, Entity>,
    revision: u32,
    writes: Vec<(String, String, Option<String>)>,
}

impl Peer {
    fn request(&mut self, mut stream: TcpStream) {
        let request = read_management_request(&stream);
        let mut words = request.line.split_whitespace();
        let method = words.next().unwrap();
        let (path, _) = words.next().unwrap().split_once('?').unwrap();
        if method == "GET" {
            self.read(&mut stream, path);
            return;
        }
        let description = match path {
            QUEUE => "QueueDescription",
            TOPIC => "TopicDescription",
            SUB => "SubscriptionDescription",
            _ => panic!("unexpected topology write: {method} {path}"),
        };
        let precondition = request.headers.get("if-match");
        let current = self.entities.get(path).map(|entity| &entity.revision);
        assert_eq!(precondition, current, "{method} {path}");
        self.writes
            .push((method.to_owned(), path.to_owned(), precondition.cloned()));
        match method {
            "PUT" => {
                assert!(path != SUB || self.entities.contains_key(TOPIC));
                assert!(request.body.contains(&format!("<{description} ")));
                let (_, name) = path.rsplit_once('/').unwrap();
                // The PUT has no title. Return the submitted properties under
                // the exact resource name and a fresh strong revision.
                let (_, content) = request.body.split_once("<content ").unwrap();
                let atom = format!("<entry><title>{name}</title><content {content}");
                self.revision += 1;
                let revision = format!("\"revision-{}\"", self.revision);
                write_management_reply(&mut stream, "200 OK", Some(&revision), &atom);
                self.entities
                    .insert(path.to_owned(), Entity { revision, atom });
            }
            "DELETE" => {
                assert!(path != TOPIC || !self.entities.contains_key(SUB));
                assert!(self.entities.remove(path).is_some());
                write_management_reply(&mut stream, "200 OK", None, "");
            }
            _ => panic!("unexpected topology method: {method}"),
        }
    }

    fn read(&self, stream: &mut TcpStream, path: &str) {
        let listing = match path {
            "/$namespaceinfo" => {
                write_management_reply(stream, "200 OK", None, NAMESPACE_ATOM);
                return;
            }
            "/$Resources/queues" => QUEUE,
            "/$Resources/topics" => TOPIC,
            "/orders-topic/subscriptions" => SUB,
            RULES => {
                let rules = super::RULE_ATOM
                    .replace("selector", "$Default")
                    .replace("priority = 1", "1=1");
                write_management_reply(stream, "200 OK", None, &rules);
                return;
            }
            QUEUE | TOPIC | SUB => {
                if let Some(entity) = self.entities.get(path) {
                    write_management_reply(stream, "200 OK", Some(&entity.revision), &entity.atom);
                } else {
                    write_management_reply(stream, "404 Not Found", None, "");
                }
                return;
            }
            _ => panic!("unexpected topology read: {path}"),
        };
        let entry = self
            .entities
            .get(listing)
            .map_or("", |entity| entity.atom.as_str());
        write_management_reply(stream, "200 OK", None, &format!("<feed>{entry}</feed>"));
    }
}

#[test]
#[ignore = "requires a disposable OS credential store, no Floci"]
fn loopback_topology_lifecycle_and_namespace_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let secret = loopback_secret(listener.local_addr().unwrap());
    let namespace = NamespaceConnection::parse(&secret)
        .unwrap()
        .fully_qualified_namespace;
    let fixture = Fixture::new(&secret);
    let (shutdown, mut done) = tokio::sync::oneshot::channel();
    let (receipt, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut peer = Peer::default();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                tokio::select! {
                    biased;
                    stream = listener.accept() => {
                        let stream = stream.unwrap().0.into_std().unwrap();
                        stream.set_nonblocking(false).unwrap();
                        peer.request(stream);
                    }
                    _ = &mut done => break,
                }
            }
        });
        receipt.send(peer).unwrap();
    });

    let export = assert_topology_lifecycle(&fixture, "orders", &namespace, true);
    let import = fixture
        .command(&[
            "namespace",
            "import",
            "--file",
            export.to_str().unwrap(),
            "--apply",
            "--confirm",
            &namespace,
        ])
        .output()
        .unwrap();
    let report = value(&import, 0);
    assert_eq!(report["items"][0]["created"], 3);
    assert_eq!(report["items"][0]["skipped"], 1);
    assert_eq!(report["items"][0]["applied"], true);
    shutdown.send(()).unwrap();
    let peer = result.recv_timeout(WAIT).unwrap();
    let writes: Vec<_> = peer
        .writes
        .iter()
        .map(|(verb, path, revision)| (verb.as_str(), path.as_str(), revision.as_deref()))
        .collect();
    assert_eq!(
        writes,
        [
            ("PUT", QUEUE, None),
            ("PUT", QUEUE, Some("\"revision-1\"")),
            ("PUT", TOPIC, None),
            ("PUT", SUB, None),
            ("DELETE", SUB, Some("\"revision-4\"")),
            ("DELETE", TOPIC, Some("\"revision-3\"")),
            ("DELETE", QUEUE, Some("\"revision-2\"")),
            ("PUT", QUEUE, None),
            ("PUT", TOPIC, None),
            ("PUT", SUB, None),
        ]
    );
    assert_eq!(peer.entities.len(), 3);
    let restored_queue = &peer.entities[QUEUE].atom;
    assert!(restored_queue.contains("<MaxDeliveryCount>7</MaxDeliveryCount>"));
    assert!(restored_queue.contains("<UserMetadata>from CLI</UserMetadata>"));
}

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
#[cfg(unix)]
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::json;
use sift_core::config::ProfileEnvironment;

use super::{Fixture, SECRET, WAIT, loopback_secret, value};

const NS: &str = r#"<entry xmlns="http://www.w3.org/2005/Atom"><title>fixture</title>
<content type="application/xml"><NamespaceInfo xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
<Name>fixture</Name></NamespaceInfo></content></entry>"#;
const ORIGINAL_FILTER: &str = r#"<Filter i:type="s:CorrelationFilter"><CorrelationId>store</CorrelationId><Properties>
<KeyValueOfstringanyType><Key>priority</Key><Value i:type="x:long">9223372036854775807</Value></KeyValueOfstringanyType>
</Properties></Filter>"#;
const SQL_FILTER: &str =
    r#"<Filter i:type="s:SqlFilter"><SqlExpression>priority = 3</SqlExpression></Filter>"#;
const ADDRESS: &[&str] = &[
    "--topic",
    "events",
    "--subscription",
    "audit",
    "--rule",
    "routing",
];
const STOCK_ACTION: &str = "SET seen = 1";

fn rule(name: &str, filter: &str) -> String {
    format!(
        r#"<entry xmlns="http://www.w3.org/2005/Atom"><content type="application/xml">
<RuleDescription xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect"
 xmlns:i="http://www.w3.org/2001/XMLSchema-instance" xmlns:x="http://www.w3.org/2001/XMLSchema"
 xmlns:s="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
{filter}<Action i:type="s:SqlRuleAction"><SqlExpression>{STOCK_ACTION}</SqlExpression></Action>
<Name>{name}</Name></RuleDescription></content></entry>"#
    )
}

fn rule_feed(entries: &[String]) -> String {
    format!(
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">{}</feed>",
        entries.join("")
    )
}

type Reply = (&'static str, &'static str, &'static str, String);

fn namespace_probe() -> Reply {
    ("GET", "/$namespaceinfo", "200 OK", NS.into())
}

fn peer(
    replies: Vec<Reply>,
    stalled_request: Option<(&'static str, &'static str)>,
) -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let responses = replies
            .into_iter()
            .map(|(method, path, status, body)| (method, path, Some((status, body))))
            .chain(stalled_request.map(|(method, path)| (method, path, None)));
        for (method, path, response) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(WAIT)).unwrap();
            socket.set_write_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut start = line.split_ascii_whitespace();
            assert_eq!(start.next(), Some(method));
            assert!(
                start
                    .next()
                    .is_some_and(|actual| actual.split('?').next() == Some(path)),
                "{line}"
            );
            let mut length = 0;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut input = vec![0; length];
            reader.read_exact(&mut input).unwrap();
            send.send(String::from_utf8(input).unwrap()).unwrap();
            if let Some((status, body)) = response {
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/atom+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                )
                .unwrap();
            } else {
                // Wait for the client to close its in-flight replacement.
                let _ = socket.read(&mut [0]);
            }
        }
    });
    (addr, requests)
}

const COLLECTION: &str = "/events/subscriptions/audit/rules";
const ITEM: &str = "/events/subscriptions/audit/rules/routing";

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_reads_and_applies_use_the_expected_broker_route() {
    let original = rule("routing", ORIGINAL_FILTER);
    let sql = rule("sql", SQL_FILTER);
    let (addr, requests) = peer(
        vec![
            namespace_probe(),
            (
                "GET",
                COLLECTION,
                "200 OK",
                rule_feed(&[original.clone(), sql]),
            ),
            namespace_probe(),
            (
                "GET",
                COLLECTION,
                "200 OK",
                rule_feed(std::slice::from_ref(&original)),
            ),
            namespace_probe(),
            ("PUT", ITEM, "201 Created", original.clone()),
            namespace_probe(),
            (
                "GET",
                COLLECTION,
                "200 OK",
                rule_feed(std::slice::from_ref(&original)),
            ),
            ("GET", COLLECTION, "200 OK", rule_feed(&[original])),
            ("DELETE", ITEM, "204 No Content", String::new()),
            ("PUT", ITEM, "201 Created", rule("routing", SQL_FILTER)),
            namespace_probe(),
            ("DELETE", ITEM, "204 No Content", String::new()),
        ],
        None,
    );
    let fixture = Fixture::new(&loopback_secret(addr));
    let list = fixture
        .command(&[
            "rule",
            "list",
            "--topic",
            "events",
            "--subscription",
            "audit",
        ])
        .output()
        .unwrap();
    let list = value(&list, 0);
    assert_eq!(
        list["items"][0]["filter"]["Correlation"]["property_types"]["priority"],
        "long"
    );
    assert_eq!(
        list["items"][1]["filter"]["Sql"]["expression"],
        "priority = 3"
    );
    let mut show = fixture.command(&["rule", "show"]);
    let shown = value(&show.args(ADDRESS).output().unwrap(), 0);
    assert_eq!(shown["items"][0]["filter"], list["items"][0]["filter"]);
    let definition = fixture.dir.path().join("rule.json");
    std::fs::write(
        &definition,
        json!({
            "filter": shown["items"][0]["filter"],
            "action": shown["items"][0]["action"],
        })
        .to_string(),
    )
    .unwrap();
    let created = fixture
        .command(&["rule", "create", "--apply"])
        .arg("--definition")
        .arg(&definition)
        .args(ADDRESS)
        .output()
        .unwrap();
    let created = value(&created, 0);
    assert_eq!(created["items"][0]["action"], STOCK_ACTION);
    assert_eq!(created["items"][0]["applied"], true);
    std::fs::write(
        &definition,
        json!({"filter": {"Sql": {"expression": "priority = 3"}}, "action": STOCK_ACTION})
            .to_string(),
    )
    .unwrap();
    let edited = fixture
        .command(&["rule", "edit", "--apply"])
        .arg("--definition")
        .arg(&definition)
        .args(ADDRESS)
        .output()
        .unwrap();
    assert_eq!(
        value(&edited, 0)["items"][0]["filter"]["Sql"]["expression"],
        "priority = 3"
    );
    let deleted = fixture
        .command(&["rule", "delete", "--apply"])
        .args(ADDRESS)
        .output()
        .unwrap();
    assert_eq!(value(&deleted, 0)["items"][0]["rule"], "routing");
    let bodies: Vec<_> = requests.try_iter().collect();
    assert_eq!(bodies.len(), 13);
    assert!(bodies[5].contains("9223372036854775807"));
    assert!(bodies[5].contains("CorrelationId>store"));
    assert!(bodies[5].contains(STOCK_ACTION));
    assert!(bodies[10].contains("priority = 3"));
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_edit_reports_restore_and_failed_restore_separately() {
    let original = rule("routing", ORIGINAL_FILTER);
    let saved = rule_feed(std::slice::from_ref(&original));
    let changed_type = saved.replace("x:long", "x:string");
    let changed_action = saved.replace(STOCK_ACTION, "SET seen = 2");
    let missing = rule_feed(&[]);
    for (case, verification, exit, kind) in [
        ("exact", Some(&saved), 4, "rule_replacement_restored"),
        ("rejected", None, 6, "rule_restoration_failed"),
        ("type", Some(&changed_type), 6, "partial_or_unknown"),
        ("action", Some(&changed_action), 6, "partial_or_unknown"),
        ("missing", Some(&missing), 6, "partial_or_unknown"),
    ] {
        let mut replies = vec![
            namespace_probe(),
            ("GET", COLLECTION, "200 OK", saved.clone()),
            ("GET", COLLECTION, "200 OK", saved.clone()),
            ("DELETE", ITEM, "204 No Content", String::new()),
            ("PUT", ITEM, "400 Bad Request", SECRET.into()),
        ];
        if let Some(actual) = verification {
            replies.push(("PUT", ITEM, "201 Created", original.clone()));
            replies.push(("GET", COLLECTION, "200 OK", actual.clone()));
        } else {
            replies.push(("PUT", ITEM, "400 Bad Request", SECRET.into()));
        }
        // A later show can see the exact original even when edit could not
        // verify it. Its namespace probe also catches any blind write retry.
        let edit_requests = replies.len();
        let after = if verification.is_some() {
            saved.clone()
        } else {
            missing.clone()
        };
        replies.extend([namespace_probe(), ("GET", COLLECTION, "200 OK", after)]);
        let (addr, requests) = peer(replies, None);
        let fixture = Fixture::new(&loopback_secret(addr));
        let definition = fixture.dir.path().join("replacement.json");
        std::fs::write(
            &definition,
            r#"{"filter":{"Sql":{"expression":"priority = 3"}}}"#,
        )
        .unwrap();
        let output = fixture
            .command(&["rule", "edit", "--apply"])
            .arg("--definition")
            .arg(&definition)
            .args(ADDRESS)
            .output()
            .unwrap();
        let edit = value(&output, exit);
        assert_eq!(edit["error"]["kind"], kind, "{case}");
        assert_eq!(edit["status"], "error");
        assert_eq!(edit["count"], 0);
        let message = edit["error"]["message"].as_str().unwrap();
        assert_eq!(message.contains("was restored"), exit == 4);
        if exit == 6 {
            assert!(!message.contains("restored"));
            assert!(message.contains("before retrying"));
        }
        let bodies: Vec<_> = requests.try_iter().collect();
        assert_eq!(bodies.len(), edit_requests);
        assert!(bodies[4].contains("priority = 3"));
        assert!(bodies[5].contains("9223372036854775807"));
        assert!(bodies[5].contains(":long\""));
        assert!(bodies[5].contains("CorrelationId>store"));
        assert!(bodies[5].contains(STOCK_ACTION));
        eprintln!(
            "{case}: probe GET GET DELETE PUT(rejected) PUT(original) verification={} => {exit} {kind}",
            verification.is_some()
        );
        let readback = fixture
            .command(&["rule", "show"])
            .args(ADDRESS)
            .output()
            .unwrap();
        let result = value(&readback, if verification.is_some() { 0 } else { 4 });
        if verification.is_some() {
            let rule = &result["items"][0];
            assert_eq!(rule["filter"]["Correlation"]["correlation_id"], "store");
            assert_eq!(
                rule["filter"]["Correlation"]["properties"],
                json!([["priority", "9223372036854775807"]])
            );
            assert_eq!(
                rule["filter"]["Correlation"]["property_types"]["priority"],
                "long"
            );
            assert_eq!(rule["action"], STOCK_ACTION);
        } else {
            assert_eq!(result["error"]["kind"], "not_found");
        }
        assert_eq!(requests.try_iter().count(), 2);
    }
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_edit_distinguishes_unreadable_snapshot_from_unknown_rollback() {
    let saved = rule_feed(&[rule("routing", ORIGINAL_FILTER)]);
    for (rollback, exit, kind) in [(false, 4, "failed"), (true, 6, "partial_or_unknown")] {
        let mut replies = vec![
            namespace_probe(),
            ("GET", COLLECTION, "200 OK", saved.clone()),
        ];
        if rollback {
            replies.extend([
                ("GET", COLLECTION, "200 OK", saved.clone()),
                ("DELETE", ITEM, "204 No Content", String::new()),
                ("PUT", ITEM, "400 Bad Request", SECRET.into()),
                ("PUT", ITEM, "201 Created", "<entry>".into()),
            ]);
        } else {
            replies.push(("GET", COLLECTION, "200 OK", "<feed>".into()));
        }
        let count = replies.len();
        replies.extend([
            namespace_probe(),
            ("GET", COLLECTION, "200 OK", saved.clone()),
        ]);
        let (addr, requests) = peer(replies, None);
        let fixture = Fixture::new(&loopback_secret(addr));
        let definition = fixture.dir.path().join("replacement.json");
        std::fs::write(&definition, r#"{"filter":"True"}"#).unwrap();
        let output = fixture
            .command(&["rule", "edit", "--apply"])
            .arg("--definition")
            .arg(definition)
            .args(ADDRESS)
            .output()
            .unwrap();
        let result = value(&output, exit);
        assert_eq!(result["error"]["kind"], kind);
        assert_eq!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("No change was sent"),
            !rollback
        );
        assert_eq!(requests.try_iter().count(), count);
        let show = fixture
            .command(&["rule", "show"])
            .args(ADDRESS)
            .output()
            .unwrap();
        assert_eq!(value(&show, 0)["items"][0]["action"], STOCK_ACTION);
        assert_eq!(requests.try_iter().count(), 2);
    }
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_edit_rejects_stale_original_before_delete() {
    let original = rule("routing", ORIGINAL_FILTER);
    let changed = rule_feed(&[original.replace(STOCK_ACTION, "SET seen = 2")]);
    let (addr, requests) = peer(
        vec![
            namespace_probe(),
            ("GET", COLLECTION, "200 OK", rule_feed(&[original])),
            ("GET", COLLECTION, "200 OK", changed.clone()),
            namespace_probe(),
            ("GET", COLLECTION, "200 OK", changed),
        ],
        None,
    );
    let fixture = Fixture::new(&loopback_secret(addr));
    let definition = fixture.dir.path().join("replacement.json");
    std::fs::write(
        &definition,
        r#"{"filter":{"Sql":{"expression":"priority = 3"}}}"#,
    )
    .unwrap();
    let output = fixture
        .command(&["rule", "edit", "--apply"])
        .arg("--definition")
        .arg(definition)
        .args(ADDRESS)
        .output()
        .unwrap();
    let edit = value(&output, 4);
    assert_eq!(edit["error"]["kind"], "failed");
    assert!(
        edit["error"]["message"]
            .as_str()
            .unwrap()
            .contains("changed or disappeared")
    );
    assert_eq!(requests.try_iter().count(), 3);
    let show = fixture
        .command(&["rule", "show"])
        .args(ADDRESS)
        .output()
        .unwrap();
    assert_eq!(value(&show, 0)["items"][0]["action"], "SET seen = 2");
    assert_eq!(requests.try_iter().count(), 2);
    eprintln!("stale: probe GET GET => 4 failed; no DELETE; show retained changed action");
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_interrupted_rule_edit_never_claims_restoration() {
    assert_interrupted_rule_edit(RuleEditInterruption::Deadline);
    #[cfg(unix)]
    assert_interrupted_rule_edit(RuleEditInterruption::Sigint);
}

#[cfg(windows)]
#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_interrupted_rule_edit_windows_ctrl_c_never_claims_restoration() {
    assert_interrupted_rule_edit(RuleEditInterruption::WindowsCtrlC);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleEditInterruption {
    Deadline,
    #[cfg(unix)]
    Sigint,
    #[cfg(windows)]
    WindowsCtrlC,
}

fn assert_interrupted_rule_edit(interruption: RuleEditInterruption) {
    let original = rule("routing", ORIGINAL_FILTER);
    let (addr, requests) = peer(
        vec![
            namespace_probe(),
            (
                "GET",
                COLLECTION,
                "200 OK",
                rule_feed(std::slice::from_ref(&original)),
            ),
            ("GET", COLLECTION, "200 OK", rule_feed(&[original])),
            ("DELETE", ITEM, "204 No Content", String::new()),
        ],
        Some(("PUT", ITEM)),
    );
    let fixture = Fixture::new(&loopback_secret(addr));
    let definition = fixture.dir.path().join("replacement.json");
    std::fs::write(
        &definition,
        r#"{"filter":{"Sql":{"expression":"priority = 3"}}}"#,
    )
    .unwrap();
    let deadline = interruption == RuleEditInterruption::Deadline;
    let timeout_ms = if deadline { 20_000 } else { 60_000 };
    let timeout_argument = timeout_ms.to_string();
    let mut command =
        fixture.command(&["rule", "edit", "--apply", "--timeout-ms", &timeout_argument]);
    command.arg("--definition").arg(&definition).args(ADDRESS);
    #[cfg(windows)]
    if interruption == RuleEditInterruption::WindowsCtrlC {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    let started = Instant::now();
    let child = command.spawn().unwrap();
    for stage in [
        "probe the namespace",
        "read the saved rule",
        "recheck the saved rule",
        "delete the rule",
    ] {
        requests
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("CLI did not {stage}: {error}"));
    }
    let replacement = requests
        .recv_timeout(WAIT)
        .expect("replacement PUT received after the acknowledged DELETE");
    assert!(replacement.contains("priority = 3"));
    let replacement_observed = Instant::now();

    let child = match interruption {
        RuleEditInterruption::Deadline => child,
        #[cfg(unix)]
        RuleEditInterruption::Sigint => {
            assert!(
                Command::new("kill")
                    .args(["-INT", &child.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            child
        }
        #[cfg(windows)]
        RuleEditInterruption::WindowsCtrlC => super::cancel_windows(child),
    };
    let signalled = Instant::now();
    let output = child.wait_with_output().unwrap();
    if deadline {
        assert!(started.elapsed() >= Duration::from_millis(timeout_ms));
    } else {
        assert!(signalled.duration_since(replacement_observed) < WAIT);
        assert!(signalled.elapsed() < Duration::from_secs(8));
        assert!(started.elapsed() < Duration::from_millis(timeout_ms));
    }
    let result = value(&output, 6);
    eprintln!(
        "{interruption:?}: acknowledged DELETE, replacement PUT in flight => 6 {}",
        result["error"]["kind"]
    );
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["status"], "error");
    assert_eq!(result["count"], 0);
    assert_eq!(result["error"]["kind"], "partial_or_unknown");
    assert_eq!(
        result["error"]["message"],
        "The management change may have reached Service Bus; verify the entity before retrying."
    );
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_production_requires_typed_target_before_contacting_broker() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new_in_environment(
        &loopback_secret(listener.local_addr().unwrap()),
        Some(ProfileEnvironment::Prod),
    );
    for args in [
        vec!["rule", "delete"],
        vec!["rule", "delete", "--apply"],
        vec!["rule", "delete", "--apply", "--confirm-target", "wrong"],
    ] {
        let output = fixture.command(&args).args(ADDRESS).output().unwrap();
        assert_eq!(value(&output, 2)["error"]["kind"], "invalid_input");
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "requires the disposable CLI credential fixture; see docs/cli.md"]
fn loopback_rule_scoped_credential_cannot_read_or_write_rules() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let fixture = Fixture::new(&format!(
        "{};EntityPath=events/Subscriptions/audit",
        loopback_secret(listener.local_addr().unwrap())
    ));
    for args in [&["rule", "show"][..], &["rule", "delete", "--apply"]] {
        let output = fixture.command(args).args(ADDRESS).output().unwrap();
        assert_eq!(value(&output, 3)["error"]["kind"], "authorization");
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

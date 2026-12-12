use super::*;

const NAMESPACE: &str =
    "<entry><content><NamespaceInfo><Name>orders</Name></NamespaceInfo></content></entry>";
const TOPICS: &str = "<feed><entry><title>orders-events</title><content><TopicDescription /></content></entry></feed>";
const SUBSCRIPTIONS: &str = "<feed><entry><title>audit</title><content><SubscriptionDescription><SizeInBytes>0</SizeInBytes><CountDetails><ActiveMessageCount>4</ActiveMessageCount><DeadLetterMessageCount>4</DeadLetterMessageCount><ScheduledMessageCount>0</ScheduledMessageCount></CountDetails></SubscriptionDescription></content></entry></feed>";

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_distinguishes_unknown_from_confirmed_zero_in_watch() {
    const EMPTY: &str = "<feed/>";
    let (addr, server) = management(vec![
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        (
            "/$Resources/queues",
            "200 OK",
            format!("<feed>{}</feed>", queue("orders", 7, 5)),
        ),
        ("/$Resources/topics", "200 OK", EMPTY.into()),
        // Topic discovery succeeds, but both count-bearing branches fail.
        ("/$Resources/queues", "403 Forbidden", SECRET.into()),
        ("/$Resources/topics", "200 OK", TOPICS.into()),
        (
            "/orders-events/subscriptions",
            "403 Forbidden",
            SECRET.into(),
        ),
        ("/$Resources/queues", "200 OK", EMPTY.into()),
        ("/$Resources/topics", "200 OK", EMPTY.into()),
        // With neither root list available, the watch ends without a fourth item.
        ("/$Resources/queues", "403 Forbidden", SECRET.into()),
        ("/$Resources/topics", "403 Forbidden", SECRET.into()),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let output = fixture
        .command(&[
            "namespace",
            "summary",
            "--watch",
            "4",
            "--interval-ms",
            "1000",
            "--timeout-ms",
            "30000",
            "--output",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{:?}", output.stderr);
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert!(!stdout.contains(SECRET));
    let records: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [first, partial, empty, terminal] = records.as_slice() else {
        panic!("expected three snapshots and one terminal record: {records:?}");
    };
    for snapshot in [first, partial, empty] {
        assert_eq!(snapshot["type"], "item");
    }

    let first = &first["item"];
    let partial = &partial["item"];
    let empty = &empty["item"];
    assert_eq!(first["complete"], true);
    assert!(first["sampled_at"].is_string());
    assert_eq!(first["shown_totals"]["dead_letter"], "5");
    assert_eq!(partial["complete"], false);
    let missing = partial["incomplete_collections"].as_array().unwrap();
    assert_eq!(missing.len(), 2);
    assert_eq!(missing[0]["collection"], "queues");
    assert_eq!(missing[1]["collection"], "subscriptions");
    assert_eq!(missing[1]["topic"], "orders-events");
    assert!(
        missing
            .iter()
            .all(|branch| branch["error"]["kind"] == "authorization")
    );
    // A script keeps complete items keyed by sampled_at. The partial read
    // points back to the sample with five dead letters, without replacing it.
    assert_eq!(partial["last_complete_sample_at"], first["sampled_at"]);
    assert!(partial["last_complete_sample_age_ms"].as_u64().unwrap() >= 1000);

    assert_eq!(empty["complete"], true);
    assert_eq!(empty["incomplete_collections"], serde_json::json!([]));
    assert_eq!(empty["last_complete_sample_at"], empty["sampled_at"]);
    assert_ne!(empty["last_complete_sample_at"], first["sampled_at"]);
    for item in [partial, empty] {
        assert_eq!(item["loaded_count"], 0);
        assert_eq!(item["shown_count"], 0);
    }
    assert_eq!(
        partial["shown_totals"],
        serde_json::json!({"active": null, "dead_letter": null, "scheduled": null, "total": null})
    );
    assert_eq!(
        empty["shown_totals"],
        serde_json::json!({
            "active": "0", "dead_letter": "0", "scheduled": "0", "total": "0",
        })
    );
    assert_eq!(terminal["type"], "status");
    assert_eq!(terminal["status"], "error");
    assert_eq!(terminal["count"], 3);
    assert_eq!(terminal["error"]["kind"], "authorization");
    drop(server.join().unwrap());
}

fn queue(name: &str, active: i64, dead: i64) -> String {
    format!(
        "<entry><title>{name}</title><content><QueueDescription>\
         <SizeInBytes>1024</SizeInBytes><MaxSizeInMegabytes>1024</MaxSizeInMegabytes>\
         <CountDetails><ActiveMessageCount>{active}</ActiveMessageCount>\
         <DeadLetterMessageCount>{dead}</DeadLetterMessageCount><ScheduledMessageCount>0</ScheduledMessageCount></CountDetails>\
         </QueueDescription></content></entry>"
    )
}

fn queues(active: i64) -> String {
    format!(
        "<feed>{}{}{}</feed>",
        queue("orders", active, 2),
        queue("orders-retry", 10, 7),
        queue("inventory", 9, 8),
    )
}

fn management(
    responses: Vec<(&'static str, &'static str, String)>,
) -> (SocketAddr, std::thread::JoinHandle<TcpListener>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let task = std::thread::spawn(move || {
        for (path, status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let target = request.split_whitespace().nth(1).unwrap();
            assert_eq!(target.split('?').next(), Some(path), "{request}");
            loop {
                request.clear();
                if reader.read_line(&mut request).unwrap() == 0 || request.trim().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        listener
    });
    (addr, task)
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_reports_filtered_counts_and_a_bounded_partial_watch() {
    let (addr, server) = management(vec![
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        ("/$Resources/queues", "200 OK", queues(3)),
        ("/$Resources/topics", "200 OK", TOPICS.into()),
        (
            "/orders-events/subscriptions",
            "200 OK",
            SUBSCRIPTIONS.into(),
        ),
        ("/$Resources/queues", "200 OK", queues(6)),
        ("/$Resources/topics", "403 Forbidden", SECRET.into()),
        (
            "/$Resources/queues",
            "200 OK",
            format!("<feed>{}</feed>", queue("orders", 6, 0)),
        ),
        ("/$Resources/topics", "200 OK", "<feed/>".into()),
        (
            "/$Resources/queues",
            "200 OK",
            format!("<feed>{}</feed>", queue("orders", 6, 3)),
        ),
        ("/$Resources/topics", "200 OK", "<feed/>".into()),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let output = fixture
        .command(&[
            "namespace",
            "summary",
            "--filter",
            "orders",
            "--dlq-only",
            "--sort",
            "dead-letter",
            "--descending",
            "--watch",
            "4",
            "--interval-ms",
            "1000",
            "--output",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
    assert_eq!(output.stderr, b"");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(SECRET));
    let records: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    let first = &records[0]["item"];
    assert_eq!(first["profile"]["id"], fixture.profile.id.to_string());
    assert_eq!(first["scope"], "namespace");
    assert_eq!(first["complete"], true);
    assert_eq!(first["loaded_count"], 4);
    assert_eq!(first["shown_count"], 3);
    assert_eq!(first["rows"][0]["queue"], "orders-retry");
    assert_eq!(first["rows"][1]["subscription"], "audit");
    assert_eq!(first["rows"][1]["dashboard"]["quota_bytes"], Value::Null);
    assert_eq!(first["rows"][1]["dashboard"]["size_bytes"], "0");
    assert_eq!(first["rows"][2]["queue"], "orders");
    assert_eq!(first["rows"][2]["dashboard"]["quota_bytes"], "1073741824");
    assert_eq!(first["shown_totals"]["dead_letter"], "13");
    let next = &records[1]["item"];
    assert_eq!(next["complete"], false);
    assert_eq!(next["incomplete_collections"][0]["collection"], "topics");
    assert_eq!(
        next["incomplete_collections"][0]["error"]["kind"],
        "authorization"
    );
    assert_eq!(next["last_complete_sample_at"], first["sampled_at"]);
    assert!(next["last_complete_sample_age_ms"].as_u64().unwrap() >= 1000);
    assert_eq!(next["rows"][1]["trend"]["active"]["last_delta"], "3");
    assert_eq!(records[2]["item"]["shown_count"], 0);
    let trend = &records[3]["item"]["rows"][0]["trend"]["dead_letter"];
    assert_eq!(trend["min"], "0");
    assert_eq!(trend["last_delta"], "3");
    assert_eq!(records[4]["type"], "status");
    assert_eq!(records[4]["count"], 4);
    drop(server.join().unwrap());
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_preserves_missing_metrics_across_filters_and_watch() {
    let mut replies = Vec::new();
    for _ in 0..3 {
        replies.extend([
            ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
            ("/$Resources/queues", "200 OK", MIXED.into()),
            ("/$Resources/topics", "200 OK", "<feed/>".into()),
        ]);
    }
    replies.push(("/$namespaceinfo", "200 OK", NAMESPACE.into()));
    for body in [
        format!("<feed>{}</feed>", queue("partial", 4, 5)),
        MIXED.into(),
        format!("<feed>{}</feed>", queue("partial", 8, 0)),
    ] {
        replies.extend([
            ("/$Resources/queues", "200 OK", body),
            ("/$Resources/topics", "200 OK", "<feed/>".into()),
        ]);
    }
    let (addr, server) = management(replies);
    let fixture = Fixture::new(&loopback_secret(addr));
    let summary = |args: &[&str]| {
        let mut command = vec!["namespace", "summary"];
        command.extend_from_slice(args);
        value(&fixture.command(&command).output().unwrap(), 0)["items"][0].clone()
    };
    let mixed = summary(&["--sort", "dead-letter"]);
    assert_eq!(mixed["complete"], false);
    assert_eq!(mixed["incomplete_row_count"], 2);
    assert_eq!(mixed["last_complete_sample_at"], Value::Null);
    assert_eq!(
        mixed["shown_totals"],
        serde_json::json!({
            "active":null,"dead_letter":null,"scheduled":null,"total":null
        })
    );
    let rows = mixed["rows"].as_array().unwrap();
    assert_eq!(rows[0]["queue"], "explicit");
    assert_eq!(rows[0]["dashboard"]["total"], "0");
    assert_eq!(rows[0]["dashboard"]["size_bytes"], "0");
    assert_eq!(rows[1]["queue"], "absent");
    assert_eq!(rows[1]["max_size_bytes"], Value::Null);
    assert_eq!(rows[1]["description"]["max_size_in_megabytes"], Value::Null);
    assert_eq!(
        rows[1]["dashboard"],
        serde_json::json!({
            "size_bytes":null,"quota_bytes":null,"total":null
        })
    );
    assert_eq!(rows[2]["dashboard"]["size_bytes"], "128");
    assert_eq!(rows[2]["runtime"]["message_count"], "9");
    assert_eq!(rows[2]["dashboard"]["total"], Value::Null);
    let zero = summary(&["--filter", "explicit"]);
    assert_eq!(zero["complete"], false);
    assert_eq!(zero["shown_totals"]["total"], "0");
    let dlq = summary(&["--dlq-only"]);
    assert_eq!(dlq["shown_count"], 0);
    assert_eq!(dlq["complete"], false);
    assert_eq!(dlq["shown_totals"]["dead_letter"], Value::Null);
    assert_partial_watch(&fixture);
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn assert_partial_watch(fixture: &Fixture) {
    let output = fixture
        .command(&[
            "namespace",
            "summary",
            "--filter",
            "partial",
            "--watch",
            "3",
            "--interval-ms",
            "1000",
            "--output",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let records: Vec<Value> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 4);
    let partial = &records[1]["item"];
    assert_eq!(partial["complete"], false);
    assert_eq!(
        partial["shown_totals"],
        serde_json::json!({
            "active":"7","dead_letter":null,"scheduled":"0","total":null
        })
    );
    assert_eq!(
        partial["last_complete_sample_at"],
        records[0]["item"]["sampled_at"]
    );
    assert!(partial["last_complete_sample_age_ms"].as_u64().unwrap() >= 1000);
    let trend = &partial["rows"][0]["trend"];
    assert_eq!(trend["active"]["last_delta"], "3");
    assert_eq!(trend["dead_letter"]["samples"], 1);
    assert_eq!(trend["dead_letter"]["min"], "5");
    assert_eq!(trend["dead_letter"]["last_delta"], Value::Null);
    let recovered = &records[2]["item"];
    assert_eq!(recovered["complete"], true);
    assert_eq!(
        recovered["last_complete_sample_at"],
        recovered["sampled_at"]
    );
    assert_eq!(
        recovered["rows"][0]["trend"]["dead_letter"]["last_delta"],
        "-5"
    );
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_namespace_profile_reads_exact_queue_and_full_summary() {
    let (addr, server) = management(vec![
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        ("/orders", "200 OK", queue("orders", 3, 2)),
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        ("/$Resources/queues", "200 OK", queues(3)),
        ("/$Resources/topics", "200 OK", "<feed/>".into()),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let output = fixture
        .command(&["namespace", "summary", "--queue", "orders"])
        .output()
        .unwrap();
    let item = &value(&output, 0)["items"][0];
    assert_eq!(item["scope"], "entity");
    assert_eq!(item["complete"], true);
    assert_eq!(item["loaded_count"], 1);
    assert_eq!(item["rows"][0]["queue"], "orders");
    assert_eq!(item["shown_totals"]["active"], "3");

    let output = fixture.command(&["namespace", "summary"]).output().unwrap();
    let item = &value(&output, 0)["items"][0];
    assert_eq!(item["scope"], "namespace");
    assert_eq!(item["complete"], true);
    assert_eq!(item["loaded_count"], 3);
    assert_eq!(item["shown_totals"]["active"], "22");
    drop(server.join().unwrap());
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_rejects_messaging_only_profiles_without_management_traffic() {
    use sift_core::config::AuthMethod;
    use sift_core::connection::DataScope;

    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let amqp = TcpListener::bind("127.0.0.1:0").unwrap();
    for listener in [&management, &amqp] {
        listener.set_nonblocking(true).unwrap();
    }
    let endpoint = amqp.local_addr().unwrap();
    let management_endpoint = management.local_addr().unwrap();
    let fixture = Fixture::new(&format!(
        "Endpoint=sb://{endpoint};SharedAccessKeyName=listen;SharedAccessKey={SECRET};\
         UseDevelopmentEmulator=true;ManagementEndpoint=http://{management_endpoint}/;\
         EntityPath=orders"
    ));
    assert_summary_counts_unavailable(&fixture);

    // Entra stores the scope in the profile, not in its credential. Keep
    // its endpoint local so a broken guard cannot try a live Azure login.
    let mut profile = fixture.profile.clone();
    profile.auth = AuthMethod::AzureAd { tenant_id: None };
    profile.data_scope = Some(DataScope::Queue {
        name: "orders".into(),
    });
    profile.endpoint = Some(format!("sb://{endpoint}/").parse().unwrap());
    let mut config = AppConfig::default();
    config.profiles.push(profile);
    config
        .save_to(&fixture.dir.path().join("config.toml"))
        .unwrap();
    assert_summary_counts_unavailable(&fixture);

    for listener in [&management, &amqp] {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a rejected summary must not contact either endpoint",
        );
    }
}

fn assert_summary_counts_unavailable(fixture: &Fixture) {
    for target in [&[][..], &["--queue", "orders"][..]] {
        let mut args = vec!["namespace", "summary", "--timeout-ms", "8000"];
        args.extend_from_slice(target);
        let result = value(&fixture.command(&args).output().unwrap(), 3);
        assert_eq!(result["schema_version"], 1);
        assert_eq!(result["command"], "namespace.summary");
        assert_eq!(result["status"], "error");
        assert_eq!(result["count"], 0);
        assert_eq!(result["items"], serde_json::json!([]));
        assert_eq!(result["error"]["kind"], "authorization");
        assert_eq!(
            result["error"]["message"],
            "Entity-scoped profiles cannot perform namespace management.",
        );

        args.extend(["--watch", "2", "--interval-ms", "1000", "--output", "jsonl"]);
        let output = fixture.command(&args).output().unwrap();
        // value() parses one JSON document, so a sample before the terminal
        // record would fail even if the final status also rejected the watch.
        let terminal = value(&output, 3);
        assert_eq!(terminal["schema_version"], 1);
        assert_eq!(terminal["command"], "namespace.summary");
        assert_eq!(terminal["type"], "status");
        assert_eq!(terminal["status"], "error");
        assert_eq!(terminal["count"], 0);
        assert_eq!(terminal["error"], result["error"]);
        assert!(terminal.get("item").is_none());
    }
}

#[cfg(any(unix, windows))]
#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_dashboard_watch_can_cancel_after_its_first_flushed_sample() {
    let (addr, server) = management(vec![
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        ("/$Resources/queues", "200 OK", queues(3)),
        ("/$Resources/topics", "200 OK", "<feed/>".into()),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let mut command = fixture.command(&[
        "namespace",
        "summary",
        "--watch",
        "2",
        "--interval-ms",
        "20000",
        "--timeout-ms",
        "45000",
        "--output",
        "jsonl",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut sample = String::new();
    stdout.read_line(&mut sample).unwrap();
    let sample: Value =
        serde_json::from_str(&sample).expect("first sample flushed before the wait");
    assert_eq!(sample["type"], "item");
    assert_eq!(sample["item"]["complete"], true);
    // Keep the listener open so a later request is observable even after exit.
    let listener = server.join().unwrap();

    #[cfg(unix)]
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    #[cfg(windows)]
    let child = cancel_windows(child);
    let start = Instant::now();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert_eq!(output.stderr, b"sift-cli: The read was cancelled.\n");
    assert!(start.elapsed() < Duration::from_secs(6));

    let mut terminal = String::new();
    stdout.read_to_string(&mut terminal).unwrap();
    let status: Value = serde_json::from_str(&terminal).expect("single terminal record");
    assert_eq!(status["schema_version"], 1);
    assert_eq!(status["command"], "namespace.summary");
    assert_eq!(status["type"], "status");
    assert_eq!(status["status"], "error");
    assert_eq!(status["count"], 1);
    assert_eq!(status["error"]["kind"], "cancelled");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "cancelled watch must not request another sample",
    );
    #[cfg(target_os = "linux")]
    cancel_with_stalled_reader();
}

#[cfg(target_os = "linux")]
fn cancel_with_stalled_reader() {
    let mut feed = String::from("<feed>");
    // Fill the pipe without triggering the 100-entry management page boundary.
    for i in 0..90 {
        feed.push_str(&queue(&format!("orders-{i:0200}"), 3, 2));
    }
    feed.push_str("</feed>");
    let (addr, server) = management(vec![
        ("/$namespaceinfo", "200 OK", NAMESPACE.into()),
        ("/$Resources/queues", "200 OK", feed),
        ("/$Resources/topics", "200 OK", "<feed/>".into()),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let mut child = fixture
        .command(&["namespace", "summary", "--watch", "2", "--output", "jsonl"])
        .spawn()
        .unwrap();
    let mut pipe = child.stdout.take().unwrap();
    pipe.read_exact(&mut [0; 1]).unwrap();
    let start = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(start.elapsed() < Duration::from_secs(6));
    drop(pipe);
    drop(server.join().unwrap());
}

const MIXED: &str = "<feed>\
    <entry><title>explicit</title><content><QueueDescription><MessageCount>0</MessageCount><SizeInBytes>0</SizeInBytes>\
    <CountDetails><ActiveMessageCount>0</ActiveMessageCount><DeadLetterMessageCount>0</DeadLetterMessageCount>\
    <ScheduledMessageCount>0</ScheduledMessageCount><TransferMessageCount>0</TransferMessageCount><TransferDeadLetterMessageCount>0</TransferDeadLetterMessageCount></CountDetails></QueueDescription></content></entry>\
    <entry><title>absent</title><content><QueueDescription></QueueDescription></content></entry>\
    <entry><title>partial</title><content><QueueDescription><MessageCount>9</MessageCount><SizeInBytes>128</SizeInBytes>\
    <CountDetails><ActiveMessageCount>7</ActiveMessageCount>\
    <ScheduledMessageCount>0</ScheduledMessageCount><TransferMessageCount>0</TransferMessageCount><TransferDeadLetterMessageCount>0</TransferDeadLetterMessageCount></CountDetails></QueueDescription></content></entry></feed>";

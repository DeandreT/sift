use std::fmt::Write as _;
use std::sync::Arc;

use sift_backend::{
    BatchProgress, BatchSendReport, Command, EntityPath, Event, MessageSource, RouteConnection,
};
use sift_core::config::NamespaceProfile;
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::message_batch::{ExportFormat, ExportRows, ImportedBatch};
use sift_core::message_file::MessageFile;
use sift_core::secrets::SecretString;
use sift_mgmt::{ManagementClient, QueueProperties};

use super::recv_until;

#[allow(clippy::too_many_lines)] // ordered queue/send/peek/file scenario
pub(super) fn import_export_round_trip(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("Floci connection");
    assert!(
        conn.use_development_emulator,
        "only run against a local emulator"
    );
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue = format!("sift-test-batch-files-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue.clone(),
        ..QueueProperties::default()
    }))
    .expect("create isolated batch queue");
    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("batch-wire-test".into());
    let ns = profile.id;
    let generation = backend.next_request();
    backend.send(Command::Connect {
        req: generation,
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |event| match event {
        Event::Connected { result, .. } => Some(result.expect("connect to batch queue")),
        _ => None,
    });
    let target = EntityPath::Queue(queue.clone());
    let source = MessageSource::main(target.clone());

    // More than one bounded AMQP transfer: 34 distinct 36 KiB messages.
    // Alternate Unicode text and binary data, with different IDs and types.
    let originals: Vec<_> = (0_u8..34)
        .map(|index| {
            let mut message = OutboundMessage {
                message_id: Some(format!("file-{index:02}")),
                application_properties: vec![
                    (
                        "enabled".into(),
                        PropertyValue::Bool(index.is_multiple_of(2)),
                    ),
                    ("number".into(), PropertyValue::Int(i32::from(index))),
                    ("opaque".into(), PropertyValue::Binary(vec![index, 0, 255])),
                    ("string".into(), "true".into()),
                ],
                ..OutboundMessage::default()
            };
            if index.is_multiple_of(2) {
                message.body = format!("雪{index}\n{}", "a".repeat(36 * 1024));
            } else {
                let mut binary = vec![0xff; 36 * 1024];
                binary[100] = index;
                message.raw_bytes = Some(binary);
            }
            message
        })
        .collect();
    let mut json_array = String::from("[");
    for (index, message) in originals.iter().enumerate() {
        if index != 0 {
            json_array.push(',');
        }
        write!(
            json_array,
            "{}",
            MessageFile::from_outbound(message)
                .to_json()
                .expect("serialize distinct template")
        )
        .expect("append template");
    }
    json_array.push(']');
    let batch = ImportedBatch::parse(json_array.as_bytes()).expect("import array");
    let op = backend.next_op();
    backend.send(Command::SendImportedBatch {
        op,
        route: RouteConnection { ns, generation },
        target: target.clone(),
        batch,
        progress: BatchProgress::default(),
    });
    let report = recv_until(&events, |event| match event {
        Event::BatchSendFinished {
            op: actual,
            target: actual_target,
            report,
            ..
        } if op == actual => {
            assert_eq!(actual_target, target);
            Some(report)
        }
        _ => None,
    });
    assert_eq!(
        report,
        BatchSendReport {
            sent: originals.len(),
            not_sent: 0,
            unknown: 0,
            detail: None
        }
    );

    let mut peeked: Vec<sift_core::message::SiftMessage> = Vec::new();
    // Floci bounds the management response as well as the requested count.
    while peeked.len() < originals.len() {
        let from_seq = peeked.last().map(|row| row.sequence_number + 1);
        backend.send(Command::PeekMessages {
            req: backend.next_request(),
            ns,
            source: source.clone(),
            from_seq,
            count: 40,
        });
        let page = recv_until(&events, |event| match event {
            Event::Messages { result, .. } => Some(result.expect("peek imported batch")),
            _ => None,
        });
        assert!(
            !page.is_empty(),
            "missing messages after {} deliveries",
            peeked.len()
        );
        assert!(from_seq.is_none_or(|seq| page[0].sequence_number >= seq));
        peeked.extend(page);
    }
    assert_eq!(peeked.len(), originals.len());
    peeked.sort_by(|a, b| a.message_id.cmp(&b.message_id));
    for (row, original) in peeked.iter().zip(&originals) {
        assert_eq!(row.message_id, original.message_id);
        assert_eq!(row.body.bytes, original.payload());
        assert_eq!(
            row.application_properties.len(),
            original.application_properties.len()
        );
        assert!(
            original
                .application_properties
                .iter()
                .all(|property| row.application_properties.contains(property))
        );
    }
    let export = ExportRows::capture(&source.to_string(), &peeked)
        .expect("snapshot broker rows")
        .encode(ExportFormat::JsonLines)
        .expect("export broker rows as JSONL");
    let replay = ImportedBatch::parse(&export).expect("read real broker row export");
    for (item, original) in replay.items().iter().zip(originals) {
        assert_eq!(item.message.message_id, original.message_id);
        assert_eq!(item.message.payload(), original.payload());
        assert!(
            original
                .application_properties
                .iter()
                .all(|property| item.message.application_properties.contains(property))
        );
    }
    backend.send(Command::Shutdown);
    rt.block_on(mgmt.delete_queue(&queue))
        .expect("delete isolated batch queue");
}

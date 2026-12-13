use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use sift_core::message_batch::ImportedBatch;

fn import_messages(c: &mut Criterion) {
    let fixture = include_str!("../../crates/core/src/message_batch/fixtures/preflight.jsonl");
    let mut group = c.benchmark_group("message import");
    for rows in [7, 490] {
        let items = fixture.lines().cycle().take(rows).collect::<Vec<_>>();
        for (format, input) in [
            ("jsonl", items.join("\n")),
            ("array", format!("[{}]", items.join(","))),
        ] {
            let bytes = input.as_bytes();
            let batch = ImportedBatch::parse(bytes).expect("valid import fixture");
            assert_eq!(batch.items().len(), rows);
            group.throughput(Throughput::Elements(rows as u64));
            group.bench_with_input(BenchmarkId::new(format, rows), bytes, |b, data| {
                b.iter(|| ImportedBatch::parse(black_box(data)).expect("valid import fixture"));
            });
        }
    }
    group.finish();
}

criterion_group!(benches, import_messages);
criterion_main!(benches);

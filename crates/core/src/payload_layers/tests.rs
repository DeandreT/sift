use super::{Layers, MAX_BYTES, Step};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::io::Write as _;

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    writer.write_all(data).expect("fixture");
    writer.finish().expect("trailer")
}

#[test]
fn reversible_layers_reject_partial_or_oversized_sources() {
    let data = b"\xff\x00\x01";
    let compressed = gzip(data);
    let original = format!(" {}\n", STANDARD.encode(&compressed)).into_bytes();
    let mut layers = Layers::original(original.clone()).expect("original");
    layers.decode(Step::Base64).expect("base64");
    layers.decode(Step::Gzip).expect("gzip");
    assert_eq!(layers.bytes(), data);
    assert!(layers.locate("a").is_err());
    layers.select(1);
    assert_eq!(layers.bytes(), compressed);
    layers.select(0);
    assert_eq!(layers.bytes(), original);
    for invalid in [
        compressed[..compressed.len() - 1].to_vec(),
        compressed.repeat(2),
        gzip(&vec![0; MAX_BYTES + 1]),
    ] {
        let mut bad = Layers::original(invalid.clone()).expect("compressed");
        assert!(bad.decode(Step::Gzip).is_err());
        assert_eq!(bad.bytes(), invalid);
    }
    assert!(Layers::original(vec![0; MAX_BYTES + 1]).is_err());
    let mut stack = Layers::original(gzip(&gzip(&gzip(&compressed)))).expect("nested");
    for _ in 0..3 {
        stack.decode(Step::Gzip).expect("within bounds");
    }
    assert!(stack.decode(Step::Gzip).is_err());
    assert_eq!(stack.bytes(), compressed);
}

#[test]
fn large_structures_keep_exact_offsets_and_utf8_context() {
    for (head, tail, path, marker) in [
        (
            "\u{feff}{\"rows\":[true,null,-3.12e4,\"",
            "\",{\"k\\u0065y\": \"終\"}]}",
            "$.rows[4].key",
            "\"終\"",
        ),
        (
            "\u{feff}<r><p>",
            "</p><!-- <key/> --><key>終</key></r>",
            "/r[1]/key[2]",
            "<key>",
        ),
    ] {
        let fill = 1_400_000 - head.len() - tail.len();
        let text = format!(
            "{head}{}{}{tail}",
            " ".repeat(fill % 3),
            "界".repeat(fill / 3)
        );
        let layers = Layers::original(text.as_bytes().to_vec()).expect("original");
        let matches = layers.locate("key").expect("valid");
        assert_eq!(matches.hits.len(), 1);
        let hit = &matches.hits[0];
        assert_eq!(hit.path, path);
        assert_eq!(hit.page, 43);
        assert!(text[hit.byte..].starts_with(marker));
        assert!(text[hit.context_start..].starts_with(&hit.context));
    }
}

#[test]
fn malformed_or_excessive_structure_never_returns_prefix_matches() {
    for source in [
        r#"{"key":1,"key":}"#,
        "<r><key/></bad>",
        "<!DOCTYPE r><r/>",
        "[1,]",
        "{\"key\":1}{}",
        "[true false]",
    ] {
        assert!(
            Layers::original(source.into())
                .expect("fixture")
                .locate("key")
                .is_err()
        );
    }
    for source in [
        format!("{}0{}", "[".repeat(33), "]".repeat(33)),
        format!("{}{}", "<r>".repeat(33), "</r>".repeat(33)),
        format!("[{}1]", "1,".repeat(100_000)),
    ] {
        assert!(
            Layers::original(source.into_bytes())
                .expect("fixture")
                .locate("key")
                .is_err()
        );
    }
    let many = format!("<r>{}</r>", "<key/>".repeat(65));
    let matches = Layers::original(many.into_bytes())
        .expect("fixture")
        .locate("key")
        .expect("valid");
    assert_eq!(matches.hits.len(), 64);
    assert!(matches.capped);
}

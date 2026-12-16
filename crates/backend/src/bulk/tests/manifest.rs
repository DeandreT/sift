use super::*;
use serde_json::json;

fn check(input: &str) -> Result<Plan> {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    std::fs::write(&path, input).expect("fixture");
    let limits = Limits {
        independent: true,
        ..Limits::default()
    };
    review(&profile(), &path, None, limits, None, || false)
}

#[test]
fn positional_headers_and_nested_preset_objects_are_not_v1() {
    let parsed: serde_json::Value = serde_json::from_str(header()).expect("example");
    let presets = &parsed["presets"];
    assert!(check(&json!([1, presets]).to_string()).is_err());
    let positional = json!([1, "sample", profile().id, "staging", {"queue":"q"}, []]);
    assert!(check(&json!({"version":1, "presets":[positional]}).to_string()).is_err());
    for field in [
        json!(["subject", "uuid", "string", false, false, null]),
        json!({"key":"subject", "source":"uuid", "when":["/name", "a"]}),
        json!({"key":"subject", "source":{"classify":["/x", [{"equals":"a", "label":"b"}], null]}}),
        json!({"key":"subject", "source":{"classify":{"pointer":"/x", "cases":[["a", "b"]]}}}),
    ] {
        let mut preset = presets[0].clone();
        preset["fields"] = json!([field]);
        assert!(Preset::read(preset.to_string().as_bytes()).is_err());
        let input = json!({"version":1,"presets":[preset]});
        assert!(check(&input.to_string()).is_err());
    }
    for pair in [
        r#""version":1"#,
        r#""alias":"orders""#,
        r#""key":"message_id""#,
    ] {
        let input = header().replacen(pair, &format!("{pair},{pair}"), 1);
        assert!(check(&input).is_err());
    }
}

#[test]
fn the_raw_header_budget_does_not_charge_implicit_field_defaults() {
    let fields: Vec<_> = (0..64)
        .map(|i| json!({"key":format!("app.p{i}"),"source":{"literal":"a".repeat(954)}}))
        .collect();
    let mut preset = json!({
        "version":1, "alias":"orders", "profile_id":profile().id, "environment":"staging",
        "destination":{"queue":"orders"}, "fields":fields
    });
    let parsed = Preset::read(preset.to_string().as_bytes()).expect("compact preset");
    assert!(serde_json::to_vec(&parsed).expect("expanded").len() > 65536);
    let mut input = json!({"version":1,"presets":[preset]}).to_string();
    input.push_str(&" ".repeat(65535 - input.len()));
    let row = r#"{"id":"a","alias":"orders","body":{"utf8":"sample"}}"#;
    let plan = check(&format!("{input}\n{row}")).expect("bounded header");
    assert!(plan.ready());
    assert!(check(&format!("{input} \n{row}")).is_err());
    preset["version"] = json!(2);
    assert!(check(&json!({"version":1,"presets":[preset]}).to_string()).is_err());
}

#[test]
fn malformed_and_duplicate_records_do_not_displace_valid_neighbors() {
    let rows = r#"["positional","orders",{"utf8":"a"},null,null,null,null,null,null,[]]
{"id":"a","id":"b","alias":"orders","body":{"utf8":"a"}}
{"id":"x","alias":"orders","body":{"utf8":"a"},"sha256":"bad"}
{"id":"x","alias":"events","body":{"utf8":"duplicate"}}
{"id":"y","alias":"orders","body":{"utf8":"a"},"properties":[["p",["int",2]]]}
{"id":"last","alias":"events","body":{"utf8":"last"}}"#;
    let plan = check(&format!("{SAMPLE}{rows}")).expect("independent");
    assert!(plan.ready());
    let failures: Vec<_> = plan.rows().iter().filter_map(|row| row.error).collect();
    assert_eq!(
        failures,
        [
            "invalid_record",
            "invalid_record",
            "hash_mismatch",
            "duplicate_id",
            "invalid_record"
        ]
    );
    assert_eq!(plan.groups()[0].count, 1);
    assert_eq!(plan.groups()[1].count, 2);
    assert_eq!(plan.rows()[5].id.as_deref(), Some("x"));
    assert_eq!(plan.rows()[7].id.as_deref(), Some("last"));
}

#[test]
fn exact_file_limit_hash_and_portable_names() {
    let dir = tempfile::tempdir().expect("dir");
    let root = files::Root::open(dir.path()).expect("root");
    for name in ["COMP.json", "COMS.bin", "LPTx.txt"] {
        std::fs::write(dir.path().join(name), b"abc").expect("payload");
        assert_eq!(root.read(name, 3), Some(b"abc".to_vec()));
        assert_eq!(root.read(name, 2), None);
    }
    for name in ["com1.json", "LPT9", "NUL", "CON.txt", ".hidden"] {
        assert_eq!(root.read(name, 3), None);
    }
    let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let path = dir.path().join("manifest");
    let row = json!({"id":"x","alias":"orders","body":{"file":"COMP.json"},"sha256":hash});
    std::fs::write(&path, format!("{}\n{row}", header())).expect("manifest");
    let limits = Limits {
        bytes: 3,
        ..Limits::default()
    };
    let read = || review(&profile(), &path, Some(dir.path()), limits, None, || false);
    assert!(read().expect("hash match").ready());
    std::fs::write(dir.path().join("COMP.json"), b"abd").expect("edit");
    assert_eq!(
        read().expect("review").rows()[0].error,
        Some("hash_mismatch")
    );
}

#[cfg(windows)]
#[test]
fn hidden_windows_file_is_not_a_payload() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().expect("dir");
    let root = files::Root::open(dir.path()).expect("root");
    File::options()
        .write(true)
        .create_new(true)
        .attributes(2) // FILE_ATTRIBUTE_HIDDEN
        .open(dir.path().join("hidden.txt"))
        .expect("hidden file");
    assert_eq!(root.read("hidden.txt", 99), None);
}

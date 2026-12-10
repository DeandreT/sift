use std::time::Instant;

use egui::Color32;
use egui::text::ByteIndex;
use sift_core::body::BodyFormat;

use super::*;
use crate::ui::payload_text;

fn dark_palette() -> SyntaxPalette {
    SyntaxPalette::new(
        &sift_core::theme::builtin_theme("sift-dark")
            .unwrap()
            .palette,
    )
}

fn assert_sorted(slice: &[&str], label: &str) {
    for pair in slice.windows(2) {
        assert!(
            pair[0] < pair[1],
            "{label} must be strictly sorted: {:?} >= {:?}",
            pair[0],
            pair[1]
        );
    }
}

fn find_token(text: &str, tokens: &[Token], needle: &str) -> Option<TokenKind> {
    tokens
        .iter()
        .find(|tok| &text[tok.start..tok.end] == needle)
        .map(|tok| tok.kind)
}

#[test]
fn all_code_spec_tables_are_strictly_sorted() {
    for (index, spec) in code::ALL_SPECS.iter().enumerate() {
        assert_sorted(spec.keywords, &format!("spec[{index}].keywords"));
        assert_sorted(spec.types, &format!("spec[{index}].types"));
        assert_sorted(spec.booleans, &format!("spec[{index}].booleans"));
        assert_sorted(spec.nulls, &format!("spec[{index}].nulls"));
    }
    assert_sorted(code::POWERSHELL_OPS, "POWERSHELL_OPS");
}

#[test]
fn structural_lexers_classify_keys_tags_scalars_comments_and_hex() {
    // JSON / JSONC
    let json = r#"{
  // order header
  "orderId": "ORD-\"42\"",
  "count": 12.5e2,
  "ok": true,
  "deleted": null
}"#;
    let toks = tokenize(json, SyntaxLanguage::Json, MAX_SYNTAX_BYTES_INSPECTOR).expect("json");
    assert_eq!(
        find_token(json, &toks, "// order header"),
        Some(TokenKind::Comment)
    );
    assert_eq!(find_token(json, &toks, "\"orderId\""), Some(TokenKind::Key));
    assert_eq!(find_token(json, &toks, "\\\""), Some(TokenKind::Escape));
    assert_eq!(find_token(json, &toks, "12.5e2"), Some(TokenKind::Number));
    assert_eq!(find_token(json, &toks, "true"), Some(TokenKind::Boolean));
    assert_eq!(find_token(json, &toks, "null"), Some(TokenKind::Null));

    // XML / SOAP
    let xml = r#"<?xml version="1.0"?><soap:Envelope xmlns:soap="urn:x"><!-- note --><Body>A &amp; B<![CDATA[raw]]></Body></soap:Envelope>"#;
    let toks = tokenize(xml, SyntaxLanguage::Xml, MAX_SYNTAX_BYTES_INSPECTOR).expect("xml");
    assert_eq!(
        find_token(xml, &toks, "<!-- note -->"),
        Some(TokenKind::Comment)
    );
    assert_eq!(
        find_token(xml, &toks, "soap:Envelope"),
        Some(TokenKind::Tag)
    );
    assert_eq!(
        find_token(xml, &toks, "xmlns:soap"),
        Some(TokenKind::Attribute)
    );
    assert_eq!(find_token(xml, &toks, "&amp;"), Some(TokenKind::Escape));
    assert_eq!(
        find_token(xml, &toks, "<![CDATA["),
        Some(TokenKind::Directive)
    );
    assert_eq!(find_token(xml, &toks, "raw"), Some(TokenKind::String));

    // YAML
    let yaml = "---\nservice: &svc orders\nreplica: *svc\nretries: 3\nenabled: true\nempty: null # comment\n";
    let toks = tokenize(yaml, SyntaxLanguage::Yaml, MAX_SYNTAX_BYTES_INSPECTOR).expect("yaml");
    assert_eq!(find_token(yaml, &toks, "---"), Some(TokenKind::Directive));
    assert_eq!(find_token(yaml, &toks, "service"), Some(TokenKind::Key));
    assert_eq!(find_token(yaml, &toks, "&svc"), Some(TokenKind::Type));
    assert_eq!(find_token(yaml, &toks, "*svc"), Some(TokenKind::Type));
    assert_eq!(find_token(yaml, &toks, "3"), Some(TokenKind::Number));
    assert_eq!(find_token(yaml, &toks, "true"), Some(TokenKind::Boolean));
    assert_eq!(find_token(yaml, &toks, "null"), Some(TokenKind::Null));
    assert_eq!(
        find_token(yaml, &toks, "# comment"),
        Some(TokenKind::Comment)
    );

    // TOML / INI / .env
    let toml = "[service]\nexport API_URL=\"https://example.test\"\nretries = 5\nactive = true\n; ini note\n";
    let toks = tokenize(toml, SyntaxLanguage::TomlIni, MAX_SYNTAX_BYTES_INSPECTOR).expect("toml");
    assert_eq!(find_token(toml, &toks, "[service]"), Some(TokenKind::Tag));
    assert_eq!(find_token(toml, &toks, "export"), Some(TokenKind::Keyword));
    assert_eq!(find_token(toml, &toks, "API_URL"), Some(TokenKind::Key));
    assert_eq!(find_token(toml, &toks, "5"), Some(TokenKind::Number));
    assert_eq!(find_token(toml, &toks, "true"), Some(TokenKind::Boolean));
    assert_eq!(
        find_token(toml, &toks, "; ini note"),
        Some(TokenKind::Comment)
    );

    // Hex dump
    let hex = sift_core::body::hex_dump(b"Hello Service Bus!", 16);
    let toks = tokenize(&hex, SyntaxLanguage::HexDump, MAX_SYNTAX_BYTES_INSPECTOR).expect("hex");
    assert_eq!(
        find_token(&hex, &toks, "00000000"),
        Some(TokenKind::Comment)
    );
    assert!(toks.iter().any(|tok| tok.kind == TokenKind::Plain));
    assert!(
        toks.iter()
            .any(|tok| tok.kind == TokenKind::Key && hex[tok.start..tok.end].contains("Hello"))
    );

    // Diff / Patch
    let diff = "diff --git a/x b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n";
    let toks = tokenize(diff, SyntaxLanguage::Diff, MAX_SYNTAX_BYTES_INSPECTOR).expect("diff");
    assert_eq!(
        find_token(diff, &toks, "diff --git a/x b/x"),
        Some(TokenKind::Directive)
    );
    assert_eq!(
        find_token(diff, &toks, "@@ -1,2 +1,2 @@"),
        Some(TokenKind::Tag)
    );
    assert_eq!(
        find_token(diff, &toks, "-old"),
        Some(TokenKind::DiffRemoved)
    );
    assert_eq!(find_token(diff, &toks, "+new"), Some(TokenKind::DiffAdded));

    // Markdown
    let md = "# Orders\n> note\n- See [docs](https://example.test) and `code`\n```json\n{}\n```\n";
    let toks = tokenize(md, SyntaxLanguage::Markdown, MAX_SYNTAX_BYTES_INSPECTOR).expect("md");
    assert_eq!(find_token(md, &toks, "#"), Some(TokenKind::Keyword));
    assert_eq!(find_token(md, &toks, "> note"), Some(TokenKind::Comment));
    assert_eq!(find_token(md, &toks, "[docs]"), Some(TokenKind::Key));
    assert_eq!(
        find_token(md, &toks, "(https://example.test)"),
        Some(TokenKind::Attribute)
    );
    assert_eq!(find_token(md, &toks, "`code`"), Some(TokenKind::String));
    assert_eq!(find_token(md, &toks, "```json"), Some(TokenKind::Directive));
}

#[test]
fn code_lexers_highlight_all_nine_languages() {
    let cases: &[(SyntaxLanguage, &str, &str, TokenKind)] = &[
        (
            SyntaxLanguage::Sql,
            "SELECT * FROM orders WHERE sys.Label = 'order.created' AND total >= 500 -- filter",
            "SELECT",
            TokenKind::Keyword,
        ),
        (
            SyntaxLanguage::CSharp,
            "public async Task<Order> RunAsync(string id) => await FetchAsync($\"{id}\");",
            "async",
            TokenKind::Keyword,
        ),
        (
            SyntaxLanguage::TypeScript,
            "export const send = async (id: string): Promise<void> => { const ok = true; };",
            "export",
            TokenKind::Keyword,
        ),
        (
            SyntaxLanguage::Python,
            "@dataclass\ndef process(order_id: str) -> bool:\n    return True  # ok",
            "@dataclass",
            TokenKind::Attribute,
        ),
        (
            SyntaxLanguage::Java,
            "@Override public record Order(String id, int total) {}",
            "@Override",
            TokenKind::Attribute,
        ),
        (
            SyntaxLanguage::Rust,
            "#[derive(Debug)]\npub fn run<'a>(x: &'a str) { println!(r#\"{}\"# , x); }",
            "println!",
            TokenKind::Directive,
        ),
        (
            SyntaxLanguage::Go,
            "package main\nfunc main() { raw := `C:\\path\\`; var err error = nil; _ = raw; _ = err }",
            "`C:\\path\\`",
            TokenKind::String,
        ),
        (
            SyntaxLanguage::Shell,
            "#!/usr/bin/env bash\nexport ENV=\"prod\"\nif [ -n \"$ENV\" ]; then echo $ENV; fi",
            "#!/usr/bin/env bash",
            TokenKind::Directive,
        ),
        (
            SyntaxLanguage::PowerShell,
            "<# check #>\n$ok = $true\nif ($count -gt 0) { Get-AzServiceBusQueue -Name 'orders' }",
            "Get-AzServiceBusQueue",
            TokenKind::Tag,
        ),
    ];

    for &(lang, src, needle, expected) in cases {
        let toks = tokenize(src, lang, MAX_SYNTAX_BYTES_INSPECTOR)
            .unwrap_or_else(|| panic!("{lang:?} produced tokens"));
        assert_eq!(
            find_token(src, &toks, needle),
            Some(expected),
            "{lang:?}: expected {needle:?} => {expected:?}"
        );
    }

    // Service Bus SQL system property + action
    let sb_sql = "sys.Label = 'order.paid' AND user.priority >= 3; SET processed = 'true'";
    let toks = tokenize(sb_sql, SyntaxLanguage::Sql, MAX_SYNTAX_BYTES_INSPECTOR).expect("sql");
    assert_eq!(find_token(sb_sql, &toks, "sys"), Some(TokenKind::Attribute));
    assert_eq!(find_token(sb_sql, &toks, "Label"), Some(TokenKind::Key));
    assert_eq!(find_token(sb_sql, &toks, "SET"), Some(TokenKind::Keyword));
    assert_eq!(find_token(sb_sql, &toks, "'true'"), Some(TokenKind::String));
}

#[test]
fn language_auto_detection_uses_content_type_shebang_and_sniffing() {
    assert_eq!(
        detect_language(None, Some("application/soap+xml; charset=utf-8"), "plain"),
        SyntaxLanguage::Xml
    );
    assert_eq!(
        detect_language(None, Some("application/x-yaml"), "plain"),
        SyntaxLanguage::Yaml
    );
    assert_eq!(
        detect_language(Some(BodyFormat::Json), None, "{}"),
        SyntaxLanguage::Json
    );
    assert_eq!(
        detect_language(None, None, "#!/usr/bin/env python3\nprint('hi')"),
        SyntaxLanguage::Python
    );
    assert_eq!(
        detect_language(None, None, "#!/bin/bash\necho hi"),
        SyntaxLanguage::Shell
    );
    assert_eq!(
        detect_language(None, None, "using System;\npublic class Handler {}"),
        SyntaxLanguage::CSharp
    );
    assert_eq!(
        detect_language(None, None, "pub fn main() { println!(\"hi\"); }"),
        SyntaxLanguage::Rust
    );
    assert_eq!(
        detect_language(None, None, "SELECT id FROM orders WHERE total > 10"),
        SyntaxLanguage::Sql
    );
    assert_eq!(
        detect_language(None, None, "API_KEY=abc\nSERVICE_ENV=prod\n"),
        SyntaxLanguage::TomlIni
    );
    assert_eq!(
        detect_language(None, None, "---\norderId: 42\nstatus: open\n"),
        SyntaxLanguage::Yaml
    );
    assert_eq!(
        detect_language(None, None, "Hello world, this is ordinary English text."),
        SyntaxLanguage::Plain
    );
}

#[test]
fn two_pointer_merge_preserves_syntax_colors_under_find_matches() {
    let text = r#"{"sku":"🦀-match","other":"match"}"#;
    let tokens = tokenize(text, SyntaxLanguage::Json, MAX_SYNTAX_BYTES_INSPECTOR).expect("json");
    let first = text.find("match").expect("first match");
    let second = text.rfind("match").expect("second match");
    let matches = vec![
        MatchHighlight {
            bytes: first..(first + 5),
            active: true,
        },
        MatchHighlight {
            bytes: second..(second + 5),
            active: false,
        },
    ];
    let font = egui::FontId::monospace(13.0);
    let palette = dark_palette();
    let job = merge_tokens_and_find(text, &tokens, &matches, &font, palette, None, 400.0);

    assert_eq!(job.text, text);
    // Key `"sku"` retains its syntax key color.
    let key_range = ByteIndex(1)..ByteIndex(6);
    assert!(
        job.sections
            .iter()
            .any(|sec| { sec.byte_range == key_range && sec.format.color == palette.key })
    );
    // Active match gets high-contrast active background & foreground.
    assert!(job.sections.iter().any(|sec| {
        sec.byte_range == (ByteIndex(first)..ByteIndex(first + 5))
            && sec.format.background == palette.find_active_bg
            && sec.format.color == palette.find_active_fg
    }));
    // Inactive matches also use a dedicated, contrast-checked ink.
    assert!(job.sections.iter().any(|sec| {
        sec.byte_range == (ByteIndex(second)..ByteIndex(second + 5))
            && sec.format.background == palette.find_inactive_bg
            && sec.format.color == palette.find_inactive_fg
    }));
}

#[test]
fn frame_cache_avoids_relexing_on_idle_frames_and_invalidates_on_changes() {
    let ctx = egui::Context::default();
    let sample = r#"{"order":42,"status":"ok"}"#;

    let run_frame = |text: &str, lang: SyntaxLanguage, dark: bool, width: f32| {
        ctx.set_theme(if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        });
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = highlight_job(
                ui,
                text,
                lang,
                MAX_SYNTAX_BYTES_INSPECTOR,
                width,
                None,
                None,
            );
        });
    };

    let computes = || CACHE_COMPUTE_COUNT.with(std::cell::Cell::get);

    // Frame 1: cold cache -> 1 compute.
    let start = computes();
    run_frame(sample, SyntaxLanguage::Json, true, 500.0);
    let after_first = computes();
    assert_eq!(after_first - start, 1, "first frame computes once");

    // Next 10 idle frames -> 0 computes!
    for _ in 0..10 {
        run_frame(sample, SyntaxLanguage::Json, true, 500.0);
    }
    assert_eq!(
        computes(),
        after_first,
        "idle frames must hit FrameCache with zero re-lexing"
    );

    // Theme flip invalidates.
    run_frame(sample, SyntaxLanguage::Json, false, 500.0);
    let after_theme = computes();
    assert_eq!(after_theme, after_first + 1);

    // Language switch invalidates.
    run_frame(sample, SyntaxLanguage::Plain, false, 500.0);
    let after_lang = computes();
    assert_eq!(after_lang, after_theme + 1);

    // Wrap width change invalidates.
    run_frame(sample, SyntaxLanguage::Plain, false, 640.0);
    assert_eq!(computes(), after_lang + 1);
}

#[test]
fn same_polarity_preview_recolors_payload_and_diff_without_relexing() {
    let ctx = egui::Context::default();
    let mut cache = theme::ThemeCache::default();
    let body = r#"{"queue":"orders","retry":"orders"}"#;
    let diff = format!("+ {body}");
    let mut find = Find::default();
    find.search_text_for_test("orders", body);
    let computes = || CACHE_COMPUTE_COUNT.with(std::cell::Cell::get);
    let lexes = || LEX_COMPUTE_COUNT.with(std::cell::Cell::get);
    let empty = Find::default();
    let mut render = |id| {
        let (active, _) = cache.sync(
            &ctx,
            sift_core::config::ThemePreference::Dark,
            id,
            "sift-light",
            &[],
            None,
        );
        let palette = SyntaxPalette::new(active.palette());
        let mut output = None;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let code = highlight_job(
                ui,
                body,
                SyntaxLanguage::Json,
                MAX_SYNTAX_BYTES_INSPECTOR,
                400.0,
                Some((&find, 0, 0)),
                None,
            );
            let diff = highlight_diff_line(
                ui,
                &diff,
                2,
                TokenKind::DiffAdded,
                Some(palette.diff_added_bg),
                SyntaxLanguage::Json,
                &empty,
                0,
                400.0,
            );
            assert!(
                code.sections
                    .iter()
                    .any(|s| s.format.background == palette.find_active_bg)
            );
            assert_eq!(diff.sections[0].format.color, palette.diff_added);
            assert_eq!(diff.sections[0].format.background, palette.diff_added_bg);
            output = Some((code, diff));
        });
        output.unwrap()
    };
    let start = computes();
    let first_lex = lexes();
    let (old_code, old_diff) = render("sift-dark");
    for _ in 0..5 {
        render("sift-dark");
    }
    assert_eq!(computes() - start, 2);
    assert_eq!(lexes() - first_lex, 1);
    let (code, diff) = render("dracula");
    assert_eq!(computes() - start, 4);
    assert_eq!(lexes() - first_lex, 1);
    assert_ne!(code.sections, old_code.sections);
    assert_ne!(diff.sections, old_diff.sections);
}

#[test]
fn nested_viewport_passes_keep_root_and_detached_tokens_cached() {
    let ctx = egui::Context::default();
    let id = egui::ViewportId::from_hash_of("detached-syntax");
    let mut detached = egui::RawInput {
        viewport_id: id,
        ..egui::RawInput::default()
    };
    detached.viewports.insert(
        id,
        egui::ViewportInfo {
            parent: Some(egui::ViewportId::ROOT),
            ..egui::ViewportInfo::default()
        },
    );
    let lexes = || LEX_COMPUTE_COUNT.with(std::cell::Cell::get);
    let start = lexes();
    let render = |ui: &mut egui::Ui, text| {
        let _ = highlight_job(
            ui,
            text,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_INSPECTOR,
            400.0,
            None,
            None,
        );
    };
    for _ in 0..5 {
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            render(ui, r#"{"root":true}"#);
            let _ = ctx.run_ui(detached.clone(), |ui| render(ui, r#"{"detached":true}"#));
        });
    }
    assert_eq!(lexes() - start, 2);
}

#[test]
fn ceilings_degrade_cleanly_to_plain_while_keeping_find_highlights() {
    // Byte ceiling exceeded -> tokenize returns None.
    let over_inspector = "a".repeat(MAX_SYNTAX_BYTES_INSPECTOR + 1);
    assert!(
        tokenize(
            &over_inspector,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_INSPECTOR
        )
        .is_none()
    );
    assert!(
        tokenize(
            &over_inspector,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_COMPOSER
        )
        .is_some()
    );

    let over_composer = "a".repeat(MAX_SYNTAX_BYTES_COMPOSER + 1);
    assert!(
        tokenize(
            &over_composer,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_COMPOSER
        )
        .is_none()
    );

    // Token ceiling exceeded (>16,384 tiny tokens in <32 KiB) -> clean None fallback.
    let dense = format!("[{}0]", "0,".repeat(MAX_SYNTAX_TOKENS / 2 + 10));
    assert!(dense.len() <= MAX_SYNTAX_BYTES_INSPECTOR);
    assert!(tokenize(&dense, SyntaxLanguage::Json, MAX_SYNTAX_BYTES_INSPECTOR).is_none());

    // Find highlights still render on plain fallback.
    let font = egui::FontId::monospace(13.0);
    let palette = dark_palette();
    let job = merge_tokens_and_find(
        &dense[..64],
        &[],
        &[MatchHighlight {
            bytes: 1..2,
            active: true,
        }],
        &font,
        palette,
        None,
        400.0,
    );
    assert!(
        job.sections
            .iter()
            .any(|sec| sec.format.background == palette.find_active_bg)
    );
}

#[test]
fn rendered_payload_layout_pairs_meet_contrast_in_every_preset() {
    use sift_core::theme::{BUILTIN_THEMES, Rgb, contrast_ratio};
    let to_rgb = |c: Color32| Rgb(c.r(), c.g(), c.b());
    let all_kinds = [
        TokenKind::Plain,
        TokenKind::Key,
        TokenKind::String,
        TokenKind::Number,
        TokenKind::Boolean,
        TokenKind::Null,
        TokenKind::Keyword,
        TokenKind::Type,
        TokenKind::Tag,
        TokenKind::Attribute,
        TokenKind::Comment,
        TokenKind::Directive,
        TokenKind::Punctuation,
        TokenKind::Escape,
        TokenKind::DiffAdded,
        TokenKind::DiffRemoved,
    ];

    for preset in &BUILTIN_THEMES {
        let p = &preset.palette;
        let palette = SyntaxPalette::new(p);
        let minimum = if preset.high_contrast { 7.0 } else { 4.5 };
        for kind in all_kinds {
            let tokens = [Token {
                start: 0,
                end: 3,
                kind,
            }];
            let matches = [
                MatchHighlight {
                    bytes: 1..2,
                    active: false,
                },
                MatchHighlight {
                    bytes: 2..3,
                    active: true,
                },
            ];
            for bg in [
                p.bg_canvas,
                p.bg_modal,
                p.bg_input,
                p.bg_subtle,
                p.diff_added_bg,
                p.diff_removed_bg,
            ] {
                let job = merge_tokens_and_find(
                    "abc",
                    &tokens,
                    &matches,
                    &egui::FontId::monospace(13.0),
                    palette,
                    Some(rgb(bg)),
                    400.0,
                );
                assert_eq!(job.sections.len(), 3);
                for section in job.sections {
                    let ratio = contrast_ratio(
                        to_rgb(section.format.color),
                        to_rgb(section.format.background),
                    );
                    assert!(
                        ratio >= minimum,
                        "{} {kind:?} on {bg:?}: {ratio:.2}:1",
                        preset.name
                    );
                }
            }
        }
    }
}

#[test]
fn performance_and_safety_on_32k_payloads_1_4mb_paged_json_and_truncated_utf8() {
    let font = egui::FontId::monospace(13.0);
    let palette = dark_palette();

    // 1. 32 KiB minified single-line JSON
    let json_item = r#"{"orderId":"ORD-1042","eventType":"order.created","total":420.5,"active":true,"note":null},"#;
    let mut json_32k = String::from("[");
    while json_32k.len() + json_item.len() + 4 < MAX_SYNTAX_BYTES_INSPECTOR {
        json_32k.push_str(json_item);
    }
    json_32k.push_str("{}]");
    assert!(json_32k.len() <= MAX_SYNTAX_BYTES_INSPECTOR);

    let t0 = Instant::now();
    let toks = tokenize(&json_32k, SyntaxLanguage::Json, MAX_SYNTAX_BYTES_INSPECTOR)
        .expect("32 KiB minified JSON highlights");
    let job = merge_tokens_and_find(&json_32k, &toks, &[], &font, palette, None, 800.0);
    let json_elapsed = t0.elapsed();
    assert_eq!(job.text.len(), json_32k.len());

    // 2. 32 KiB XML
    let xml_item =
        r#"<Order id="42" region="westus2"><Name>Widget &amp; Co</Name><Qty>10</Qty></Order>"#;
    let mut xml_32k = String::from("<Orders>");
    while xml_32k.len() + xml_item.len() + 16 < MAX_SYNTAX_BYTES_INSPECTOR {
        xml_32k.push_str(xml_item);
    }
    xml_32k.push_str("</Orders>");

    let t1 = Instant::now();
    let toks = tokenize(&xml_32k, SyntaxLanguage::Xml, MAX_SYNTAX_BYTES_INSPECTOR)
        .expect("32 KiB XML highlights");
    let job = merge_tokens_and_find(&xml_32k, &toks, &[], &font, palette, None, 800.0);
    let xml_elapsed = t1.elapsed();
    assert_eq!(job.text.len(), xml_32k.len());

    // 3. 32 KiB C#, Rust, SQL
    let csharp_chunk = "public async Task<bool> ProcessAsync(ServiceBusMessage msg) { // ok\n    return msg.SequenceNumber > 0;\n}\n";
    let rust_chunk = "#[derive(Debug)]\npub fn handle<'a>(body: &'a str) -> Option<usize> { Some(body.len()) }\n";
    let sql_chunk = "SELECT sys.MessageId, user.tenant FROM orders WHERE total >= 500 AND eventType = 'order.paid';\n";

    let mut code_times = Vec::new();
    for (lang, chunk) in [
        (SyntaxLanguage::CSharp, csharp_chunk),
        (SyntaxLanguage::Rust, rust_chunk),
        (SyntaxLanguage::Sql, sql_chunk),
    ] {
        let count = (MAX_SYNTAX_BYTES_INSPECTOR - 64) / chunk.len();
        let src = chunk.repeat(count);
        let t = Instant::now();
        let toks = tokenize(&src, lang, MAX_SYNTAX_BYTES_INSPECTOR)
            .unwrap_or_else(|| panic!("32 KiB {lang:?} highlights"));
        let job = merge_tokens_and_find(&src, &toks, &[], &font, palette, None, 800.0);
        let elapsed = t.elapsed();
        assert_eq!(job.text.len(), src.len());
        code_times.push((lang, elapsed));
    }

    // 4. 1.4 MB paged JSON — lexing a visible page stays bounded and fast.
    let big_json = format!(
        "{{\"items\":[{}{{}}]}}",
        json_item.repeat(1_400_000 / json_item.len())
    );
    assert!(big_json.len() > 1_350_000);
    let pages = payload_text::page_count(big_json.len());
    let t_page = Instant::now();
    for page in [0, pages / 2, pages - 1] {
        let range = payload_text::page_range(&big_json, page);
        let slice = &big_json[range];
        let toks =
            tokenize(slice, SyntaxLanguage::Json, MAX_SYNTAX_BYTES_INSPECTOR).unwrap_or_default();
        let job = merge_tokens_and_find(slice, &toks, &[], &font, palette, None, 800.0);
        assert_eq!(job.text.len(), slice.len());
    }
    let paged_elapsed = t_page.elapsed();

    eprintln!(
        "syntax perf: 32KiB JSON={json_elapsed:?}, 32KiB XML={xml_elapsed:?}, code={code_times:?}, 3x 1.4MB JSON pages={paged_elapsed:?}"
    );
    // Generous wall-clock guard (accounts for unoptimized debug test runs under host load).
    assert!(
        json_elapsed.as_millis() < 250,
        "32 KiB JSON took {json_elapsed:?}"
    );
    assert!(
        xml_elapsed.as_millis() < 250,
        "32 KiB XML took {xml_elapsed:?}"
    );
    for (lang, elapsed) in &code_times {
        assert!(
            elapsed.as_millis() < 250,
            "32 KiB {lang:?} took {elapsed:?}"
        );
    }
    assert!(
        paged_elapsed.as_millis() < 500,
        "3 pages of 1.4 MB JSON took {paged_elapsed:?}"
    );

    // 5. Arbitrary / truncated UTF-8 & unclosed constructs across EVERY language -> zero panics!
    let adversarial = [
        "\"unclosed 🦀 string \\",
        "\"\\ua🦀\"",
        "00000000  🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀🦀",
        "<!-- unclosed comment 🦀",
        "<![CDATA[unclosed 🦀",
        "<?xml unclosed=\"🦀",
        "/* unclosed /* nested 🦀",
        "<# unclosed ps comment 🦀",
        "r###\"unclosed raw 🦀",
        "\"\"\"unclosed triple 🦀",
        "'''unclosed single triple 🦀",
        "`unclosed template 🦀\\",
        "🦀é中\u{200d}🔥",
        "<<<<<<<>>>>>>>&&&;;;###'''\"\"\"```",
    ];
    for lang in SyntaxLanguage::SELECTABLE
        .into_iter()
        .chain(std::iter::once(SyntaxLanguage::HexDump))
    {
        for sample in adversarial {
            let toks = tokenize(sample, lang, MAX_SYNTAX_BYTES_INSPECTOR).unwrap_or_default();
            for tok in &toks {
                assert!(sample.is_char_boundary(tok.start));
                assert!(sample.is_char_boundary(tok.end));
                assert!(tok.start < tok.end);
            }
            let job = merge_tokens_and_find(sample, &toks, &[], &font, palette, None, 400.0);
            assert_eq!(job.text, sample);
        }
    }
}

#[test]
fn linear_bracket_scans_and_code_lexer_edge_cases() {
    // 1. Strict O(N) on pathological unclosed brackets in SQL and Markdown (no quadratic freeze).
    let brackets_64k = "[".repeat(MAX_SYNTAX_BYTES_COMPOSER);
    let md_trailing_close = format!("{}]", "[".repeat(32_000));
    let md_unclosed_paren = format!("{}]({}", "[".repeat(16_000), "a".repeat(16_000));
    for (lang, input) in [
        (SyntaxLanguage::Sql, brackets_64k.as_str()),
        (SyntaxLanguage::Markdown, brackets_64k.as_str()),
        (SyntaxLanguage::Markdown, md_trailing_close.as_str()),
        (SyntaxLanguage::Markdown, md_unclosed_paren.as_str()),
    ] {
        let started = Instant::now();
        let _ = tokenize(input, lang, MAX_SYNTAX_BYTES_COMPOSER);
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_millis() < 250,
            "{lang:?} pathological bracket scan took {elapsed:?}"
        );
    }

    // 2. Code lexer edge cases: Rust #![...] on line 1, '\'' char literals, Bash 'C:\', PowerShell <# with Xml format.
    let rust_inner = "#![allow(dead_code)]\nconst Q: char = '\\'';\n";
    let toks =
        tokenize(rust_inner, SyntaxLanguage::Rust, MAX_SYNTAX_BYTES_INSPECTOR).expect("rust");
    assert_eq!(
        find_token(rust_inner, &toks, "#![allow(dead_code)]"),
        Some(TokenKind::Attribute)
    );
    assert_eq!(
        find_token(rust_inner, &toks, "'\\''"),
        Some(TokenKind::String)
    );

    let csharp_char = "char q = '\\''; int n = 1;";
    let toks = tokenize(
        csharp_char,
        SyntaxLanguage::CSharp,
        MAX_SYNTAX_BYTES_INSPECTOR,
    )
    .expect("cs");
    assert_eq!(
        find_token(csharp_char, &toks, "'\\''"),
        Some(TokenKind::String)
    );
    assert_eq!(find_token(csharp_char, &toks, "int"), Some(TokenKind::Type));

    let bash = "echo 'C:\\' && export OK=true";
    let toks = tokenize(bash, SyntaxLanguage::Shell, MAX_SYNTAX_BYTES_INSPECTOR).expect("shell");
    assert_eq!(find_token(bash, &toks, "'C:\\'"), Some(TokenKind::String));
    assert_eq!(find_token(bash, &toks, "export"), Some(TokenKind::Keyword));

    assert_eq!(
        detect_language(Some(BodyFormat::Xml), None, "<# ps comment #>\n$x = 1"),
        SyntaxLanguage::PowerShell
    );
}

#[test]
fn utf8_page_overshoot_cross_pane_find_and_diff_frame_cache() {
    // 1. Multi-page UTF-8 32,770-byte page remains highlighted under MAX_PAGE_BYTES.
    let utf8_body = format!(
        r#"{{"a":"{}","b":"{}"}}"#,
        "🦀".repeat(8191),
        "x".repeat(40_000)
    );
    let page1 = &utf8_body[payload_text::page_range(&utf8_body, 1)];
    assert!(page1.len() > MAX_SYNTAX_BYTES_INSPECTOR);
    assert!(page1.len() <= payload_text::MAX_PAGE_BYTES);
    assert!(
        tokenize(page1, SyntaxLanguage::Json, payload_text::MAX_PAGE_BYTES).is_some(),
        "32,770-byte UTF-8-aligned page must keep syntax highlighting"
    );

    // 4. Cross-pane FrameCache isolation: two Find instances with identical text and version do not collide.
    let ctx = egui::Context::default();
    let body = r#"{"order":"ORD-1","status":"active"}"#;
    let mut find_a = Find::default();
    let mut find_b = Find::default();
    find_a.search_text_for_test("order", body);
    find_b.search_text_for_test("status", body);
    assert_eq!(find_a.version(), find_b.version());
    let mut job_a = LayoutJob::default();
    let mut job_b = LayoutJob::default();
    let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
        job_a = highlight_job(
            ui,
            body,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_INSPECTOR,
            400.0,
            Some((&find_a, 0, 0)),
            None,
        );
        job_b = highlight_job(
            ui,
            body,
            SyntaxLanguage::Json,
            MAX_SYNTAX_BYTES_INSPECTOR,
            400.0,
            Some((&find_b, 0, 0)),
            None,
        );
    });
    let palette = SyntaxPalette::new(theme::current(&ctx).palette());
    let active_text = |job: &LayoutJob| -> String {
        job.sections
            .iter()
            .filter(|s| s.format.background == palette.find_active_bg)
            .map(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0])
            .collect()
    };
    assert_eq!(active_text(&job_a), "order");
    assert_eq!(active_text(&job_b), "status");

    // 5. highlight_diff_line memoizes in FrameCache across idle frames.
    let diff_line = "+   \"order\": 42,";
    let empty_find = Find::default();
    let computes = || CACHE_COMPUTE_COUNT.with(std::cell::Cell::get);
    let before = computes();
    for _ in 0..5 {
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = highlight_diff_line(
                ui,
                diff_line,
                2,
                TokenKind::DiffAdded,
                Some(palette.diff_added_bg),
                SyntaxLanguage::Json,
                &empty_find,
                0,
                400.0,
            );
        });
    }
    assert_eq!(
        computes() - before,
        1,
        "highlight_diff_line must compute once and hit FrameCache on idle frames"
    );
}
